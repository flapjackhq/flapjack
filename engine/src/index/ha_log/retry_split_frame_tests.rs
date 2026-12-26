//! A checkpoint may split an uploaded client frame, not its retry guarantee.
use super::*;
use crate::index::ha_log::{tests as ha_tests, SnapshotMetrics};
use crate::index::partial_update::{PartialPatch, RecordPatches};
use crate::index::write_queue::WriteAction;
use serde_json::json;

struct RetryOn(Option<std::ffi::OsString>);
impl RetryOn {
    fn new() -> Self {
        let old = std::env::var_os("FLAPJACK_HA_RETRY_RESULTS");
        std::env::set_var("FLAPJACK_HA_RETRY_RESULTS", "1");
        Self(old)
    }
}
impl Drop for RetryOn {
    fn drop(&mut self) {
        match self.0.take() {
            Some(old) => std::env::set_var("FLAPJACK_HA_RETRY_RESULTS", old),
            None => std::env::remove_var("FLAPJACK_HA_RETRY_RESULTS"),
        }
    }
}
async fn push_object(config: &HaLogConfig, cursor: &mut Cursor, entries: Vec<OpLogEntry>) {
    let mut object =
        LogObject::new("docs", "unique-docs", cursor, entries, "split-writer", 1).unwrap();
    if cursor.slot == 0 {
        object.record_type = "takeover".into();
    }
    let bytes = serde_json::to_vec(&object).unwrap();
    config
        .create(&log_key("unique-docs", object.slot), &bytes)
        .await
        .unwrap();
    *cursor = LogObject::decode_stored_after(&bytes, "docs", "unique-docs", cursor)
        .unwrap()
        .1;
}
struct SavedCounter {
    _root: tempfile::TempDir,
    _store: wiremock::MockServer,
    manager: Arc<IndexManager>,
    rows: Vec<OpLogEntry>,
    first: usize,
    reply: Record,
}
async fn saved_counter() -> SavedCounter {
    let root = tempfile::tempdir().unwrap();
    let (store, source, source_log) = ha_tests::capture_writer_fixture(root.path()).await;
    let request = Record {
        index: "docs".into(),
        key: "a".repeat(64),
        fingerprint: "b".repeat(64),
        expires: now_ms() + RETENTION_MS,
        ids: vec!["a".into(), "b".into()],
        at: chrono::Utc::now().to_rfc3339(),
        ..Record::default()
    };
    let capture = Capture::new(
        request,
        Some(source_log.index_context("docs").unwrap().generation()),
    )
    .unwrap();
    let actions = ["a", "b"]
        .into_iter()
        .map(|id| {
            WriteAction::PartialUpdate(RecordPatches::new(
                id,
                vec![PartialPatch {
                    body: json!({"count":{"_operation":"Increment","value":1}})
                        .as_object()
                        .unwrap()
                        .clone(),
                    create_if_not_exists: true,
                    position: None,
                }],
            ))
        })
        .collect();
    let task = capture
        .run(source.admit_ha_document_actions("docs", actions))
        .await
        .unwrap();
    source.wait_for_write_durable(&task.id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !source_log
            .task_published(&source.get_task(&task.id).unwrap())
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let rows = source
        .get_existing_oplog("docs")
        .unwrap()
        .unwrap()
        .read_since(0)
        .unwrap();
    let first = rows
        .iter()
        .position(|row| {
            super::TaskFrame::read(&row.payload)
                .unwrap()
                .is_some_and(|frame| frame.number == task.numeric_id)
        })
        .unwrap();
    assert_eq!(
        rows.len() - first,
        2,
        "two counter effects in one client task"
    );
    assert_eq!(rows[first].seq + 1, rows[first + 1].seq);
    SavedCounter {
        _root: root,
        _store: store,
        manager: source,
        rows,
        first,
        reply: capture.reply(),
    }
}
struct PrefixReplica {
    root: tempfile::TempDir,
    _store: wiremock::MockServer,
    config: HaLogConfig,
    cursor: Cursor,
    manager: Arc<IndexManager>,
    log: Arc<HaLog>,
}
async fn prefix_replica(save: &SavedCounter) -> PrefixReplica {
    // These real upload objects partition the canonical save inside its frame.
    let store = wiremock::MockServer::start().await;
    ha_tests::mock_persistent_log(&store).await;
    let mut config = ha_tests::config(&store.uri());
    config.io_timeout = Duration::from_secs(2);
    config.ack_timeout = Duration::from_secs(5);
    config.poll_interval = Duration::from_secs(3600);
    let mut cursor = Cursor::default();
    push_object(&config, &mut cursor, vec![]).await;
    push_object(&config, &mut cursor, save.rows[..save.first].to_vec()).await;
    push_object(&config, &mut cursor, vec![save.rows[save.first].clone()]).await;
    let root = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    manager.enable_ha_log(config.clone()).await.unwrap();
    let log = Arc::clone(manager.ha_log().unwrap());
    let context = log.index_context("docs").unwrap();
    crate::index::ha_log::pipeline_tests::stop_remote_workers(&context).await;
    assert_eq!(
        context.upload.applied.load(Ordering::Acquire),
        save.rows[save.first].seq
    );
    assert_eq!(
        manager
            .get_document("docs", "a")
            .unwrap()
            .unwrap()
            .to_json()["count"],
        1
    );
    assert!(manager.get_document("docs", "b").unwrap().is_none());
    PrefixReplica {
        root,
        _store: store,
        config,
        cursor,
        manager,
        log,
    }
}
async fn retire_prefix(replica: &PrefixReplica, snapshot: bool) -> Option<tempfile::TempDir> {
    let context = replica.log.index_context("docs").unwrap();
    let oplog = replica.manager.get_existing_oplog("docs").unwrap().unwrap();
    let prefix = context.upload.applied.load(Ordering::Acquire);
    let mut metrics = SnapshotMetrics::default();
    let checkpoint = replica
        .log
        .capture_snapshot_context(&replica.manager, &context, &mut metrics)
        .await
        .unwrap();
    assert_eq!(checkpoint.contents_seq, prefix);
    let mut note = checkpoint.note;
    let archive = checkpoint.stage.archive().unwrap();
    drop(checkpoint.guard);
    if snapshot {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("docs");
        crate::index::snapshot::import_ha_from_file(archive.path(), &target).unwrap();
        assert!(
            crate::index::oplog::OpLog::open(&target.join("oplog"), "docs", "check")
                .unwrap()
                .read_retained_row(prefix)
                .unwrap()
                .is_none(),
            "snapshot must really omit the task's first row"
        );
        Some(root)
    } else {
        let bytes = std::fs::read(archive.path()).unwrap();
        note.snapshot_key = format!(
            "snapshots/unique-docs/{:020}-split.tar.gz",
            note.cursor.slot
        );
        note.snapshot_sha256 = sha256(&bytes);
        replica
            .config
            .create(&note.snapshot_key, &bytes)
            .await
            .unwrap();
        oplog.rotate_segment_for_test().unwrap();
        // Exercise the production trim owner, not a manual checkpoint call.
        replica
            .log
            .snapshot_published(&replica.manager, note)
            .await
            .unwrap();
        assert!(oplog.read_retained_row(prefix).unwrap().is_none());
        None
    }
}
struct RecoveredCounter {
    sequence: u64,
    reply: Record,
    published: Result<()>,
    counts: [serde_json::Value; 2],
}
async fn recover_counter(
    path: &Path,
    config: HaLogConfig,
    save: &SavedCounter,
) -> RecoveredCounter {
    let restored = IndexManager::new(path);
    restored.enable_ha_log(config).await.unwrap();
    let promoted = Arc::clone(restored.ha_log().unwrap());
    assert!(promoted.promote(&restored, "docs", 2).await.unwrap());
    let oplog = restored.get_existing_oplog("docs").unwrap().unwrap();
    let final_seq = save.rows[save.first + 1].seq;
    let ledger = Ledger::load(&oplog, &path.join("docs"), final_seq).unwrap();
    let (sequence, answer) = ledger.entries.get(&save.reply.key).unwrap();
    let published = wait_published(
        &promoted,
        &promoted.index_context("docs").unwrap(),
        *sequence,
        tokio::time::Instant::now() + Duration::from_secs(1),
    )
    .await;
    // Re-reading/replaying the already applied suffix must not increment again.
    restored
        .replay_ha_entries("docs", &save.rows[save.first + 1..])
        .await
        .unwrap();
    let counts = ["a", "b"].map(|id| {
        restored
            .get_document("docs", id)
            .unwrap()
            .unwrap()
            .to_json()["count"]
            .clone()
    });
    let result = RecoveredCounter {
        sequence: *sequence,
        reply: answer.clone(),
        published,
        counts,
    };
    restored.graceful_shutdown().await;
    result
}
async fn split_counter_checkpoint(snapshot: bool, discard_proof: bool) {
    let _credentials = ha_tests::Credentials::local();
    let _retry = RetryOn::new();
    let _pipeline = crate::index::ha_log::pipeline_tests::PipelineOn::set(false);
    let save = saved_counter().await;
    let replica = prefix_replica(&save).await;
    let checkpoint = retire_prefix(&replica, snapshot).await;
    let PrefixReplica {
        root,
        _store,
        config,
        mut cursor,
        manager,
        log,
    } = replica;
    manager.graceful_shutdown().await;
    drop(log);
    drop(manager);
    let active = checkpoint.as_ref().map_or(root.path(), |r| r.path());
    if discard_proof {
        std::fs::remove_file(active.join("docs").join(FILE)).unwrap();
    }
    push_object(
        &config,
        &mut cursor,
        vec![save.rows[save.first + 1].clone()],
    )
    .await;
    let recovered = recover_counter(active, config, &save).await;
    save.manager.graceful_shutdown().await;
    assert_eq!(
        recovered.counts,
        [json!(1), json!(1)],
        "counter applied more than once"
    );
    assert_eq!(
        (
            recovered.reply.number,
            recovered.reply.ids,
            recovered.reply.at
        ),
        (save.reply.number, save.reply.ids, save.reply.at)
    );
    if discard_proof {
        assert_eq!(
            recovered.sequence, 0,
            "missing prefix manufactured a certificate"
        );
        assert!(recovered.published.is_err());
    } else {
        assert_eq!(
            recovered.sequence,
            save.rows[save.first + 1].seq,
            "split save lost its acknowledged retry certificate"
        );
        assert!(
            recovered.published.is_ok(),
            "recovered save still answers timeout: {:?}",
            recovered.published
        );
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn retry_split_frame_snapshot_restores_the_saved_counter_reply() {
    split_counter_checkpoint(true, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn retry_split_frame_physical_trim_restores_the_saved_counter_reply() {
    split_counter_checkpoint(false, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn retry_split_frame_missing_prefix_never_manufactures_a_reply() {
    split_counter_checkpoint(true, true).await;
}
#[test]
#[serial_test::serial]
fn retry_split_frame_checkpoint_io_does_not_lock_another_index() {
    let one = tempfile::tempdir().unwrap();
    let two = tempfile::tempdir().unwrap();
    let open = |root: &Path| {
        let path = root.join("docs");
        std::fs::create_dir(&path).unwrap();
        let log = crate::index::oplog::OpLog::open(&path.join("oplog"), "docs", "test").unwrap();
        (path, log)
    };
    let (first_path, first_log) = open(one.path());
    let (second_path, second_log) = open(two.path());
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = StdMutex::new(release_rx);
    BEFORE_BOOTSTRAP.insert(
        first_path.clone(),
        Box::new(move || {
            entered_tx.send(()).unwrap();
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }),
    );
    let blocked = std::thread::spawn(move || {
        checkpoint(&first_log, &first_path, &first_path, 0).unwrap();
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let independent = std::thread::spawn(move || {
        let result = checkpoint(&second_log, &second_path, &second_path, 0);
        done_tx.send(result).unwrap();
    });
    let second_finished = done_rx.recv_timeout(Duration::from_secs(2));
    release_tx.send(()).unwrap();
    blocked.join().unwrap();
    independent.join().unwrap();
    assert!(
        matches!(second_finished, Ok(Ok(_))),
        "another index waited for unrelated checkpoint IO"
    );
}
