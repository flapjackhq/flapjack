//! Stub summary for engine/flapjack-http/src/server_startup_tests.rs.
use super::*;
use crate::handlers::migration::spool::{
    AsyncMigrationPublicationSemantic, MigrationDisposition, MigrationPhase, SpoolLimits,
    SpoolStore,
};
use flapjack::index::manager::publication::{
    canonical_tenant_tree_digest, PublicationArtifactManifest, PublicationArtifactManifestEntry,
    PublicationArtifactRoot, PublicationEvent, PublicationGenerationEvidence, PublicationJournal,
    PublicationPaths, PublicationPhase, PublicationScanAction, PublicationTarget,
    PublicationTargetDisposition, PublicationTransactionId, RepairDecision,
    TantivyManagedInventory,
};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn copy_tree(source: &Path, destination: &Path) {
    std::fs::create_dir_all(destination).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let destination_path = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &destination_path);
        } else {
            std::fs::copy(entry.path(), destination_path).unwrap();
        }
    }
}

/// TODO: Document write_journal.
fn write_journal(
    base: &Path,
    target_name: &str,
    transaction_name: &str,
    phase: PublicationPhase,
    manifest: PublicationArtifactManifest,
) -> PublicationPaths {
    let target = PublicationTarget::new(target_name).unwrap();
    let transaction = PublicationTransactionId::new(transaction_name).unwrap();
    let paths = PublicationPaths::new(base, &target, &transaction);
    let inventory = TantivyManagedInventory::from_existing_trees([
        paths.target.as_path(),
        paths.staging.as_path(),
        paths.backup.as_path(),
    ])
    .unwrap();
    let new_tree = if paths.staging.exists() {
        &paths.staging
    } else {
        &paths.target
    };
    let mut journal = PublicationJournal::prepare(
        transaction,
        target,
        PublicationGenerationEvidence::new("http_startup_generation").unwrap(),
        canonical_tenant_tree_digest(new_tree, &inventory).unwrap(),
        paths.clone(),
    );
    let prior_tree = if paths.backup.exists() {
        Some(&paths.backup)
    } else if paths.staging.exists() && paths.target.exists() {
        Some(&paths.target)
    } else {
        None
    };
    journal.prior_digest =
        prior_tree.map(|path| canonical_tenant_tree_digest(path, &inventory).unwrap());
    journal.artifact_manifest = manifest;
    if phase == PublicationPhase::Committed {
        journal = journal.apply(PublicationEvent::Commit).unwrap();
    }
    std::fs::create_dir_all(paths.journal.parent().unwrap()).unwrap();
    std::fs::write(
        &paths.journal,
        serde_json::to_vec_pretty(&journal.to_json_value()).unwrap(),
    )
    .unwrap();
    paths
}

/// TODO: Document prepare_committed_cleanup.
fn prepare_committed_cleanup(base: &Path, manager: &flapjack::IndexManager) -> PublicationPaths {
    manager.create_tenant("products").unwrap();
    manager.create_tenant("products_old_seed").unwrap();
    manager.unload(&"products".to_string()).unwrap();
    manager.unload(&"products_old_seed".to_string()).unwrap();
    let target = PublicationTarget::new("products").unwrap();
    let transaction = PublicationTransactionId::new("txn_cleanup").unwrap();
    let paths = PublicationPaths::new(base, &target, &transaction);
    copy_tree(&base.join("products_old_seed"), &paths.backup);
    write_journal(
        base,
        "products",
        "txn_cleanup",
        PublicationPhase::Committed,
        PublicationArtifactManifest::default(),
    )
}

/// TODO: Document prepare_quarantined_replacement.
fn prepare_quarantined_replacement(
    base: &Path,
    manager: &flapjack::IndexManager,
) -> PublicationPaths {
    manager.create_tenant("retained").unwrap();
    manager.create_tenant("retained_new_seed").unwrap();
    manager.unload(&"retained".to_string()).unwrap();
    manager.unload(&"retained_new_seed".to_string()).unwrap();
    let target = PublicationTarget::new("retained").unwrap();
    let transaction = PublicationTransactionId::new("txn_quarantine").unwrap();
    let paths = PublicationPaths::new(base, &target, &transaction);
    copy_tree(&base.join("retained_new_seed"), &paths.staging);
    let manifest = PublicationArtifactManifest::new([PublicationArtifactManifestEntry::journaled(
        "query_suggestions",
        PublicationArtifactRoot::QuerySuggestions,
        PathBuf::from("wrong.json"),
        PathBuf::from("also_wrong.json"),
        base.join(".query_suggestions"),
    )])
    .unwrap();
    write_journal(
        base,
        "retained",
        "txn_quarantine",
        PublicationPhase::Prepared,
        manifest,
    )
}

/// TODO: Document pre_serve_barrier_repairs_without_peers_and_preserves_report_dispositions.
#[tokio::test]
async fn pre_serve_barrier_repairs_without_peers_and_preserves_report_dispositions() {
    let temp = TempDir::new().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&temp).build();
    state.manager.create_tenant("unrelated").unwrap();
    let cleanup_paths = prepare_committed_cleanup(temp.path(), &state.manager);
    let quarantine_paths = prepare_quarantined_replacement(temp.path(), &state.manager);
    let create_paths = PublicationPaths::new(
        temp.path(),
        &PublicationTarget::new("unproven_create").unwrap(),
        &PublicationTransactionId::new("txn_stale").unwrap(),
    );
    std::fs::create_dir_all(&create_paths.staging).unwrap();
    std::fs::write(create_paths.staging.join("settings.json"), b"unproven").unwrap();

    let reports = run_pre_serve_barrier(&state).await.unwrap();

    assert!(state.replication_manager.is_none());
    assert!(reports.iter().any(|report| {
        report.target.as_str() == "products"
            && report.action == PublicationScanAction::Repaired(RepairDecision::Cleanup)
            && report.disposition == PublicationTargetDisposition::Loadable
    }));
    assert!(reports.iter().any(|report| {
        report.target.as_str() == "retained"
            && report.action == PublicationScanAction::Quarantined
            && report.disposition == PublicationTargetDisposition::Loadable
    }));
    assert!(reports.iter().any(|report| {
        report.target.as_str() == "unproven_create"
            && report.disposition == PublicationTargetDisposition::Unavailable
    }));
    assert!(!cleanup_paths.backup.exists());
    assert!(quarantine_paths.quarantine.join("journal.json").exists());
    assert!(!create_paths.target.exists());
    state
        .manager
        .search("products", "", None, None, 10)
        .unwrap();
    state
        .manager
        .search("retained", "", None, None, 10)
        .unwrap();
    state
        .manager
        .search("unrelated", "", None, None, 10)
        .unwrap();
}

/// TODO: Document pre_serve_barrier_completes_publication_repair_before_catchup_future.
#[tokio::test]
async fn pre_serve_barrier_completes_publication_repair_before_catchup_future() {
    let temp = TempDir::new().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&temp).build();
    let cleanup_paths = prepare_committed_cleanup(temp.path(), &state.manager);
    let backup = cleanup_paths.backup.clone();

    let reports = run_pre_serve_barrier_with_catchup(&state, async move {
        assert!(!backup.exists(), "catch-up ran before publication repair");
        Ok(())
    })
    .await
    .unwrap();

    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].action,
        PublicationScanAction::Repaired(RepairDecision::Cleanup)
    );
}

/// TODO: Document pre_serve_barrier_recovers_async_migrations_before_catchup_future.
#[tokio::test]
async fn pre_serve_barrier_recovers_async_migrations_before_catchup_future() {
    let temp = TempDir::new().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&temp).build();
    let spool = SpoolStore::new(&state.manager.base_path, SpoolLimits::default()).unwrap();
    let job_uuid = uuid::Uuid::new_v4();
    spool
        .create_async_migration_admission(
            job_uuid,
            "async_before_catchup",
            AsyncMigrationPublicationSemantic::CreateOnly,
        )
        .unwrap();
    spool
        .transition_migration_phase(job_uuid, MigrationPhase::Exporting)
        .unwrap();

    run_pre_serve_barrier_with_catchup(&state, async {
        let phase = spool.read_migration_phase(job_uuid).unwrap();
        assert_eq!(
            phase.disposition,
            MigrationDisposition::Failed,
            "catch-up must not run until async recovery settles known-safe jobs"
        );
        Ok(())
    })
    .await
    .unwrap();
}

#[test]
fn ssl_renewal_starts_only_after_http_listener_is_bound() {
    let source = include_str!("server.rs");
    let listener_bind = source
        .find("let listener = tokio::net::TcpListener::bind")
        .expect("server startup must bind a TCP listener");
    let background_start = source
        .find("spawn_background_tasks(&state, &infrastructure)")
        .expect("server startup must launch the SSL renewal worker");

    assert!(
        listener_bind < background_start,
        "HTTP-01 must be reachable before immediate SSL renewal starts"
    );
}

#[tokio::test]
async fn startup_persistence_mode_is_derived_from_the_opened_persisted_fence() {
    let temp = TempDir::new().unwrap();
    let fence = crate::pause_registry::GlobalMutationFence::open(temp.path()).unwrap();
    assert_eq!(
        startup_persistence_mode(&fence).await,
        crate::startup::StartupPersistenceMode::Ordinary
    );

    fence.acquire("release-startup-mode-test").await.unwrap();
    assert_eq!(
        startup_persistence_mode(&fence).await,
        crate::startup::StartupPersistenceMode::FenceActive
    );
}
#[tokio::test]
async fn server_answers_while_index_warmup_is_blocked() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (started, running) = tokio::sync::oneshot::channel();
    let (release, blocked) = tokio::sync::oneshot::channel();
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let temp = TempDir::new().unwrap();
    let app = crate::test_helpers::build_test_router_for_data_dir(&temp, None, temp.path());
    let server = tokio::spawn(serve_during_warmup(
        async move {
            let _ = started.send(());
            let _ = blocked.await;
        },
        async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async {
                let _ = shutdown.await;
            })
            .await
            .unwrap();
        },
    ));
    running.await.unwrap();
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        reqwest::get(format!("http://{address}/health")),
    )
    .await;
    release.send(()).unwrap();
    let _ = stop.send(());
    server.await.unwrap();
    assert_eq!(response.unwrap().unwrap().status(), reqwest::StatusCode::OK);
}

#[derive(Default)]
struct WarmTest {
    started: tokio::sync::Notify,
    finished: tokio::sync::Notify,
    pool: tokio::sync::Notify,
    fence: tokio::sync::Notify,
    gate: std::sync::Mutex<bool>,
    wake: std::sync::Condvar,
    count: std::sync::atomic::AtomicUsize,
    state: std::sync::Mutex<Option<Arc<crate::handlers::AppState>>>,
    stop: std::sync::Mutex<Option<Arc<AtomicBool>>>,
}
static WARM_TEST: std::sync::OnceLock<WarmTest> = std::sync::OnceLock::new();
pub(super) fn warmup_checkpoint(state: &Arc<crate::handlers::AppState>, stop: &Arc<AtomicBool>) {
    if let Some(t) = WARM_TEST.get() {
        *t.state.lock().unwrap() = Some(state.clone());
        *t.stop.lock().unwrap() = Some(stop.clone());
        let n = t.count.fetch_add(1, Ordering::SeqCst) + 1;
        t.started.notify_one();
        if n <= 2 {
            let mut gate = t
                .wake
                .wait_while(t.gate.lock().unwrap(), |released| !*released)
                .unwrap();
            *gate = false;
        }
    }
}
// Synchronize real publications while warm-up is refused by the pool.
static WARM_WRITES: std::sync::OnceLock<(
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<tokio::sync::Notify>,
    usize,
)> = std::sync::OnceLock::new();
pub(super) async fn warmup_paused(pool: bool) {
    if pool {
        if let Some((count, wrote, target)) = WARM_WRITES.get() {
            while count.load(Ordering::Acquire) < *target {
                wrote.notified().await;
            }
        }
    }
    if let Some(t) = WARM_TEST.get() {
        if pool {
            t.pool.notify_one()
        } else {
            t.fence.notify_one()
        }
    }
}
pub(super) fn warmup_finished() {
    if let Some(t) = WARM_TEST.get() {
        t.finished.notify_one();
    }
}
fn release_warmup(t: &WarmTest) {
    *t.gate.lock().unwrap() = true;
    t.wake.notify_all();
}
struct ReleaseWarmup;
impl Drop for ReleaseWarmup {
    fn drop(&mut self) {
        if let Some(t) = WARM_TEST.get() {
            release_warmup(t);
        }
    }
}
async fn notice(n: &tokio::sync::Notify) {
    tokio::time::timeout(std::time::Duration::from_secs(1), n.notified())
        .await
        .unwrap();
}
#[tokio::test]
async fn serve_answers_during_real_warmup_and_stops_before_next_index() {
    if std::env::var_os("FJ_SERVE_WARM_CHILD").is_none() {
        let temp = TempDir::new().unwrap();
        let seed = crate::test_helpers::TestStateBuilder::new(&temp).build();
        for name in ["aaa", "bbb", "zzz"] {
            seed.manager.create_tenant(name).unwrap();
            let settings = flapjack::index::settings::IndexSettings {
                custom_ranking: Some(vec!["desc(pop)".into()]),
                ..Default::default()
            };
            settings
                .save(temp.path().join(name).join("settings.json"))
                .unwrap();
            seed.manager.invalidate_settings_cache(name);
            seed.manager.add_documents_sync(name,(0..16).map(|n|flapjack::types::Document::from_json(&serde_json::json!({"objectID":n.to_string(),"title":"anchor","pop":n})).unwrap()).collect()).await.unwrap();
            drop(seed.manager.quiesce_tenant(&name.to_owned()).await.unwrap());
        }
        drop(seed);
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        drop(socket);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "server::startup_repair_tests::serve_answers_during_real_warmup_and_stops_before_next_index"])
            .env("FJ_SERVE_WARM_CHILD", "1").env("FLAPJACK_DATA_DIR", temp.path())
            .env("FLAPJACK_BIND_ADDR", addr.to_string()).env("FLAPJACK_ENV", "development")
            .env("FLAPJACK_NO_AUTH", "1").env("FLAPJACK_HA_S3_LOG", "0")
            .env("FLAPJACK_ADMIN_KEY", "warmup-test-fixture-not-a-credential")
            .env("AWS_EC2_METADATA_DISABLED", "true").output().unwrap().status;
        assert!(status.success(), "isolated serve/warmup regression failed");
        return;
    }
    let t = WARM_TEST.get_or_init(Default::default);
    let _release = ReleaseWarmup;
    let addr = std::env::var("FLAPJACK_BIND_ADDR").unwrap();
    let client = async {
        notice(&t.started).await;
        let state = t.state.lock().unwrap().clone().unwrap();
        let response = reqwest::get(format!("http://{addr}/health")).await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let mut remaining = crate::tenant_dirs::durable_tenant_dir_names(&state.manager).unwrap();
        remaining.retain(|n| !state.manager.loaded_tenant_ids().contains(n));
        let hot = remaining.pop().unwrap();
        let idle = remaining.pop().unwrap();
        let hold = state.manager.hold_rank_builds_for_test(&hot);
        let response = reqwest::Client::new()
            .post(format!("http://{addr}/1/indexes/{hot}/query"))
            .json(&serde_json::json!({"query":"anchor","hitsPerPage":1}))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        assert!(hold.wait_reached(std::time::Duration::from_secs(1)));
        state
            .global_mutation_fence
            .acquire("warmup-test")
            .await
            .unwrap();
        release_warmup(t);
        notice(&t.pool).await;
        assert!(
            !state.manager.loaded_tenant_ids().contains(&idle),
            "idle load passed a searched index's build"
        );
        drop(hold);
        notice(&t.fence).await;
        assert_eq!(t.count.load(Ordering::SeqCst), 1);
        state
            .global_mutation_fence
            .release("warmup-test")
            .await
            .unwrap();
        notice(&t.started).await;
        assert!(
            state.manager.loaded_tenant_ids().contains(&idle),
            "refused admission must resume the same index"
        );
        let stop = t.stop.lock().unwrap().clone().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(()).unwrap();
        shutdown_warmup(Arc::clone(&stop), async { rx.await.unwrap() }).await;
        release_warmup(t);
        notice(&t.finished).await;
        assert_eq!(
            t.count.load(Ordering::SeqCst),
            2,
            "signal must stop before the next index, while serve is alive"
        );
        assert!(reqwest::get(format!("http://{addr}/health"))
            .await
            .unwrap()
            .status()
            .is_success());
        stop.store(false, Ordering::Release);
    };
    {
        let serving = serve();
        tokio::pin!(serving);
        tokio::select! {_=client=>{},result=&mut serving=>panic!("serve exited: {}",result.is_ok())}
    }
    let stop = t.stop.lock().unwrap().clone().unwrap();
    assert!(stop.load(Ordering::Acquire));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warmup_finishes_while_a_busy_index_keeps_publishing() {
    use std::sync::atomic::AtomicUsize;
    let temp = TempDir::new().unwrap();
    let seed = crate::test_helpers::TestStateBuilder::new(&temp).build();
    for name in ["warm_stream_busy", "warm_stream_idle"] {
        seed.manager.create_tenant(name).unwrap();
    }
    let settings = flapjack::index::settings::IndexSettings {
        custom_ranking: Some(vec!["desc(pop)".into()]),
        ..Default::default()
    };
    settings
        .save(temp.path().join("warm_stream_busy/settings.json"))
        .unwrap();
    seed.manager.invalidate_settings_cache("warm_stream_busy");
    let docs = (0..32)
        .map(|n| {
            flapjack::types::Document::from_json(
                &serde_json::json!({"objectID":n.to_string(),"title":"anchor","pop":n}),
            )
            .unwrap()
        })
        .collect();
    seed.manager
        .add_documents_sync("warm_stream_busy", docs)
        .await
        .unwrap();
    drop(
        seed.manager
            .quiesce_tenant(&"warm_stream_busy".to_owned())
            .await
            .unwrap(),
    );
    drop(seed);
    let state = crate::test_helpers::TestStateBuilder::new(&temp).build_shared();
    let hold = state
        .manager
        .hold_rank_builds_over_for_test("warm_stream_busy", 16);
    state.manager.get_or_load("warm_stream_busy").unwrap();
    assert!(hold.wait_reached(std::time::Duration::from_secs(1)));
    let stop = Arc::new(AtomicBool::new(false));
    let _stop_on_exit = StopWarmup(stop.clone());
    let count = Arc::new(AtomicUsize::new(0));
    let wrote = Arc::new(tokio::sync::Notify::new());
    let writer = {
        let (state, stop, count, wrote) =
            (state.clone(), stop.clone(), count.clone(), wrote.clone());
        tokio::spawn(async move {
            while !stop.load(Ordering::Acquire) {
                let n = count.load(Ordering::Acquire);
                let doc = flapjack::types::Document::from_json(
                    &serde_json::json!({"objectID":"stream","title":"anchor","pop":n}),
                )
                .unwrap();
                state
                    .manager
                    .add_documents_sync("warm_stream_busy", vec![doc])
                    .await
                    .unwrap();
                count.fetch_add(1, Ordering::Release);
                wrote.notify_one();
            }
        })
    };
    notice(&wrote).await;
    let before = count.load(Ordering::Acquire);
    WARM_WRITES
        .set((count.clone(), wrote.clone(), before + 2))
        .expect("one writer coordination");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        warm_indexes(state.clone(), stop.clone()),
    )
    .await;
    let after = count.load(Ordering::Acquire);
    let pool_still_busy = !state.manager.startup_warmup_ready();
    stop.store(true, Ordering::Release);
    drop(hold);
    tokio::time::timeout(std::time::Duration::from_secs(1), writer)
        .await
        .unwrap()
        .unwrap();
    assert!(
        result.is_ok(),
        "steady published writes must not starve startup warming"
    );
    assert!(after >= before + 2, "writes must continue during warmup");
    assert!(
        pool_still_busy,
        "warmup must finish before the held replay/merge build is released"
    );
    assert!(state
        .manager
        .loaded_tenant_ids()
        .contains(&"warm_stream_idle".to_string()));
}
