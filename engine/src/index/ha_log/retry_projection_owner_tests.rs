use super::frame_projection_tests::{finish, prefix};
use super::*;

#[tokio::test]
#[serial_test::serial]
async fn retry_projection_capture_keeps_trim_behind_posthold_export() {
    let (_root, path, log) = prefix().await;
    let frozen = std::fs::read(path.join(FILE)).unwrap();
    let capture = ProjectionOwner::acquire(&path).await.unwrap();
    finish(&log).await;
    let later = ProjectionOwner::acquire(&path);
    tokio::pin!(later);
    assert!(
        futures::poll!(later.as_mut()).is_pending(),
        "LIVE checkpoint passed frozen owner"
    );

    let other = tempfile::tempdir().unwrap();
    let other_path = other.path().join("docs");
    std::fs::create_dir(&other_path).unwrap();
    let other_log =
        crate::index::oplog::OpLog::open(&other_path.join("oplog"), "docs", "other").unwrap();
    Ledger::load_owned(&other_log, &other_path, 0).unwrap();
    assert!(
        other_path.join(FILE).exists(),
        "another index waited for capture"
    );

    let stage = tempfile::tempdir().unwrap();
    let staged = stage.path().join("docs");
    std::fs::create_dir(&staged).unwrap();
    let export = staged.clone();
    let oplog = Arc::clone(&log);
    // The permit really crosses into blocking IO; dropping its async caller
    // cannot free the gate before that owner has completed projection.
    tokio::task::spawn_blocking(move || capture.checkpoint(&oplog, &export, 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read(staged.join(FILE)).unwrap(), frozen);
    let trimming = later.await.unwrap();
    trimming.checkpoint(&log, &path, 2).unwrap();
    log.rotate_segment_for_test().unwrap();
    log.truncate_before(3).unwrap();
    assert!(log.read_retained_row(1).unwrap().is_none());
    let live: Ledger = serde_json::from_slice(&std::fs::read(path.join(FILE)).unwrap()).unwrap();
    assert_eq!(live.through, 2);
    assert_eq!(live.entries[&"a".repeat(64)].0, 2);
    assert_eq!(std::fs::read(staged.join(FILE)).unwrap(), frozen);
}

#[tokio::test]
#[serial_test::serial]
async fn retry_projection_capture_waits_for_inflight_physical_trim() {
    let (_root, path, log) = prefix().await;
    finish(&log).await;
    let trimming = ProjectionOwner::acquire(&path).await.unwrap();
    trimming.checkpoint(&log, &path, 2).unwrap();
    let capture = ProjectionOwner::acquire(&path);
    tokio::pin!(capture);
    assert!(
        futures::poll!(capture.as_mut()).is_pending(),
        "capture froze before physical trim ended"
    );
    log.rotate_segment_for_test().unwrap();
    log.truncate_before(3).unwrap();
    assert!(futures::poll!(capture.as_mut()).is_pending());
    drop(trimming);
    let capture = capture.await.unwrap();
    let stage = tempfile::tempdir().unwrap();
    capture.checkpoint(&log, stage.path(), 2).unwrap();
    let exported: Ledger =
        serde_json::from_slice(&std::fs::read(stage.path().join(FILE)).unwrap()).unwrap();
    assert_eq!(exported.through, 2);
    assert_eq!(exported.entries[&"a".repeat(64)].0, 2);
}

#[tokio::test]
#[serial_test::serial]
async fn retry_projection_cancelled_waiter_does_not_release_running_io_owner() {
    let (_root, path, log) = prefix().await;
    let owner = ProjectionOwner::acquire(&path).await.unwrap();
    let stage = tempfile::tempdir().unwrap();
    let staged = stage.path().to_owned();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let running = tokio::task::spawn_blocking(move || {
        entered_tx.send(()).unwrap();
        release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let result = owner.checkpoint(&log, &staged, 1);
        drop(owner);
        done_tx.send(result).unwrap();
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    running.abort();
    drop(running);
    let next = ProjectionOwner::acquire(&path);
    tokio::pin!(next);
    assert!(
        futures::poll!(next.as_mut()).is_pending(),
        "cancel released live checkpoint IO"
    );
    release_tx.send(()).unwrap();
    assert!(done_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .is_ok());
    let _next = next.await.unwrap();
    assert!(stage.path().join(FILE).exists());
}
