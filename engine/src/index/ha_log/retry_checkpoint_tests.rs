use super::*;
use crate::index::oplog::{OpLog, OpLogOperation};
use serde_json::json;

fn fixture() -> (tempfile::TempDir, PathBuf, Arc<OpLog>) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("docs");
    std::fs::create_dir(&path).unwrap();
    let log = Arc::new(OpLog::open(&path.join("oplog"), "docs", "test").unwrap());
    (root, path, log)
}
async fn applied(log: &Arc<OpLog>) -> Record {
    let reply = Record {
        index: "docs".into(),
        key: "c".repeat(64),
        fingerprint: "d".repeat(64),
        expires: now_ms() + RETENTION_MS,
        number: 701,
        ids: vec!["one".into()],
        at: chrono::Utc::now().to_rfc3339(),
        ..Record::default()
    };
    let mut rows = vec![OpLogOperation::local("delete", json!({"objectID":"one"}))];
    super::frame_client_operations(&mut rows, reply.number, true).unwrap();
    attach(&mut rows, &reply).unwrap();
    let mut permit = log.acquire_finalization().await.unwrap();
    let seq = log.append_operations_for_task("ownership", rows).unwrap()[0].seq;
    permit.advance_committed_seq(seq, [seq]).unwrap();
    permit.mark_safe();
    reply
}

#[test]
fn retry_owned_bootstrap_persists_even_empty_history_only_once() {
    let (_root, path, log) = fixture();
    assert!(!path.join(FILE).exists());
    assert_eq!(Ledger::load_owned(&log, &path, 0).unwrap().through, 0);
    let original = std::fs::read(path.join(FILE)).unwrap();
    let reopened: Ledger = serde_json::from_slice(&original).unwrap();
    assert!(reopened.operation_marks && reopened.entries.is_empty());
    #[cfg(unix)]
    let identity = std::os::unix::fs::MetadataExt::ino(&path.join(FILE).metadata().unwrap());
    Ledger::load_owned(&log, &path, 0).unwrap();
    assert_eq!(std::fs::read(path.join(FILE)).unwrap(), original);
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::fs::MetadataExt::ino(&path.join(FILE).metadata().unwrap()),
        identity,
        "owned bootstrap rewrote its durable file"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn retry_owned_bootstrap_rechecks_after_wait_and_keeps_newer_projection() {
    let (_root, path, log) = fixture();
    let reply = applied(&log).await;
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = StdMutex::new(release_rx);
    BEFORE_BOOTSTRAP.insert(
        path.clone(),
        Box::new(move || {
            entered_tx.send(()).unwrap();
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }),
    );
    let raw_path = path.clone();
    let raw_log = Arc::clone(&log);
    let raw = std::thread::spawn(move || {
        checkpoint(&raw_log, &raw_path, &raw_path, 1).unwrap();
        std::fs::read(raw_path.join(FILE)).unwrap()
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let cold_path = path.clone();
    let cold_log = Arc::clone(&log);
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let cold = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        Ledger::load_owned(&cold_log, &cold_path, 0).unwrap()
    });
    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    release_tx.send(()).unwrap();
    let original = raw.join().unwrap();
    let loaded = cold.join().unwrap();
    assert_eq!(
        loaded.through, 1,
        "bootstrap used its pre-wait apply prefix"
    );
    assert_eq!(loaded.entries[&reply.key].0, 1);
    assert_eq!(std::fs::read(path.join(FILE)).unwrap(), original);
}

#[test]
fn retry_checkpoint_owner_uses_one_live_gate_per_canonical_index() {
    let (_root, path, _log) = fixture();
    let owner = checkpoint_owner(&path).unwrap();
    let alias = checkpoint_owner(&path.join(".")).unwrap();
    assert!(Arc::ptr_eq(&owner, &alias));
    assert_eq!(
        Arc::strong_count(&owner),
        2,
        "registry kept an owning reference"
    );
    let (_other_root, other_path, _other_log) = fixture();
    assert!(!Arc::ptr_eq(
        &owner,
        &checkpoint_owner(&other_path).unwrap()
    ));
}
