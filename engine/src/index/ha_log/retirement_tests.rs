use super::*;
use serde_json::{json, Value};

const GRACE_ENV: &str = UPLOAD_OUTCOME_GRACE_ENV;

struct Grace(Option<std::ffi::OsString>);

impl Grace {
    fn seconds(value: &str) -> Self {
        let old = std::env::var_os(GRACE_ENV);
        std::env::set_var(GRACE_ENV, value);
        Self(old)
    }
}

impl Drop for Grace {
    fn drop(&mut self) {
        match &self.0 {
            Some(value) => std::env::set_var(GRACE_ENV, value),
            None => std::env::remove_var(GRACE_ENV),
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn barrier(root: &Path, name: &str, tenant: &str, identity: &str, ended: Option<Value>) -> PathBuf {
    let path = root.join(name);
    let mut value = json!({"tenant":tenant,"identity":identity,"key":"owned-test-key"});
    if let Some(ended) = ended {
        value["ended_at_ms"] = ended;
    }
    atomic_write(&path, &serde_json::to_vec(&value).unwrap()).unwrap();
    path
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
#[serial_test::serial]
fn retirement_grace_starts_at_first_observation_and_stamps_all_attempts() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    let paths: Vec<_> = [".ha-log-put-a.json", ".ha-snapshot-upload-b.json"]
        .iter()
        .map(|name| barrier(root.path(), name, "docs", "id", None))
        .collect();
    // Even an old file has no evidence of when its remote attempt ended.
    for path in &paths {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
            .unwrap();
    }
    let before = now_ms();
    assert!(has_uncertain_remote_upload(root.path(), "docs", "id").unwrap());
    let after = now_ms();
    let stamps: Vec<_> = paths
        .iter()
        .map(|path| {
            read(path)["ended_at_ms"]
                .as_u64()
                .expect("first retirement must stamp every matching attempt")
        })
        .collect();
    assert!(stamps.iter().all(|stamp| (before..=after).contains(stamp)));
    assert!(has_uncertain_remote_upload(root.path(), "docs", "id").unwrap());
    for (path, stamp) in paths.iter().zip(stamps) {
        assert_eq!(
            read(path)["ended_at_ms"],
            stamp,
            "a retry must not restart the grace"
        );
    }
}

#[test]
#[serial_test::serial]
fn retirement_grace_removes_all_expired_attempts_in_one_scan() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    for name in [".ha-log-put-a.json", ".ha-snapshot-upload-b.json"] {
        barrier(
            root.path(),
            name,
            "docs",
            "id",
            Some(json!(now_ms() - 2001)),
        );
    }
    assert!(!has_uncertain_remote_upload(root.path(), "docs", "id").unwrap());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
#[serial_test::serial]
fn retirement_grace_restamps_a_far_future_clock_without_shortening_the_hold() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    let path = barrier(
        root.path(),
        ".ha-log-put-future.json",
        "docs",
        "id",
        Some(json!(now_ms() + 60_000)),
    );
    let before = now_ms();
    assert!(has_uncertain_remote_upload(root.path(), "docs", "id").unwrap());
    let after = now_ms();
    assert!((before..=after).contains(&read(&path)["ended_at_ms"].as_u64().unwrap()));
}

#[test]
#[serial_test::serial]
fn retirement_grace_leaves_foreign_tenants_and_old_identities_untouched() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    let paths = [
        barrier(root.path(), ".ha-log-put-other.json", "other", "id", None),
        barrier(
            root.path(),
            ".ha-snapshot-upload-old.json",
            "docs",
            "old-id",
            Some(json!(1)),
        ),
    ];
    let before: Vec<_> = paths.iter().map(|p| std::fs::read(p).unwrap()).collect();
    assert!(!has_uncertain_remote_upload(root.path(), "docs", "id").unwrap());
    for (path, original) in paths.iter().zip(before) {
        assert_eq!(std::fs::read(path).unwrap(), original);
    }
}

#[test]
#[serial_test::serial]
fn retirement_grace_skips_an_attempt_removed_after_listing() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    let path = barrier(root.path(), ".ha-log-put-vanished.json", "docs", "id", None);
    let entries: Vec<_> = std::fs::read_dir(root.path()).unwrap().collect();
    std::fs::remove_file(path).unwrap();
    assert!(!scan_uncertain_remote_upload(entries.into_iter(), "docs", "id").unwrap());
}

#[test]
#[serial_test::serial]
fn retirement_grace_skips_not_found_from_the_directory_iterator() {
    let _grace = Grace::seconds("2");
    let entries = std::iter::once(Err(std::io::Error::from(std::io::ErrorKind::NotFound)));
    assert!(!scan_uncertain_remote_upload(entries, "docs", "id").unwrap());
}

#[test]
#[serial_test::serial]
fn retirement_grace_refuses_malformed_timestamps_without_rewriting_them() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    for value in [json!(null), json!("old"), json!(-1), json!(1.5)] {
        let path = barrier(
            root.path(),
            ".ha-log-put-malformed.json",
            "docs",
            "id",
            Some(value),
        );
        let before = std::fs::read(&path).unwrap();
        assert!(has_uncertain_remote_upload(root.path(), "docs", "id").is_err());
        assert_eq!(std::fs::read(path).unwrap(), before);
    }
}

#[test]
#[serial_test::serial]
fn retirement_grace_keeps_a_near_future_timestamp_and_its_full_hold() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    let path = barrier(
        root.path(),
        ".ha-log-put-near-future.json",
        "docs",
        "id",
        Some(json!(now_ms() + 1000)),
    );
    let before = std::fs::read(&path).unwrap();
    assert!(has_uncertain_remote_upload(root.path(), "docs", "id").unwrap());
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[test]
#[serial_test::serial]
fn retirement_grace_keeps_existing_barrier_validation_fail_closed() {
    let _grace = Grace::seconds("2");
    for body in [vec![b' '; 4097], b"{".to_vec()] {
        let root = tempfile::tempdir().unwrap();
        atomic_write(&root.path().join(".ha-log-put-invalid.json"), &body).unwrap();
        assert!(has_uncertain_remote_upload(root.path(), "docs", "id").is_err());
    }
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".ha-log-put-directory.json")).unwrap();
    assert!(has_uncertain_remote_upload(root.path(), "docs", "id").is_err());
    #[cfg(unix)]
    {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        std::fs::write(&real, b"{}").unwrap();
        std::os::unix::fs::symlink(&real, root.path().join(".ha-log-put-symlink.json")).unwrap();
        assert!(has_uncertain_remote_upload(root.path(), "docs", "id").is_err());
    }
}

#[test]
#[serial_test::serial]
fn retirement_grace_rejects_invalid_configuration_before_remote_setup() {
    let _credentials = super::super::tests::Credentials::local();
    for value in ["0", "-1", "", "wrong", "18446744073709551616"] {
        let _grace = Grace::seconds(value);
        let error = HaLogConfig::from_env()
            .err()
            .expect("invalid grace must refuse startup");
        assert!(error.to_string().contains(GRACE_ENV), "{error}");
    }
}

#[test]
#[serial_test::serial]
fn untracked_retirement_quarantine_is_durable_per_identity_and_retains_settled_proof() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    assert!(has_untracked_remote_upload(root.path(), "docs", "a").unwrap());
    let path = root.path().join(format!(
        ".ha-retirement-quarantine-{}.json",
        sha256(&serde_json::to_vec(&("docs", "a")).unwrap())
    ));
    let original = read(&path);
    assert!(has_untracked_remote_upload(root.path(), "docs", "a").unwrap());
    assert_eq!(read(&path), original);
    let mut elapsed = original.clone();
    elapsed["ended_at_ms"] = json!(now_ms() - 2001);
    atomic_write(&path, &serde_json::to_vec(&elapsed).unwrap()).unwrap();
    assert!(!has_untracked_remote_upload(root.path(), "docs", "a").unwrap());
    assert_eq!(read(&path), elapsed);
    assert!(!has_untracked_remote_upload(root.path(), "docs", "a").unwrap());
    assert!(has_untracked_remote_upload(root.path(), "docs", "b").unwrap());
    assert!(has_untracked_remote_upload(root.path(), "other", "a").unwrap());
    assert_eq!(read(&path), elapsed);
}

#[test]
#[serial_test::serial]
fn untracked_retirement_quarantine_restamps_future_and_refuses_corruption() {
    let _grace = Grace::seconds("2");
    let root = tempfile::tempdir().unwrap();
    assert!(has_untracked_remote_upload(root.path(), "docs", "id").unwrap());
    let path = std::fs::read_dir(root.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut value = read(&path);
    value["ended_at_ms"] = json!(now_ms() + 60000);
    atomic_write(&path, &serde_json::to_vec(&value).unwrap()).unwrap();
    let before = now_ms();
    assert!(has_untracked_remote_upload(root.path(), "docs", "id").unwrap());
    assert!((before..=now_ms()).contains(&read(&path)["ended_at_ms"].as_u64().unwrap()));
    for broken in [
        json!({"tenant":"foreign","identity":"id","ended_at_ms":0}),
        json!({"tenant":"docs","identity":"id","ended_at_ms":"bad"}),
    ] {
        let bytes = serde_json::to_vec(&broken).unwrap();
        atomic_write(&path, &bytes).unwrap();
        assert!(has_untracked_remote_upload(root.path(), "docs", "id").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn registration_refuses_while_retirement_operation_owns_identity() {
    let _credentials = super::super::tests::Credentials::local();
    for locked in [true, false] {
        let server = wiremock::MockServer::start().await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        let mut config = super::super::tests::config(&server.uri());
        config.identities.clear();
        manager.enable_ha_log(config).await.unwrap();
        let log = manager.ha_log().unwrap();
        let slot = Arc::new(Mutex::new(None));
        log.retirements
            .lock()
            .unwrap()
            .insert(("docs".into(), "unique-docs".into()), slot.clone());
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        if !locked {
            *slot.lock().await = Some(tokio::spawn(async move {
                let _ = wait.await;
                Ok(RemovalOutcome::Unknown)
            }));
        }
        let owner = if locked {
            Some(slot.lock().await)
        } else {
            None
        };
        let before =
            std::fs::read(root.path().join(super::super::registry::REGISTRY_FILE)).unwrap();
        let outcome = log
            .register_index(
                &manager,
                IndexRegistration {
                    tenant_id: "docs".into(),
                    identity: "unique-docs".into(),
                    bucket: "test".into(),
                    region: "us-east-1".into(),
                    prefix: String::new(),
                    snapshots: false,
                },
            )
            .await
            .unwrap();
        let after = std::fs::read(root.path().join(super::super::registry::REGISTRY_FILE)).unwrap();
        let published = log.contains_index("docs");
        drop(owner);
        let _ = release.send(());
        if let Some(handle) = slot.lock().await.take() {
            handle.await.unwrap().unwrap();
        }
        manager.graceful_shutdown().await;
        assert!(
            matches!(outcome, RegistrationOutcome::Busy),
            "registration escaped active retirement (locked={locked})"
        );
        assert!(!published, "retirement failed to exclude a late context");
        assert_eq!(
            after, before,
            "refused registration changed durable membership"
        );
    }
}

use super::super::{pipeline_tests::PipelineOn, tests::Credentials};
use crate::types::Document;

struct RetireFixture {
    root: tempfile::TempDir,
    _next_root: tempfile::TempDir,
    _store: wiremock::MockServer,
    manager: Arc<IndexManager>,
    next: Arc<IndexManager>,
    log: Arc<HaLog>,
    context: HaIndexContext,
    apply_hold: Option<tokio::sync::OwnedSemaphorePermit>,
    ack: Value,
    _env: (Grace, Credentials, PipelineOn),
}

impl RetireFixture {
    async fn new(pipeline: bool) -> Self {
        let env = (Grace::seconds("2"), Credentials::local(), PipelineOn::new());
        std::env::set_var("FLAPJACK_HA_PIPELINE", if pipeline { "1" } else { "0" });
        let root = tempfile::tempdir().unwrap();
        let (store, manager, log) = super::super::tests::capture_writer_fixture(root.path()).await;
        let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
        let apply_hold = if pipeline {
            Some(oplog.acquire_snapshot().await.unwrap())
        } else {
            None
        };
        let task = manager
            .add_documents(
                "docs",
                vec![Document::from_json(&json!({"objectID":"queued-ack", "counter":19})).unwrap()],
            )
            .unwrap();
        manager.wait_for_write_durable(&task.id).await.unwrap();
        if pipeline {
            assert!(
                !log.task_published(&manager.get_task(&task.id).unwrap())
                    .unwrap(),
                "fixture must acknowledge while old APPLY is blocked"
            );
        }
        let context = log.index_context("docs").unwrap();
        let next_root = tempfile::tempdir().unwrap();
        let next = IndexManager::new(next_root.path());
        Self {
            root,
            _next_root: next_root,
            _store: store,
            manager,
            next,
            log,
            context,
            apply_hold,
            ack: Value::Null,
            _env: env,
        }
    }

    async fn takeover(&mut self) {
        self.next.create_tenant("docs").unwrap();
        self.next
            .enable_ha_log(self.log.config.clone())
            .await
            .unwrap();
        assert!(self
            .next
            .ha_log()
            .unwrap()
            .promote(&self.next, "docs", 2)
            .await
            .unwrap());
        self.ack = self
            .next
            .get_document("docs", "queued-ack")
            .unwrap()
            .unwrap()
            .to_json();
    }

    async fn fence(&mut self) {
        fencing::observe_writer(
            &self.manager,
            &self.log.config,
            "docs",
            &self.context.upload,
            true,
        )
        .await
        .unwrap();
        drop(self.apply_hold.take());
        assert!(!self.context.upload.writable.load(Ordering::Acquire));
    }

    async fn finish(mut self, removed: bool) -> String {
        drop(self.apply_hold.take());
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            self.log
                .retire_index(&self.manager, "docs", "unique-docs", ()),
        )
        .await;
        let detail = match &result {
            Ok(Ok(_)) => "completed".to_owned(),
            Ok(Err(error)) => error.to_string(),
            Err(error) => error.to_string(),
        };
        let absent =
            self.log.index_context("docs").is_none() && !self.root.path().join("docs").exists();
        let retained =
            self.log.index_context("docs").is_some() && self.root.path().join("docs").exists();
        self.manager.graceful_shutdown().await;
        self.next.graceful_shutdown().await;
        assert_eq!(self.ack["counter"], 19, "ACK survived in the successor");
        let outcome = result.expect("retirement leaked a live operation");
        if removed {
            assert!(
                matches!(outcome, Ok(RemovalOutcome::Removed)) && absent,
                "first retirement failed for confirmed takeover: {detail}"
            );
        } else {
            assert!(
                outcome.is_err() && retained,
                "retirement discarded a different failed drain/upload: {detail}"
            );
        }
        detail
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn retirement_first_call_discards_only_a_confirmed_superseded_queue() {
    confirmed_retirement(true).await;
    confirmed_retirement(false).await;
    unconfirmed_hold_refuses_retirement().await;
    different_failure_refuses_retirement().await;
    uncertain_upload_refuses_retirement().await;
}

async fn confirmed_retirement(pipeline: bool) {
    let mut f = RetireFixture::new(pipeline).await;
    f.takeover().await;
    f.fence().await;
    f.finish(true).await;
}

async fn unconfirmed_hold_refuses_retirement() {
    let mut f = RetireFixture::new(true).await;
    f.context
        .hold("writer superseded by a confirmed takeover; rebuild on restart");
    f.takeover().await;
    f.fence().await;
    f.finish(false).await;
}

async fn different_failure_refuses_retirement() {
    let mut f = RetireFixture::new(true).await;
    f.takeover().await;
    f.fence().await;
    f.context.fail_pipeline(&FlapjackError::Io(
        "unrelated storage failure after takeover".into(),
    ));
    f.finish(false).await;
}

async fn uncertain_upload_refuses_retirement() {
    let mut f = RetireFixture::new(true).await;
    f.takeover().await;
    f.fence().await;
    barrier(
        f.root.path(),
        ".ha-log-put-uncertain.json",
        "docs",
        "unique-docs",
        None,
    );
    assert!(f
        .finish(false)
        .await
        .contains("remote upload outcome is uncertain"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn retirement_pending_put_loses_to_takeover_without_acknowledgement() {
    let mut f = RetireFixture::new(true).await;
    let upload = Arc::clone(&f.context.upload);
    let gate = upload.apply_gate.lock().await;
    let oplog = f.manager.get_existing_oplog("docs").unwrap().unwrap();
    let before = oplog.committed_read_ceiling().unwrap();
    let task = f
        .manager
        .add_documents(
            "docs",
            vec![Document::from_json(&json!({"objectID":"unacknowledged", "counter":1})).unwrap()],
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while oplog.committed_read_ceiling().unwrap() <= before {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    f.takeover().await;
    // Persist the old batch; its conditional PUT loses to the stored takeover.
    let result = upload_once(&f.manager, &f.log.config, "docs", &upload).await;
    assert!(
        matches!(result, Err(FlapjackError::HaWriterSuperseded)),
        "{result:?}"
    );
    let journal = upload.journal.lock().await;
    let key = log_key("unique-docs", journal.pending.as_ref().unwrap().slot);
    let own_wire = journal.pending_wire.clone().unwrap();
    drop(journal);
    let canonical = f.log.config.get(&key).await.unwrap().unwrap();
    assert_ne!(canonical, own_wire.as_bytes());
    assert_eq!(
        serde_json::from_slice::<Value>(&canonical).unwrap()["record_type"],
        "takeover"
    );
    assert!(
        matches!(
            f.log.confirm_client_task(&f.manager, &task.id).await,
            Err(FlapjackError::WriteAckTimeout)
        ),
        "unconfirmed save must return ambiguous503"
    );
    assert!(f
        .next
        .get_document("docs", "unacknowledged")
        .unwrap()
        .is_none());
    assert!(!upload.writable.load(Ordering::Acquire));
    drop(gate);
    f.finish(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn retirement_failed_superseded_mark_revokes_the_drain_exception() {
    let mut f = RetireFixture::new(true).await;
    let upload = Arc::clone(&f.context.upload);
    let gate = upload.apply_gate.lock().await;
    f.takeover().await;
    let mark = f.root.path().join(".ha-rebuild-docs.json");
    std::fs::create_dir(&mark).unwrap();
    let journal = upload.journal.lock().await;
    let wire = f
        .log
        .config
        .get(&log_key("unique-docs", journal.cursor.slot + 1))
        .await
        .unwrap()
        .unwrap();
    let observed = fencing::fence_takeover(&f.manager, "docs", &upload, &journal, &wire);
    assert!(
        observed.is_err(),
        "marker persistence unexpectedly succeeded"
    );
    assert!(!upload.superseded.load(Ordering::Acquire));
    assert!(!upload.writable.load(Ordering::Acquire));
    drop(journal);
    // Remove the obstruction: only the failed drain may refuse retirement.
    std::fs::remove_dir(mark).unwrap();
    drop(gate);
    f.finish(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn superseded_stopped_queue_refuses_drain_until_retirement() {
    let mut f = RetireFixture::new(true).await;
    f.takeover().await;
    f.fence().await;
    f.context.upload.stopped.store(true, Ordering::Release);
    assert!(!f.context.retiring_superseded());
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        f.manager.drain_target_write_queue(&"docs".into()),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, Err(FlapjackError::HaWriterSuperseded)),
        "{result:?}"
    );
    f.finish(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn superseded_retiring_generation_refuses_an_older_queue_certificate() {
    let mut f = RetireFixture::new(true).await;
    f.takeover().await;
    f.fence().await;
    let owner = f
        .manager
        .write_task_handles
        .get("docs")
        .unwrap()
        .value()
        .clone();
    let result = tokio::time::timeout(Duration::from_secs(5), owner.drain("docs".into()))
        .await
        .unwrap();
    assert!(matches!(result, Err(FlapjackError::HaWriterSuperseded)));
    assert_eq!(
        owner.closed_ha_pipeline_generation(),
        Some(f.context.generation())
    );
    // A replacement registration must not borrow the previous owner's close proof.
    let replacement = Arc::new(IndexUpload::new(
        &f.log.config,
        f.context.registration(),
        uuid::Uuid::new_v4(),
    ));
    let journal = f.context.upload.journal.lock().await;
    let wire = f
        .log
        .config
        .get(&log_key("unique-docs", journal.cursor.slot + 1))
        .await
        .unwrap()
        .unwrap();
    assert!(fencing::fence_takeover(&f.manager, "docs", &replacement, &journal, &wire).unwrap());
    drop(journal);
    replacement.stopped.store(true, Ordering::Release);
    replacement.retired.store(true, Ordering::Release);
    let current = HaIndexContext {
        upload: replacement,
    };
    assert!(current.retiring_superseded() && current.stopped());
    f.log
        .indexes
        .write()
        .unwrap()
        .insert("docs".into(), Arc::clone(&current.upload));
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        f.manager.drain_target_write_queue(&"docs".into()),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, Err(FlapjackError::HaWriterSuperseded)),
        "{result:?}"
    );
    assert!(f.manager.write_task_handles.contains_key("docs"));
    f.log
        .indexes
        .write()
        .unwrap()
        .insert("docs".into(), Arc::clone(&f.context.upload));
    f.finish(true).await;
}
