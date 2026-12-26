use super::*;
use crate::index::ha_log::task_numbers::retry_results::{Ledger, ProjectionOwner, FILE};
use std::sync::mpsc::{channel, Receiver, Sender};
#[derive(Clone, Copy, Eq, PartialEq, Hash)]
pub(crate) enum Point {
    NativeHold,
    BeforeExport,
    TrimAttempt,
    AfterProjection,
}
type Hook = Arc<dyn Fn() + Send + Sync>;
static HOOKS: once_cell::sync::Lazy<dashmap::DashMap<(PathBuf, Point), Hook>> =
    once_cell::sync::Lazy::new(dashmap::DashMap::new);
pub(crate) fn checkpoint(path: &Path, point: Point) {
    if let Some((_, hook)) = HOOKS.remove(&(path.to_owned(), point)) {
        hook();
    }
}
struct Pause {
    key: (PathBuf, Point),
    entered: Receiver<()>,
    release: Option<Sender<()>>,
}
impl Pause {
    fn new(path: &Path, point: Point) -> Self {
        let (send, entered) = channel();
        let (release, receive) = channel();
        let receive = std::sync::Mutex::new(receive);
        let key = (path.to_owned(), point);
        HOOKS.insert(
            key.clone(),
            Arc::new(move || {
                send.send(()).unwrap();
                receive
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }),
        );
        Self {
            key,
            entered,
            release: Some(release),
        }
    }
    fn entered(&self) {
        tokio::task::block_in_place(|| self.entered.recv_timeout(Duration::from_secs(5))).unwrap();
    }
    fn release(&mut self) {
        if let Some(send) = self.release.take() {
            let _ = send.send(());
        }
    }
}
impl Drop for Pause {
    fn drop(&mut self) {
        self.release();
        HOOKS.remove(&self.key);
    }
}
struct RetryFlag(Option<std::ffi::OsString>);
impl RetryFlag {
    fn set(on: bool) -> Self {
        let old = std::env::var_os("FLAPJACK_HA_RETRY_RESULTS");
        std::env::set_var("FLAPJACK_HA_RETRY_RESULTS", if on { "1" } else { "0" });
        Self(old)
    }
}
impl Drop for RetryFlag {
    fn drop(&mut self) {
        match self.0.take() {
            Some(old) => std::env::set_var("FLAPJACK_HA_RETRY_RESULTS", old),
            None => std::env::remove_var("FLAPJACK_HA_RETRY_RESULTS"),
        }
    }
}
fn verified(context: &HaIndexContext) {
    let position = context
        .upload
        .last_confirmed
        .lock()
        .unwrap()
        .back()
        .unwrap()
        .clone();
    *context.upload.verified_snapshot.lock().unwrap() = Some((
        "verified-fixture".into(),
        SnapshotNote {
            format: 1,
            tenant_id: "docs".into(),
            index_identity: "unique-docs".into(),
            cursor: position.cursor,
            floor: 0,
            snapshot_key: String::new(),
            snapshot_sha256: String::new(),
            promotion_number: position.leadership.promotion_number,
            writer_id: position.leadership.writer_id,
        },
    ));
}
fn trim_job(manager: &Arc<IndexManager>, log: &Arc<HaLog>) -> tokio::task::JoinHandle<Result<()>> {
    let context = log.index_context("docs").unwrap();
    let pin = context.pin(manager, log).unwrap();
    let upload = Arc::clone(&context.upload);
    let manager = Arc::clone(manager);
    tokio::spawn(
        async move { super::super::local_trim::trim(&manager, "docs", &upload, pin).await },
    )
}
fn capture_job(
    manager: &Arc<IndexManager>,
    log: &Arc<HaLog>,
) -> tokio::task::JoinHandle<Result<SnapshotCapture>> {
    let manager = Arc::clone(manager);
    let log = Arc::clone(log);
    tokio::spawn(async move {
        let context = log.index_context("docs").unwrap();
        log.capture_snapshot_context(&manager, &context, &mut SnapshotMetrics::default())
            .await
    })
}
fn exported(capture: &SnapshotCapture, through: u64) {
    let ledger: Ledger =
        serde_json::from_slice(&std::fs::read(capture.stage.path().join(FILE)).unwrap()).unwrap();
    assert_eq!(ledger.through, through, "export escaped the frozen prefix");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn retry_capture_owner_waits_before_native_hold_and_never_off_stays_free() {
    let _credentials = super::super::tests::Credentials::local();
    for (on, owned) in [(true, false), (false, true), (false, false)] {
        let _flag = RetryFlag::set(on);
        let root = tempfile::tempdir().unwrap();
        let (_server, manager, log) =
            super::super::tests::capture_writer_fixture(root.path()).await;
        let path = root.path().join("docs");
        let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
        if owned {
            // OFF keeps an unexpired reservation; a drained empty marker now retires.
            let mut ledger = Ledger::load_owned(&oplog, &path, 1).unwrap();
            let record = crate::index::ha_log::task_numbers::retry_results::Record {
                index: "docs".into(),
                key: "a".repeat(64),
                fingerprint: "b".repeat(64),
                expires: crate::index::ha_log::task_numbers::retry_results::now_ms()
                    + crate::index::ha_log::task_numbers::retry_results::RETENTION_MS,
                number: 701,
                at: chrono::Utc::now().to_rfc3339(),
                ..Default::default()
            };
            ledger.entries.insert(record.key.clone(), (0, record));
            std::fs::write(path.join(FILE), serde_json::to_vec(&ledger).unwrap()).unwrap();
        }
        let mut owner = Some(ProjectionOwner::acquire(&path).await.unwrap());
        let mut native = Pause::new(&path, Point::NativeHold);
        let context = log.index_context("docs").unwrap();
        let mut metrics = SnapshotMetrics::default();
        let mut capture = Box::pin(log.capture_snapshot_context(&manager, &context, &mut metrics));
        assert!(futures::poll!(capture.as_mut()).is_pending());
        let native_escaped = oplog.finalization_held_for_test();
        if on || owned {
            drop(owner.take());
        }
        native.release();
        let captured = tokio::time::timeout(Duration::from_secs(5), capture)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(captured.stage.path().join(FILE).exists(), on || owned);
        drop(captured);
        drop(owner);
        manager.graceful_shutdown().await;
        assert!(
            !(on || owned) || !native_escaped,
            "retry owner wait happened inside native hold"
        );
        assert!(
            !path.join(FILE).exists() || owned,
            "snapshot created a LIVE ownership file"
        );
    }
}
async fn posthold(cancel: bool) {
    let _credentials = super::super::tests::Credentials::local();
    let _flag = RetryFlag::set(true);
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::super::tests::capture_writer_fixture(root.path()).await;
    let path = root.path().join("docs");
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let through = oplog.committed_seq().unwrap().unwrap();
    oplog.rotate_segment_for_test().unwrap();
    let context = log.index_context("docs").unwrap();
    verified(&context);
    let mut export = Pause::new(&path, Point::BeforeExport);
    let capture = capture_job(&manager, &log);
    export.entered();
    assert!(
        !oplog.finalization_held_for_test(),
        "export kept native hold"
    );
    if cancel {
        capture.abort();
    }
    let mut attempt = Pause::new(&path, Point::TrimAttempt);
    attempt.release();
    let mut trimming = trim_job(&manager, &log);
    attempt.entered();
    let early = tokio::time::timeout(Duration::from_millis(250), &mut trimming)
        .await
        .ok();
    let other = tempfile::tempdir().unwrap();
    let independent = tokio::time::timeout(
        Duration::from_secs(1),
        ProjectionOwner::acquire(other.path()),
    )
    .await
    .unwrap()
    .unwrap();
    drop(independent);
    export.release();
    if cancel {
        match capture.await {
            Err(error) => assert!(error.is_cancelled()),
            Ok(_) => panic!("cancelled capture returned"),
        }
    } else {
        let captured = capture.await.unwrap().unwrap();
        exported(&captured, through);
    }
    let blocked = early.is_none();
    match early {
        Some(result) => result,
        None => trimming.await,
    }
    .unwrap()
    .unwrap();
    assert!(
        oplog.read_retained_row(1).unwrap().is_none(),
        "real trim did not retire sealed rows"
    );
    let live = Ledger::load(&oplog, &path, through).unwrap();
    assert_eq!(live.through, through);
    manager.graceful_shutdown().await;
    assert!(
        blocked,
        "physical trim overtook actual posthold retry export/cancelled owner"
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn retry_capture_posthold_export_blocks_real_trim_but_not_other_index() {
    posthold(false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn retry_capture_cancel_keeps_real_trim_behind_blocking_export() {
    posthold(true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn retry_capture_waits_through_real_trim_physical_retirement() {
    let _credentials = super::super::tests::Credentials::local();
    let _flag = RetryFlag::set(true);
    let root = tempfile::tempdir().unwrap();
    let (_server, manager, log) = super::super::tests::capture_writer_fixture(root.path()).await;
    let path = root.path().join("docs");
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    let through = oplog.committed_seq().unwrap().unwrap();
    oplog.rotate_segment_for_test().unwrap();
    let context = log.index_context("docs").unwrap();
    verified(&context);
    let mut retirement = Pause::new(&path, Point::AfterProjection);
    let trimming = trim_job(&manager, &log);
    retirement.entered();
    let mut native = Pause::new(&path, Point::NativeHold);
    let mut metrics = SnapshotMetrics::default();
    let mut capture = Box::pin(log.capture_snapshot_context(&manager, &context, &mut metrics));
    assert!(futures::poll!(capture.as_mut()).is_pending());
    let native_escaped = oplog.finalization_held_for_test();
    retirement.release();
    native.release();
    trimming.await.unwrap().unwrap();
    let captured = tokio::time::timeout(Duration::from_secs(5), capture)
        .await
        .unwrap()
        .unwrap();
    exported(&captured, through);
    drop(captured);
    assert!(oplog.read_retained_row(1).unwrap().is_none());
    manager.graceful_shutdown().await;
    assert!(
        !native_escaped,
        "capture froze while actual trim still owned physical retirement"
    );
}
