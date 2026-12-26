//! A stored own append is not evidence that no newer writer follows it.
use super::*;
use serde_json::json;
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

struct HoldUploader(Option<std::ffi::OsString>);
impl HoldUploader {
    fn new(root: &Path) -> Self {
        let file = root.join("hold-background-uploader");
        std::fs::write(&file, b"hold").unwrap();
        let previous = std::env::var_os("FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE");
        std::env::set_var("FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE", file);
        Self(previous)
    }
}
impl Drop for HoldUploader {
    fn drop(&mut self) {
        match self.0.take() {
            Some(value) => std::env::set_var("FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE", value),
            None => std::env::remove_var("FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE"),
        }
    }
}

async fn store(
    cfg: &HaLogConfig,
    cursor: &mut Cursor,
    kind: &str,
    writer: &str,
    promotion: u64,
    entries: Vec<OpLogEntry>,
) -> LogObject {
    let mut object =
        LogObject::new("docs", "unique-docs", cursor, entries, writer, promotion).unwrap();
    object.record_type = kind.into();
    let wire = serde_json::to_vec(&object).unwrap();
    cfg.create(&log_key("unique-docs", object.slot), &wire)
        .await
        .unwrap();
    *cursor = LogObject::decode_stored_after(&wire, "docs", "unique-docs", cursor)
        .unwrap()
        .1;
    object
}

struct Image {
    root: tempfile::TempDir,
    server: MockServer,
    cfg: HaLogConfig,
    own: Vec<u8>,
    _hold: HoldUploader,
}

async fn image(pipeline: bool, takeover: bool, extra_own: bool) -> Image {
    let server = MockServer::start().await;
    tests::mock_persistent_log(&server).await;
    let root = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    let rows: Vec<_> = (1..=6).map(|seq| OpLogEntry {
        seq, timestamp_ms: seq, node_id: "old".into(), tenant_id: "docs".into(),
        op_type: "upsert".into(),
        payload: json!({"objectID":seq.to_string(),"body":{"objectID":seq.to_string(),"marker":"own"}}),
    }).collect();
    manager.replay_ha_entries("docs", &rows).await.unwrap();
    let settings = crate::index::settings::IndexSettings {
        replicas: Some(vec!["docs-view".into()]),
        ..Default::default()
    };
    let settings = replica_views::normalize_settings("docs", settings).unwrap();
    settings
        .save(root.path().join("docs/settings.json"))
        .unwrap();
    manager
        .materialize_ha_replica_views("docs", &settings)
        .unwrap();
    manager.graceful_shutdown().await;
    drop(manager);
    let mut cfg = tests::config(&server.uri());
    cfg.pipeline = pipeline;
    cfg.io_timeout = Duration::from_secs(2);
    cfg.prepare_registrations(root.path()).unwrap();
    let mut journal = Journal::fresh("unique-docs", "");
    let mut cursor = Cursor::default();
    let intent = store(
        &cfg,
        &mut cursor,
        "takeover",
        &journal.own_writer_id,
        1,
        vec![],
    )
    .await;
    journal.cursor = cursor.clone();
    journal.leadership = Leadership::default().after(&intent).unwrap();
    journal.role = Role::Writer;
    journal.takeover_slot = Some(1);
    // Three rows in the uncertain object, plus three locally committed rows
    // behind it: startup must inspect the remote tail before uploading backlog.
    let pending = store(
        &cfg,
        &mut cursor,
        "batch",
        &journal.own_writer_id,
        1,
        rows[..3].to_vec(),
    )
    .await;
    let own = serde_json::to_vec(&pending).unwrap();
    journal.pending_wire = Some(String::from_utf8(own.clone()).unwrap());
    journal.pending = Some(pending);
    journal
        .save(&root.path().join("docs").join(STATE_FILE))
        .unwrap();
    if extra_own {
        let row = OpLogEntry {
            seq: 4,
            timestamp_ms: 4,
            node_id: "old".into(),
            tenant_id: "docs".into(),
            op_type: "upsert".into(),
            payload: json!({"objectID":"4","body":{"objectID":"4"}}),
        };
        store(
            &cfg,
            &mut cursor,
            "batch",
            &journal.own_writer_id,
            1,
            vec![row],
        )
        .await;
    }
    if takeover {
        store(&cfg, &mut cursor, "takeover", "other-writer", 2, vec![]).await;
    }
    let hold = HoldUploader::new(root.path());
    Image {
        root,
        server,
        cfg,
        own,
        _hold: hold,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn restart_own_pending_before_takeover_never_becomes_ready() {
    let _credentials = tests::Credentials::local();
    for pipeline in [false, true] {
        let fixture = image(pipeline, true, false).await;
        let watch = StartupRebuildWatch::capture(fixture.root.path(), &fixture.cfg);
        let manager = IndexManager::new(fixture.root.path());
        // A preloaded native reader must not bypass the startup fence.
        assert!(manager.get_document("docs", "1").unwrap().is_some());
        manager.enable_ha_log(fixture.cfg.clone()).await.unwrap();
        let log = manager.ha_log().unwrap();
        let upload = log.index_upload("docs").unwrap();
        assert!(
            !upload.ready.load(Ordering::Acquire),
            "superseded restart became ready"
        );
        assert!(log.admit("docs").is_err());
        assert!(manager.check_ha_read_health("docs").is_err());
        assert!(manager.get_document("docs", "1").is_err());
        assert!(manager.search("docs", "", None, None, 10).is_err());
        assert!(manager.ha_replica_primary("docs-view").is_err());
        assert!(manager.search("docs-view", "", None, None, 10).is_err());
        assert!(
            watch.claim_restart(),
            "takeover must request classified startup restart"
        );
        assert_eq!(
            fixture
                .cfg
                .get(&log_key("unique-docs", 2))
                .await
                .unwrap()
                .unwrap(),
            fixture.own
        );
        manager.graceful_shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn restart_own_pending_without_takeover_is_settled_once() {
    let _credentials = tests::Credentials::local();
    for pipeline in [false, true] {
        let fixture = image(pipeline, false, false).await;
        let watch = StartupRebuildWatch::capture(fixture.root.path(), &fixture.cfg);
        let manager = IndexManager::new(fixture.root.path());
        manager.enable_ha_log(fixture.cfg.clone()).await.unwrap();
        let log = manager.ha_log().unwrap();
        let upload = log.index_upload("docs").unwrap();
        assert!(upload.ready.load(Ordering::Acquire));
        assert!(log.admit("docs").is_ok());
        let journal = upload.journal.lock().await;
        assert!(
            journal.pending.is_none(),
            "startup left its own stored slot uncertain"
        );
        assert_eq!(journal.cursor.slot, 2);
        assert_eq!(journal.cursor.source_seq, 3);
        assert_eq!(journal.cursor.hash, sha256(&fixture.own));
        assert_eq!(upload.confirmed.load(Ordering::Acquire), 3);
        drop(journal);
        assert_eq!(manager.tenant_doc_count("docs"), Some(6));
        assert!(!watch.claim_restart());
        let requests = fixture.server.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.method.as_str() == "PUT"
                    && r.url.path().ends_with("00000000000000000002"))
                .count(),
            1,
            "stored own slot was appended twice"
        );
        assert_eq!(
            fixture
                .cfg
                .get(&log_key("unique-docs", 2))
                .await
                .unwrap()
                .unwrap(),
            fixture.own
        );
        // Release the real uploader only after checking settlement's frontier.
        std::fs::remove_file(fixture.root.path().join("hold-background-uploader")).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while upload.confirmed.load(Ordering::Acquire) < 6 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let wire = fixture
            .cfg
            .get(&log_key("unique-docs", 3))
            .await
            .unwrap()
            .unwrap();
        let backlog: LogObject = serde_json::from_slice(&wire).unwrap();
        assert_eq!(
            backlog
                .entries
                .iter()
                .map(|row| row.seq)
                .collect::<Vec<_>>(),
            vec![4, 5, 6]
        );
        assert_eq!(
            fixture
                .server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.method.as_str() == "PUT"
                    && r.url.path().ends_with("00000000000000000003"))
                .count(),
            1
        );
        let follower_root = tempfile::tempdir().unwrap();
        let follower = IndexManager::new(follower_root.path());
        follower.create_tenant("docs").unwrap();
        let mut cfg = tests::config(&fixture.server.uri());
        cfg.pipeline = pipeline;
        cfg.io_timeout = Duration::from_secs(2);
        follower.enable_ha_log(cfg).await.unwrap();
        let follower_log = follower.ha_log().unwrap();
        let followed = follower_log.index_upload("docs").unwrap();
        assert_eq!(followed.journal.lock().await.cursor.source_seq, 6);
        assert_eq!(followed.journal.lock().await.cursor.hash, sha256(&wire));
        assert_eq!(follower.tenant_doc_count("docs"), Some(6));
        for seq in 1..=6 {
            let doc = follower
                .get_document("docs", &seq.to_string())
                .unwrap()
                .unwrap();
            assert_eq!(doc.id, seq.to_string());
            assert_eq!(doc.to_json()["marker"], json!("own"));
        }
        follower.graceful_shutdown().await;
        manager.graceful_shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn running_settlement_probes_takeover_in_the_same_pass() {
    let _credentials = tests::Credentials::local();
    let fixture = image(false, true, false).await;
    let manager = IndexManager::new(fixture.root.path());
    assert!(manager.get_document("docs", "1").unwrap().is_some());
    // Install the running writer's uncertain journal without startup settling it.
    let upload = Arc::new(tests::pending_upload(&fixture.cfg));
    *upload.journal.lock().await =
        Journal::load(&std::fs::read(fixture.root.path().join("docs").join(STATE_FILE)).unwrap())
            .unwrap();
    std::fs::remove_file(fixture.root.path().join("hold-background-uploader")).unwrap();
    start_observer(&manager, &fixture.cfg, &upload);
    let mut poll_at = tokio::time::Instant::now() + Duration::from_secs(60);
    let _schedule = advance_writer(&manager, &fixture.cfg, "docs", &upload, &mut poll_at).await;
    wait_fenced(&upload).await;
    assert!(!upload.writable.load(Ordering::Acquire));
    let journal = upload.journal.lock().await;
    assert_eq!(journal.cursor.source_seq, 3);
    assert_eq!(journal.cursor.hash, sha256(&fixture.own));
    assert_eq!(upload.confirmed.load(Ordering::Acquire), 3);
    drop(journal);
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn restart_unknown_own_suffix_stays_unready() {
    let _credentials = tests::Credentials::local();
    let fixture = image(false, true, true).await;
    let manager = IndexManager::new(fixture.root.path());
    manager.enable_ha_log(fixture.cfg.clone()).await.unwrap();
    let log = manager.ha_log().unwrap();
    assert!(!log
        .index_upload("docs")
        .unwrap()
        .ready
        .load(Ordering::Acquire));
    assert!(log.admit("docs").is_err());
    assert!(manager.check_ha_read_health("docs").is_err());
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn restart_unreachable_tail_is_not_no_takeover() {
    let _credentials = tests::Credentials::local();
    let fixture = image(false, false, false).await;
    Mock::given(method("GET"))
        .and(path(format!("/test/{}", log_key("unique-docs", 3))))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .mount(&fixture.server)
        .await;
    let manager = IndexManager::new(fixture.root.path());
    let result = manager.enable_ha_log(fixture.cfg.clone()).await;
    if let Some(log) = manager.ha_log() {
        assert!(
            !log.index_upload("docs")
                .unwrap()
                .ready
                .load(Ordering::Acquire),
            "unreachable tail was treated as no takeover"
        );
        assert!(log.admit("docs").is_err());
    } else {
        assert!(result.is_err());
    }
    manager.graceful_shutdown().await;
}

async fn publish_note(
    cfg: &HaLogConfig,
    cursor: Cursor,
    floor: u64,
    writer: &str,
    promotion: u64,
) -> (String, Vec<u8>) {
    let note = SnapshotNote {
        format: 1,
        tenant_id: "docs".into(),
        index_identity: "unique-docs".into(),
        snapshot_key: format!("snapshots/unique-docs/{:020}-probe.tar.gz", cursor.slot),
        snapshot_sha256: "0".repeat(64),
        cursor,
        floor,
        promotion_number: promotion,
        writer_id: writer.into(),
    };
    let key = format!("{}.json", note.snapshot_key);
    let wire = serde_json::to_vec(&note).unwrap();
    cfg.create(&key, &wire).await.unwrap();
    (key, wire)
}

async fn recent_end_cannot_hide_tail(observer: bool, floor: bool) {
    let _credentials = tests::Credentials::local();
    let fixture = image(false, false, false).await;
    let manager = IndexManager::new(fixture.root.path());
    manager.get_document("docs", "1").unwrap();
    let upload = Arc::new(tests::pending_upload(&fixture.cfg));
    let journal =
        Journal::load(&std::fs::read(fixture.root.path().join("docs").join(STATE_FILE)).unwrap())
            .unwrap();
    let (_, mut tail) =
        LogObject::decode_stored_after(&fixture.own, "docs", "unique-docs", &journal.cursor)
            .unwrap();
    *upload.journal.lock().await = journal;
    upload.confirm_applied_end(tokio::time::Instant::now().into_std(), 1);
    // S+1 is absent, while the checked End predates this newly visible suffix.
    let mut missing =
        LogObject::new("docs", "unique-docs", &tail, vec![], "other-writer", 2).unwrap();
    missing.record_type = "takeover".into();
    tail = LogObject::decode_stored_after(
        &serde_json::to_vec(&missing).unwrap(),
        "docs",
        "unique-docs",
        &tail,
    )
    .unwrap()
    .1;
    if floor {
        publish_note(&fixture.cfg, tail, 3, "other-writer", 2).await;
    } else {
        store(
            &fixture.cfg,
            &mut tail,
            "takeover",
            "newer-writer",
            3,
            vec![],
        )
        .await;
    }
    assert!(!upload.full_check_due(), "fixture needs fresh End evidence");
    std::fs::remove_file(fixture.root.path().join("hold-background-uploader")).unwrap();
    if observer {
        fencing::observe_running_writer(&manager, &fixture.cfg, "docs", &upload, false)
            .await
            .unwrap();
    } else {
        start_observer(&manager, &fixture.cfg, &upload);
        let mut poll_at = tokio::time::Instant::now() + Duration::from_secs(60);
        advance_writer(&manager, &fixture.cfg, "docs", &upload, &mut poll_at).await;
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while upload.held.lock().unwrap().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("forced observation was postponed");
    let reason = upload.held.lock().unwrap().clone();
    assert!(
        reason
            .as_deref()
            .is_some_and(|reason| reason.contains(if floor { "snapshot floor" } else { "hole" })),
        "fresh cached End hid the {} behind own S via {}: {reason:?}",
        if floor {
            "snapshot floor"
        } else {
            "higher foreign slot"
        },
        if observer { "observer" } else { "uploader" }
    );
    assert!(upload.end_confirmed_at_ms().is_none());
    assert_eq!(upload.confirmed.load(Ordering::Acquire), 3);
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn periodic_settlement_with_recent_end_detects_higher_foreign_slot() {
    recent_end_cannot_hide_tail(true, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn periodic_settlement_with_recent_end_detects_snapshot_floor() {
    recent_end_cannot_hide_tail(true, true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn running_settlement_with_recent_end_detects_higher_foreign_slot() {
    recent_end_cannot_hide_tail(false, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn running_settlement_with_recent_end_detects_snapshot_floor() {
    recent_end_cannot_hide_tail(false, true).await;
}

// A standalone running copy avoids both startup's proof and write-collision fencing.
async fn running_copy(fixture: &Image) -> (Arc<IndexManager>, Arc<IndexUpload>) {
    let manager = IndexManager::new(fixture.root.path());
    manager.get_document("docs", "1").unwrap();
    let upload = Arc::new(tests::pending_upload(&fixture.cfg));
    *upload.journal.lock().await =
        Journal::load(&std::fs::read(fixture.root.path().join("docs").join(STATE_FILE)).unwrap())
            .unwrap();
    let gate = upload.apply_gate.lock().await;
    assert!(!upload_once(&manager, &fixture.cfg, "docs", &upload)
        .await
        .unwrap());
    drop(gate);
    let log = tests::membership_log(fixture.cfg.clone(), Arc::clone(&upload));
    manager.ha_log.set(log).ok().unwrap();
    (manager, upload)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn running_takeover_get_always_300ms_finishes_and_refuses_search() {
    let _credentials = tests::Credentials::local();
    let fixture = image(false, true, false).await;
    let (manager, upload) = running_copy(&fixture).await;
    let key = log_key("unique-docs", 3);
    let bytes = fixture.cfg.get(&key).await.unwrap().unwrap();
    Mock::given(method("GET"))
        .and(path(format!("/test/{key}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(bytes)
                .set_delay(Duration::from_millis(300)),
        )
        .with_priority(1)
        .mount(&fixture.server)
        .await;
    // One 300ms GET is below the normal two-second I/O limit. No new write
    // may rescue the observer by colliding with the takeover.
    tokio::time::timeout(
        Duration::from_secs(2),
        fencing::observe_running_writer(&manager, &fixture.cfg, "docs", &upload, true),
    )
    .await
    .expect("responsive takeover check exceeded its I/O bound")
    .unwrap();
    assert!(
        upload.superseded.load(Ordering::Acquire),
        "300ms takeover was never fenced"
    );
    assert!(manager.search("docs", "", None, None, 10).is_err());
    assert!(manager.search("docs-view", "", None, None, 10).is_err());
    assert!(manager.ha_log().unwrap().admit("docs").is_err());
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn running_probe_discards_end_when_cursor_moves_before_use() {
    let _credentials = tests::Credentials::local();
    let fixture = image(false, false, false).await;
    let (manager, upload) = running_copy(&fixture).await;
    let arrived = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *upload.before_probe_use.lock().unwrap() = Some((arrived.clone(), release.clone()));
    let probe_manager = manager.clone();
    let probe_upload = upload.clone();
    let cfg = fixture.cfg.clone();
    let probe = tokio::spawn(async move {
        fencing::observe_running_writer(&probe_manager, &cfg, "docs", &probe_upload, true).await
    });
    tokio::time::timeout(Duration::from_secs(2), arrived.notified())
        .await
        .unwrap();
    // This barrier is after the End read and before use. Neither lock may be
    // held there; prove a real conditional save can change the captured cursor.
    let gate = upload
        .apply_gate
        .try_lock()
        .expect("probe read/use held apply_gate");
    assert!(!upload_once(&manager, &fixture.cfg, "docs", &upload)
        .await
        .unwrap());
    assert_eq!(upload.journal.lock().await.cursor.source_seq, 6);
    drop(gate);
    release.notify_one();
    probe.await.unwrap().unwrap();
    assert!(
        upload.end_confirmed_at_ms().is_none(),
        "stale End was published at the new cursor"
    );
    assert!(upload.held.lock().unwrap().is_none());
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn running_slow_probe_with_continuous_saves_preserves_every_ack() {
    let _credentials = tests::Credentials::local();
    let mut fixture = image(false, false, false).await;
    // Use the normal 10s HA limit: a blocking check still fails because GET stays held until every acknowledgement.
    fixture.cfg.ack_timeout = Duration::from_secs(10);
    fixture.cfg.snapshot_timeout = Duration::from_secs(1_800);
    fixture.cfg.pool = Arc::new(std::sync::OnceLock::new());
    let manager = IndexManager::new(fixture.root.path());
    manager.enable_ha_log(fixture.cfg.clone()).await.unwrap();
    let log = manager.ha_log().unwrap();
    let upload = log.index_upload("docs").unwrap();
    let key = {
        let journal = upload.journal.lock().await;
        publish_note(
            &fixture.cfg,
            journal.cursor.clone(),
            0,
            &journal.own_writer_id,
            1,
        )
        .await
        .0
    };
    let held = probe_store_barrier::HeldGet::new(&fixture.cfg, key);
    let probe_manager = manager.clone();
    let probe_upload = upload.clone();
    let cfg = fixture.cfg.clone();
    let probe = tokio::spawn(async move {
        fencing::observe_running_writer(&probe_manager, &cfg, "docs", &probe_upload, true).await
    });
    tokio::time::timeout(Duration::from_secs(5), held.entered())
        .await
        .unwrap();
    std::fs::remove_file(fixture.root.path().join("hold-background-uploader")).unwrap();
    for n in 0..12 {
        let result = manager
            .add_documents_durable(
                "docs",
                vec![
                    crate::types::Document::from_json(&json!({"objectID":format!("busy-{n}")}))
                        .unwrap(),
                ],
            )
            .await;
        assert!(
            result.is_ok(),
            "held GET blocked acknowledgements: save={n} result={result:?}"
        );
        held.assert_unanswered();
    }
    held.assert_unanswered();
    held.release();
    // Own successful PUTs may already have proved the check's fixed target.
    tokio::time::timeout(Duration::from_secs(5), probe)
        .await
        .expect("released check did not finish")
        .unwrap()
        .unwrap();
    let mut tail = upload.journal.lock().await.cursor.clone();
    let takeover = store(
        &fixture.cfg,
        &mut tail,
        "takeover",
        "other-writer",
        2,
        vec![],
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !upload.superseded.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("periodic check missed the takeover after barrier release");
    assert!(manager.search("docs", "", None, None, 10).is_err());
    let mut rows = Vec::new();
    for slot in 1..takeover.slot {
        let wire = fixture
            .cfg
            .get(&log_key("unique-docs", slot))
            .await
            .unwrap()
            .unwrap();
        let object: LogObject = serde_json::from_slice(&wire).unwrap();
        rows.extend(object.entries);
    }
    assert_eq!(
        rows.iter().map(|row| row.seq).collect::<Vec<_>>(),
        (1..=18).collect::<Vec<_>>(),
        "acknowledged rows were lost or doubled"
    );
    let follower_root = tempfile::tempdir().unwrap();
    let follower = IndexManager::new(follower_root.path());
    follower.create_tenant("docs").unwrap();
    follower.replay_ha_entries("docs", &rows).await.unwrap();
    assert_eq!(follower.tenant_doc_count("docs"), Some(18));
    for n in 0..12 {
        assert!(follower
            .get_document("docs", &format!("busy-{n}"))
            .unwrap()
            .is_some());
    }
    follower.graceful_shutdown().await;
    manager.graceful_shutdown().await;
}

fn start_observer(manager: &Arc<IndexManager>, cfg: &HaLogConfig, upload: &Arc<IndexUpload>) {
    let log = tests::membership_log(cfg.clone(), upload.clone());
    manager.ha_log.set(log.clone()).ok().unwrap();
    let context = HaIndexContext {
        upload: upload.clone(),
    };
    log.track_index_worker(
        &context,
        tokio::spawn(fencing::run_observer(
            Arc::downgrade(manager),
            Arc::downgrade(&log),
            context.clone(),
        )),
    );
}

async fn wait_fenced(upload: &IndexUpload) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !upload.superseded.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("settlement postponed the takeover probe");
}

#[path = "refresh_probe_tests.rs"]
mod refresh_probe_tests;

#[path = "renewal_probe_tests.rs"]
mod renewal_probe_tests;
