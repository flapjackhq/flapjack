use super::*;
use crate::index::ha_log::task_numbers::{retry_results as retry, TaskFrame};
use crate::index::oplog::OpLog;
use std::fs;
struct Flag(Option<std::ffi::OsString>);
impl Flag {
    fn on() -> Self {
        let old = std::env::var_os("FLAPJACK_HA_RETRY_RESULTS");
        std::env::set_var("FLAPJACK_HA_RETRY_RESULTS", "1");
        Self(old)
    }
    fn off(&self) {
        std::env::set_var("FLAPJACK_HA_RETRY_RESULTS", "0");
    }
}
impl Drop for Flag {
    fn drop(&mut self) {
        match self.0.take() {
            Some(old) => std::env::set_var("FLAPJACK_HA_RETRY_RESULTS", old),
            None => std::env::remove_var("FLAPJACK_HA_RETRY_RESULTS"),
        }
    }
}
fn receipt(number: i64, expires: u64) -> retry::Record {
    retry::Record {
        index: "docs".into(),
        key: format!("{number:064x}"),
        fingerprint: "b".repeat(64),
        expires,
        number,
        ids: vec!["one".into()],
        at: chrono::DateTime::from_timestamp_millis((expires - retry::RETENTION_MS) as i64)
            .unwrap()
            .to_rfc3339(),
        ..Default::default()
    }
}
struct Fixture {
    _root: tempfile::TempDir,
    index: crate::index::Index,
    log: OpLog,
}
impl Fixture {
    fn new(expires: u64) -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("docs");
        let index = crate::index::Index::create_in_dir(&path).unwrap();
        let log = OpLog::open(&path.join("oplog"), "docs", "fixture").unwrap();
        let fixture = Self {
            _root: root,
            index,
            log,
        };
        fixture.append(701, expires);
        retry::Ledger::load_owned(&fixture.log, fixture.path(), 1).unwrap();
        fixture
    }
    fn path(&self) -> &Path {
        self.index.path()
    }
    fn append(&self, number: i64, expires: u64) {
        let mut payload = serde_json::json!({"objectID":"one"});
        receipt(number, expires).insert(&mut payload).unwrap();
        TaskFrame {
            number,
            ordinal: 0,
            total: 1,
            eligible: true,
        }
        .insert(&mut payload)
        .unwrap();
        self.log
            .append_batch_for_task("protected", &[("delete".into(), payload)])
            .unwrap();
        fs::write(
            self.path().join("committed_seq"),
            self.log.current_seq().to_string(),
        )
        .unwrap();
    }
    fn snapshot(&self) -> HaSnapshotStage {
        let note = crate::index::ha_log::SnapshotNote {
            format: 1,
            tenant_id: "docs".into(),
            index_identity: "fixture".into(),
            cursor: Default::default(),
            floor: 0,
            snapshot_key: String::new(),
            snapshot_sha256: String::new(),
            promotion_number: 0,
            writer_id: String::new(),
        };
        crate::index::snapshot::stage_ha_commit(
            &self.index,
            &note,
            self.log.current_seq(),
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        )
        .unwrap()
    }
}
#[test]
#[serial_test::serial]
fn retry_off_expired_ownership_retires_and_never_scans_again() {
    let flag = Flag::on();
    let fixture = Fixture::new(retry::now_ms() - 1);
    flag.off();
    let mut stage = fixture.snapshot();
    stage
        .capture_retry(fixture.path(), &fixture.log, 1)
        .unwrap();
    assert!(
        !fixture.path().join(retry::FILE).exists(),
        "expired ownership survived OFF retirement"
    );
    assert!(
        !stage.path().join(retry::FILE).exists(),
        "expired retry file entered OFF snapshot"
    );
    fs::write(
        fixture.path().join("oplog/segment_0001.jsonl"),
        b"not a retry row",
    )
    .unwrap();
    let owner = retry::ProjectionOwner::acquire_blocking(fixture.path()).unwrap();
    std::thread::scope(|scope| {
        let (send, receive) = std::sync::mpsc::channel();
        let fixture = &fixture;
        scope.spawn(move || {
            send.send(HaSnapshotStage::checkpoint_retry(
                &fixture.log,
                fixture.path(),
                fixture.path(),
                1,
            ))
            .unwrap();
        });
        let result = receive.recv_timeout(std::time::Duration::from_secs(1));
        drop(owner);
        assert_eq!(
            result.unwrap().unwrap(),
            0,
            "retired OFF trim read or waited for retry history"
        );
    });
}
#[test]
#[serial_test::serial]
fn retry_off_live_unprojected_suffix_keeps_ownership() {
    let flag = Flag::on();
    let fixture = Fixture::new(retry::now_ms() - 1);
    fixture.append(702, retry::now_ms() + retry::RETENTION_MS);
    flag.off();
    let mut stage = fixture.snapshot();
    stage
        .capture_retry(fixture.path(), &fixture.log, 2)
        .unwrap();
    let ledger: retry::Ledger =
        serde_json::from_slice(&fs::read(stage.path().join(retry::FILE)).unwrap()).unwrap();
    assert_eq!(ledger.entries[&format!("{:064x}", 702)].1.number, 702);
    assert!(
        fixture.path().join(retry::FILE).exists(),
        "retirement ignored a live unprojected save"
    );
}
#[test]
#[serial_test::serial]
fn retry_off_damaged_ledger_does_not_block_snapshot_or_trim() {
    let flag = Flag::on();
    let fixture = Fixture::new(retry::now_ms() + retry::RETENTION_MS);
    fs::write(fixture.path().join(retry::FILE), b"damaged checkpoint").unwrap();
    assert!(
        HaSnapshotStage::checkpoint_retry(&fixture.log, fixture.path(), fixture.path(), 1).is_err(),
        "ON silently discarded damaged protection"
    );
    flag.off();
    let mut stage = fixture.snapshot();
    assert!(
        stage.capture_retry(fixture.path(), &fixture.log, 1).is_ok(),
        "damaged OFF ledger blocked snapshot"
    );
    assert!(!stage.path().join(retry::FILE).exists());
    assert!(!fixture.path().join(retry::FILE).exists());
    fs::write(fixture.path().join(retry::FILE), b"damaged again").unwrap();
    assert_eq!(
        HaSnapshotStage::checkpoint_retry(&fixture.log, fixture.path(), fixture.path(), 1).unwrap(),
        0
    );
    assert!(!fixture.path().join(retry::FILE).exists());
}
#[test]
#[serial_test::serial]
fn retry_off_retirement_sync_failure_never_republishes_the_ledger() {
    use crate::index::utils::{fail_next_directory_sync_for_test, DirectorySyncFaultPoint};
    let flag = Flag::on();
    let fixture = Fixture::new(retry::now_ms() - 1);
    flag.off();
    let fault = fail_next_directory_sync_for_test(fixture.path(), DirectorySyncFaultPoint::Sync);
    assert_eq!(
        HaSnapshotStage::checkpoint_retry(&fixture.log, fixture.path(), fixture.path(), 1).unwrap(),
        0,
        "OFF retry retirement error blocked ordinary maintenance"
    );
    assert!(fault.was_triggered());
    assert!(
        !fixture.path().join(retry::FILE).exists(),
        "failed retirement rewrote the old ledger"
    );
    drop(fault);
    assert_eq!(
        HaSnapshotStage::checkpoint_retry(&fixture.log, fixture.path(), fixture.path(), 1).unwrap(),
        0
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn retry_off_restart_retires_expired_protection_before_ready() {
    use crate::index::ha_log::tests::{capture_writer_fixture, Credentials};
    let _credentials = Credentials::local();
    let flag = Flag::on();
    let root = tempfile::tempdir().unwrap();
    let (_server, source, log) = capture_writer_fixture(root.path()).await;
    let context = log.index_context("docs").unwrap();
    let capture = retry::Capture::new(
        receipt(701, retry::now_ms() - 1),
        Some(context.generation()),
    )
    .unwrap();
    let document =
        crate::Document::from_json(&serde_json::json!({"objectID":"old-protected"})).unwrap();
    capture
        .run(source.add_documents_durable("docs", vec![document]))
        .await
        .unwrap();
    let oplog = source.get_existing_oplog("docs").unwrap().unwrap();
    retry::Ledger::load_owned(
        &oplog,
        &root.path().join("docs"),
        oplog.committed_seq().unwrap().unwrap(),
    )
    .unwrap();
    let config = log.config.clone();
    source.graceful_shutdown().await;
    drop(context);
    drop(log);
    drop(source);
    drop(oplog);
    flag.off();
    let next = crate::IndexManager::new(root.path());
    next.enable_ha_log(config).await.unwrap();
    let path = root.path().join("docs");
    assert!(
        !path.join(retry::FILE).exists(),
        "OFF startup kept an expired history owner"
    );
    let owner = retry::ProjectionOwner::acquire(&path).await.unwrap();
    let next_log = next.ha_log().unwrap();
    let context = next_log.index_context("docs").unwrap();
    let captured = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        next_log.capture_snapshot_context(&next, &context, &mut Default::default()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!captured.stage.path().join(retry::FILE).exists());
    drop(captured);
    drop(owner);
    next.graceful_shutdown().await;
}

fn far_future(damage: &str) {
    let flag = Flag::on();
    {
        let fixture = Fixture::new(retry::now_ms() - 1);
        let file = fixture.path().join(retry::FILE);
        let mut ledger: retry::Ledger = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        match damage {
            "receipt" => {
                let mut record = receipt(702, retry::now_ms() - 1);
                record.expires = u64::MAX;
                ledger.entries.insert(record.key.clone(), (0, record));
            }
            "progress" => {
                ledger
                    .progress
                    .insert("a".repeat(22), (u64::MAX, Default::default()));
            }
            _ => ledger.off_until = Some(u64::MAX),
        }
        fs::write(&file, serde_json::to_vec(&ledger).unwrap()).unwrap();
        flag.off();
        assert_eq!(
            HaSnapshotStage::checkpoint_retry(&fixture.log, fixture.path(), fixture.path(), 1)
                .unwrap(),
            0,
            "far-future {damage} kept OFF retry ownership"
        );
        assert!(!file.exists());
        std::env::set_var("FLAPJACK_HA_RETRY_RESULTS", "1");
    }
}
#[test]
#[serial_test::serial]
fn retry_off_far_future_protected_expiry_cannot_keep_ownership() {
    far_future("receipt");
}
#[test]
#[serial_test::serial]
fn retry_off_far_future_progress_cannot_keep_ownership() {
    far_future("progress");
}
#[test]
#[serial_test::serial]
fn retry_off_far_future_cutoff_cannot_keep_ownership() {
    far_future("off_until");
}
#[test]
#[serial_test::serial]
fn retry_off_unfinished_protected_rows_keep_their_original_expiry() {
    let flag = Flag::on();
    let fixture = Fixture::new(retry::now_ms() - 1);
    let expires = retry::now_ms() + retry::RETENTION_MS - 1_000;
    let mut record = receipt(702, expires);
    record.ids.clear();
    record.generated = Some(vec![]);
    record.set_operations(&["a".into(), "b".into()], &Default::default());
    let mut rows = ["a", "b"]
        .map(|id| {
            crate::index::oplog::OpLogOperation::local("delete", serde_json::json!({"objectID":id}))
        })
        .to_vec();
    crate::index::ha_log::task_numbers::frame_client_operations(&mut rows, 702, true).unwrap();
    retry::attach(&mut rows, &record).unwrap();
    rows.truncate(1);
    fixture
        .log
        .append_operations_for_task("protected-prefix", rows)
        .unwrap();
    fs::write(fixture.path().join("committed_seq"), b"2").unwrap();
    flag.off();
    let mut stage = fixture.snapshot();
    stage
        .capture_retry(fixture.path(), &fixture.log, 2)
        .unwrap();
    let ledger: retry::Ledger =
        serde_json::from_slice(&fs::read(stage.path().join(retry::FILE)).unwrap()).unwrap();
    assert_eq!(ledger.progress[&record.short_key()].0, expires);
    assert_eq!(ledger.off_until, Some(expires));
    assert!(fixture.path().join(retry::FILE).exists());
}
#[test]
#[serial_test::serial]
fn retry_on_clears_a_prior_off_deadline_once_before_new_admission() {
    use crate::index::utils::{fail_next_directory_sync_for_test, DirectorySyncFaultPoint};
    let _on = Flag::on();
    let fixture = Fixture::new(retry::now_ms() + retry::RETENTION_MS);
    let file = fixture.path().join(retry::FILE);
    let mut stored: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    stored["off_until"] = serde_json::json!(retry::now_ms() + retry::RETENTION_MS);
    fs::write(&file, serde_json::to_vec(&stored).unwrap()).unwrap();
    let loaded = retry::Ledger::load_owned(&fixture.log, fixture.path(), 1).unwrap();
    assert_eq!(loaded.entries[&format!("{:064x}", 701)].1.number, 701);
    let persisted: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert!(
        persisted.get("off_until").is_none(),
        "ON admission retained an old OFF epoch"
    );
    let _fault = fail_next_directory_sync_for_test(fixture.path(), DirectorySyncFaultPoint::Sync);
    assert!(
        retry::Ledger::load_owned(&fixture.log, fixture.path(), 1).is_ok(),
        "a warm owner did another fsync"
    );
}

#[test]
#[serial_test::serial]
fn retry_off_results_lookup_error_is_ignored() {
    let flag = Flag::on();
    let fixture = Fixture::new(retry::now_ms() - 1);
    let not_directory = fixture.path().join("ordinary-file");
    fs::write(&not_directory, b"kept").unwrap();
    assert!(
        HaSnapshotStage::checkpoint_retry(&fixture.log, &not_directory, fixture.path(), 1).is_err()
    );
    flag.off();
    std::env::remove_var("FLAPJACK_HA_RETRY_RESULTS");
    assert!(!HaSnapshotStage::retry_history(&not_directory).unwrap());
    assert_eq!(
        HaSnapshotStage::checkpoint_retry(&fixture.log, &not_directory, fixture.path(), 1).unwrap(),
        0
    );
    assert_eq!(fs::read(&not_directory).unwrap(), b"kept");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn retry_off_unreadable_history_never_blocks_restart_snapshot_or_trim() {
    use crate::index::ha_log::tests::{capture_writer_fixture, Credentials};
    let _credentials = Credentials::local();
    let flag = Flag::on();
    let root = tempfile::tempdir().unwrap();
    let (_server, source, log) = capture_writer_fixture(root.path()).await;
    let config = log.config.clone();
    source.graceful_shutdown().await;
    drop(log);
    drop(source);
    let path = root.path().join("docs");
    fs::create_dir(path.join(retry::FILE)).unwrap();
    fs::write(path.join(retry::FILE).join("untouched"), b"kept").unwrap();
    flag.off();
    std::env::remove_var("FLAPJACK_HA_RETRY_RESULTS");
    let next = crate::IndexManager::new(root.path());
    next.enable_ha_log(config).await.unwrap();
    assert!(next.get_document("docs", "seed").unwrap().is_some());
    let log = next.ha_log().unwrap();
    let context = log.index_context("docs").unwrap();
    let captured = log
        .capture_snapshot_context(&next, &context, &mut Default::default())
        .await
        .unwrap();
    assert!(!captured.stage.path().join(retry::FILE).exists());
    let oplog = next.get_existing_oplog("docs").unwrap().unwrap();
    assert_eq!(
        HaSnapshotStage::checkpoint_retry(
            &oplog,
            &path,
            &path,
            oplog.committed_seq().unwrap().unwrap()
        )
        .unwrap(),
        0
    );
    assert_eq!(
        fs::read(path.join(retry::FILE).join("untouched")).unwrap(),
        b"kept"
    );
    drop(captured);
    next.graceful_shutdown().await;
}
async fn replay_reserved_field(field: &str) {
    use crate::index::oplog::OpLogEntry;
    let _flag = Flag::on();
    for on in [true, false] {
        if on {
            std::env::set_var("FLAPJACK_HA_RETRY_RESULTS", "1");
        } else {
            std::env::remove_var("FLAPJACK_HA_RETRY_RESULTS");
        }
        let root = tempfile::tempdir().unwrap();
        let manager = crate::IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let mut payload =
            serde_json::json!({"objectID":"copied","body":{"objectID":"copied","count":1}});
        payload[field] = serde_json::json!({"malformed":"expired or invalid reserved metadata"});
        TaskFrame {
            number: 701,
            ordinal: 0,
            total: 1,
            eligible: true,
        }
        .insert(&mut payload)
        .unwrap();
        let row = OpLogEntry {
            seq: 1,
            timestamp_ms: retry::now_ms(),
            node_id: "canonical".into(),
            tenant_id: "docs".into(),
            op_type: "upsert".into(),
            payload,
        };
        let outcome = manager.replay_ha_entries("docs", &[row]).await;
        if on {
            assert!(outcome.is_err(), "ON accepted malformed {field}");
        } else {
            outcome.unwrap();
            assert_eq!(
                manager
                    .get_document("docs", "copied")
                    .unwrap()
                    .unwrap()
                    .to_json()["count"],
                1
            );
            let log = manager.get_existing_oplog("docs").unwrap().unwrap();
            assert_eq!(log.committed_seq().unwrap(), Some(1));
            let row = log.read_retained_row(1).unwrap().unwrap();
            assert!(row.payload.get("_r").is_none());
            assert!(row.payload.get("_flapjack_ha_retry").is_none());
            assert!(!root.path().join("docs").join(retry::FILE).exists());
        }
        manager.graceful_shutdown().await;
    }
}
#[tokio::test]
#[serial_test::serial]
async fn retry_off_replay_ignores_malformed_reserved_row_mark() {
    replay_reserved_field("_r").await;
}
#[tokio::test]
#[serial_test::serial]
async fn retry_off_replay_ignores_malformed_reserved_receipt() {
    replay_reserved_field("_flapjack_ha_retry").await;
}

#[test]
#[serial_test::serial]
fn retry_off_ordinary_frame_cannot_outlive_last_protected_entry() {
    let flag = Flag::on();
    let expires = retry::now_ms() + 5_000;
    let fixture = Fixture::new(expires);
    let mut ordinary = serde_json::json!({"objectID":"ordinary"});
    TaskFrame {
        number: 702,
        ordinal: 0,
        total: 2,
        eligible: true,
    }
    .insert(&mut ordinary)
    .unwrap();
    fixture
        .log
        .append_batch_for_task("ordinary-torn", &[("delete".into(), ordinary)])
        .unwrap();
    fs::write(fixture.path().join("committed_seq"), b"2").unwrap();
    flag.off();
    std::env::remove_var("FLAPJACK_HA_RETRY_RESULTS");
    let file = fixture.path().join(retry::FILE);
    assert!(
        retry::now_ms() < expires,
        "setup exhausted the protected lifetime"
    );
    assert!(
        HaSnapshotStage::checkpoint_retry(&fixture.log, fixture.path(), fixture.path(), 2).unwrap()
            > 0
    );
    let stored: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(
        stored["entries"][format!("{:064x}", 701)][1]["expires"],
        expires
    );
    assert!(stored["frame_prefix"]["expires"].as_u64().unwrap() > expires);
    // The first actual maintenance pass established its own OFF deadline.
    // No test writes off_until; wait only for the original protected horizon.
    std::thread::sleep(std::time::Duration::from_millis(
        expires.saturating_sub(retry::now_ms()) + 1,
    ));
    assert!(retry::now_ms() >= expires);
    assert_eq!(
        HaSnapshotStage::checkpoint_retry(&fixture.log, fixture.path(), fixture.path(), 2).unwrap(),
        0,
        "ordinary unfinished frame extended ownership past the last protected expiry"
    );
    assert!(!file.exists());
    assert!(fixture.log.read_retained_row(2).unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn retry_off_stalled_owner_cannot_refuse_snapshot() {
    use crate::index::ha_log::tests::{capture_writer_fixture, Credentials};
    let _credentials = Credentials::local();
    let flag = Flag::on();
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = capture_writer_fixture(root.path()).await;
    let path = root.path().join("docs");
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let mut ledger =
        retry::Ledger::load_owned(&oplog, &path, oplog.committed_seq().unwrap().unwrap()).unwrap();
    let record = receipt(701, retry::now_ms() + retry::RETENTION_MS);
    ledger.entries.insert(record.key.clone(), (0, record));
    std::fs::write(path.join(retry::FILE), serde_json::to_vec(&ledger).unwrap()).unwrap();
    let owner = retry::ProjectionOwner::acquire(&path).await.unwrap();
    let context = log.index_context("docs").unwrap();
    let on = log
        .capture_snapshot_context(&manager, &context, &mut Default::default())
        .await;
    assert!(
        matches!(on, Err(ref error) if error.to_string().contains("wait deadline")),
        "ON must retain the ownership wait failure"
    );
    flag.off();
    std::env::remove_var("FLAPJACK_HA_RETRY_RESULTS");
    let off = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        log.capture_snapshot_context(&manager, &context, &mut Default::default()),
    )
    .await;
    let captured = off
        .expect("OFF retried the stalled owner synchronously")
        .expect("OFF stalled retry owner refused main's snapshot");
    assert!(!captured.stage.path().join(retry::FILE).exists());
    drop(captured);
    assert!(manager.get_document("docs", "seed").unwrap().is_some());
    drop(owner);
    manager.graceful_shutdown().await;
}
