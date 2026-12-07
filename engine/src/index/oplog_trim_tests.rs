//! Completed metadata evidence must not read unrelated, concurrently trimmed history.
use super::*;
use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;

type ListedHook = Box<dyn Fn(&[fs::DirEntry])>;
thread_local! {
    static LISTED: RefCell<Option<ListedHook>> = const { RefCell::new(None) };
    static OPENED: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}
pub(super) fn after_listing(entries: &[fs::DirEntry]) {
    // Take before calling: a real trim also lists segments on this thread.
    if let Some(hook) = LISTED.with(|slot| slot.borrow_mut().take()) {
        hook(entries);
    }
}
pub(super) fn before_open(path: &Path) {
    OPENED.with(|opened| opened.borrow_mut().push(path.into()));
}

fn completed_metadata(root: &Path) -> Arc<OpLog> {
    let log = Arc::new(OpLog::open(&root.join(OPLOG_DIR), "trim-metadata", "node").unwrap());
    log.append(
        "settings",
        serde_json::json!({"old":true}),
        AppendDurability::Buffered,
    )
    .unwrap();
    write_committed_seq(root, 1).unwrap();
    log.rotate_segment_for_test().unwrap();
    assert_eq!(
        log.append(
            "settings",
            serde_json::json!({"new":true}),
            AppendDurability::Synced
        )
        .unwrap(),
        2
    );
    OPENED.with(|opened| opened.borrow_mut().clear());
    log
}

#[test]
fn metadata_commit_survives_older_segment_trim_after_listing() {
    let root = tempfile::tempdir().unwrap();
    let log = completed_metadata(root.path());
    let trim = Arc::clone(&log);
    LISTED.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |entries| {
            let old = trim.dir.join("segment_0001.jsonl");
            assert!(entries.iter().any(|entry| entry.path() == old));
            assert_eq!(trim.truncate_before(2).unwrap(), 1);
            assert!(!old.exists());
        }))
    });
    let result = write_committed_seq(root.path(), 2);
    assert!(
        result.is_ok(),
        "metadata watermark failed during old-segment trim: {result:?}"
    );
    assert_eq!(read_checked_committed_seq(root.path()).unwrap(), Some(2));
    let rows = log.read_committed_bounded(1, 1024).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].seq, 2);
    assert_eq!(rows[0].op_type, "settings");
}

#[test]
fn metadata_completion_does_not_open_unreadable_older_segment() {
    let root = tempfile::tempdir().unwrap();
    let log = completed_metadata(root.path());
    let old = log.dir.join("segment_0001.jsonl");
    fs::remove_file(&old).unwrap();
    // A directory is unreadable as JSONL even when CI runs as root.
    fs::create_dir(&old).unwrap();
    let result = write_committed_seq(root.path(), 2);
    let opened = OPENED.with(|opened| opened.borrow().clone());
    assert!(
        !opened.contains(&old),
        "unrelated old segment was opened: {opened:?}"
    );
    assert!(
        result.is_ok(),
        "older segment poisoned metadata completion: {result:?}"
    );
    assert_eq!(read_checked_committed_seq(root.path()).unwrap(), Some(2));
}

#[test]
fn metadata_completion_rejects_truly_missing_completed_row() {
    let root = tempfile::tempdir().unwrap();
    let log = completed_metadata(root.path());
    // Preserve the exact valid intent prefix (empty), remove only its appended row.
    fs::write(log.dir.join("segment_0002.jsonl"), b"").unwrap();
    let error = write_committed_seq(root.path(), 2).unwrap_err();
    assert!(
        error.to_string().contains("completed row is not retained"),
        "{error}"
    );
    assert_eq!(read_checked_committed_seq(root.path()).unwrap(), Some(1));
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TrimPoint {
    BeforePrefixOpen,
    BeforeListing,
    AfterListing,
}

type TrimCallback = Arc<dyn Fn() + Send + Sync>;
static TRIM_HOOKS: once_cell::sync::Lazy<dashmap::DashMap<PathBuf, (TrimPoint, TrimCallback)>> =
    once_cell::sync::Lazy::new(dashmap::DashMap::new);

pub(super) fn checkpoint(point: TrimPoint, dir: &Path) {
    if let Some((_, (_, callback))) =
        TRIM_HOOKS.remove_if(dir, |_, (expected, _)| *expected == point)
    {
        callback(); // Release the test-map guard before calling the real trim.
    }
}
struct TrimHook(PathBuf);
impl Drop for TrimHook {
    fn drop(&mut self) {
        TRIM_HOOKS.remove(&self.0);
    }
}

#[cfg(feature = "s3-snapshots")]
async fn stale_document_commit(point: TrimPoint) {
    use crate::index::ha_log::{
        metadata::MetadataAction,
        tests::{capture_writer_fixture, Credentials},
    };
    use crate::{Document, IndexManager};
    let _credentials = Credentials::local();
    let previous = std::env::var_os("FLAPJACK_HA_PIPELINE");
    struct PipelineEnv(Option<std::ffi::OsString>);
    impl Drop for PipelineEnv {
        fn drop(&mut self) {
            match &self.0 {
                Some(value) => std::env::set_var("FLAPJACK_HA_PIPELINE", value),
                None => std::env::remove_var("FLAPJACK_HA_PIPELINE"),
            }
        }
    }
    let _pipeline_env = PipelineEnv(previous);
    for pipeline in ["0", "1"] {
        std::env::set_var("FLAPJACK_HA_PIPELINE", pipeline);
        let root = tempfile::tempdir().unwrap();
        let (_server, manager, log) = capture_writer_fixture(root.path()).await;
        let index = manager.get_or_load("docs").unwrap();
        let settings = manager
            .admit_ha_metadata_action_wait(
                "docs",
                &index,
                MetadataAction {
                    operation: "settings".into(),
                    payload: serde_json::json!({"hitsPerPage":7}),
                    replay: None,
                    client: None,
                },
                None,
            )
            .await
            .unwrap();
        manager.wait_for_write_durable(&settings.id).await.unwrap();
        let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
        let intent_bytes = fs::read(oplog.dir.join(TASKLESS_APPEND_INTENT_FILE)).unwrap();
        let intent: TasklessAppendIntent = serde_json::from_slice(&intent_bytes).unwrap();
        let metadata_seq = oplog.current_seq();
        let old = OpLog::recovery_segment_path(&oplog.dir, &intent).unwrap();
        oplog.rotate_segment_for_test().unwrap();
        manager
            .add_documents_durable(
                "docs",
                vec![Document::from_json(
                    &serde_json::json!({"objectID":"before", "marker":"accepted"}),
                )
                .unwrap()],
            )
            .await
            .unwrap();
        assert_eq!(
            fs::read(oplog.dir.join(TASKLESS_APPEND_INTENT_FILE)).unwrap(),
            intent_bytes,
            "documents must exercise the stale metadata intent"
        );
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let trim = Arc::clone(&oplog);
        let observed = Arc::clone(&fired);
        assert!(TRIM_HOOKS
            .insert(
                oplog.dir.clone(),
                (
                    point,
                    Arc::new(move || {
                        assert!(
                            old.exists(),
                            "intent segment must exist before the racing trim"
                        );
                        assert_eq!(trim.truncate_before(metadata_seq + 1).unwrap(), 1);
                        assert!(!old.exists());
                        observed.store(true, Ordering::Release);
                    })
                )
            )
            .is_none());
        let hook = TrimHook(oplog.dir.clone());
        let result = manager
            .add_documents_durable(
                "docs",
                vec![Document::from_json(
                    &serde_json::json!({"objectID":"after", "marker":"accepted-after-trim"}),
                )
                .unwrap()],
            )
            .await;
        if result.is_ok() {
            // The stale intent races native completion, not the earlier S3 ACK.
            assert!(manager.wait_for_pending_tasks(Duration::from_secs(5)).await);
        }
        drop(hook);
        let healthy = log.index_context("docs").unwrap().pipeline_check().is_ok();
        let committed = oplog.committed_seq().unwrap().unwrap();
        let expected = if result.is_ok() {
            vec!["seed", "before", "after"]
        } else {
            vec!["seed", "before"]
        };
        // Every observed success is restored BEFORE the behavioral RED assertion.
        manager.graceful_shutdown().await;
        let fresh_root = tempfile::tempdir().unwrap();
        let fresh = IndexManager::new(fresh_root.path());
        fresh.create_tenant("docs").unwrap();
        fresh.enable_ha_log(log.config.clone()).await.unwrap();
        for id in expected {
            assert!(
                fresh.get_document("docs", id).unwrap().is_some(),
                "accepted write lost for {id}"
            );
        }
        assert_eq!(fresh.get_settings("docs").unwrap().hits_per_page, 7);
        fresh.graceful_shutdown().await;
        assert!(
            fired.load(Ordering::Acquire),
            "trim checkpoint was not reached: {point:?}"
        );
        assert!(
            result.is_ok(),
            "pipeline={pipeline}, point={point:?}: document commit failed: {result:?}"
        );
        assert!(healthy, "pipeline={pipeline}: stale trim held the index");
        assert_eq!(committed, metadata_seq + 2);
    }
}

#[cfg(feature = "s3-snapshots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn stale_intent_document_commit_survives_trim_before_prefix_open() {
    stale_document_commit(TrimPoint::BeforePrefixOpen).await;
}
#[cfg(feature = "s3-snapshots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn stale_intent_document_commit_survives_trim_after_listing() {
    stale_document_commit(TrimPoint::AfterListing).await;
}
#[cfg(feature = "s3-snapshots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn stale_intent_document_commit_survives_trim_before_listing() {
    stale_document_commit(TrimPoint::BeforeListing).await;
}
