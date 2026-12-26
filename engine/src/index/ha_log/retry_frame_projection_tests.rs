use super::*;
use crate::index::oplog::{OpLog, OpLogOperation};
use serde_json::json;

pub(super) async fn prefix() -> (tempfile::TempDir, PathBuf, Arc<OpLog>) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("docs");
    std::fs::create_dir(&path).unwrap();
    let log = Arc::new(OpLog::open(&path.join("oplog"), "docs", "frame").unwrap());
    let reply = Record {
        index: "docs".into(),
        key: "a".repeat(64),
        fingerprint: "b".repeat(64),
        expires: now_ms() + RETENTION_MS,
        number: 701,
        ids: vec!["a".into(), "b".into()],
        at: chrono::Utc::now().to_rfc3339(),
        ..Record::default()
    };
    let mut rows = ["a", "b"]
        .map(|id| OpLogOperation::local("delete", json!({"objectID":id})))
        .to_vec();
    super::frame_client_operations(&mut rows, reply.number, true).unwrap();
    attach(&mut rows, &reply).unwrap();
    let mut permit = log.acquire_finalization().await.unwrap();
    let suffix = rows.split_off(1);
    log.append_operations_for_task("split", rows).unwrap();
    // A real segment boundary lets trim retire only the unfinished prefix.
    log.rotate_segment_for_test().unwrap();
    log.append_operations_for_task("split", suffix).unwrap();
    permit.advance_committed_seq(1, [1]).unwrap();
    permit.mark_safe();
    drop(permit);
    checkpoint(&log, &path, &path, 1).unwrap();
    (root, path, log)
}
pub(super) async fn finish(log: &Arc<OpLog>) {
    let mut permit = log.acquire_finalization().await.unwrap();
    permit.advance_committed_seq(2, [2]).unwrap();
    permit.mark_safe();
}

#[tokio::test]
#[serial_test::serial]
async fn retry_frame_newer_live_checkpoint_cannot_rewrite_the_frozen_prefix() {
    let (_root, path, log) = prefix().await;
    let frozen = std::fs::read(path.join(FILE)).unwrap();
    let frame: Ledger = serde_json::from_slice(&frozen).unwrap();
    assert_eq!(frame.through, 1);
    assert!(frame.frame_prefix.as_ref().unwrap().valid_at(&path, 1));
    finish(&log).await;
    checkpoint(&log, &path, &path, 2).unwrap();
    let live = std::fs::read(path.join(FILE)).unwrap();
    let snapshot = tempfile::tempdir().unwrap();
    let staged = snapshot.path().join("docs");
    std::fs::create_dir(&staged).unwrap();
    checkpoint(&log, &path, &staged, 1).unwrap();
    assert_eq!(std::fs::read(staged.join(FILE)).unwrap(), frozen);
    assert_eq!(std::fs::read(path.join(FILE)).unwrap(), live);
    checkpoint(&log, &path, &path, 1).unwrap();
    assert_eq!(
        std::fs::read(path.join(FILE)).unwrap(),
        live,
        "LIVE frontier rewound"
    );
    log.rotate_segment_for_test().unwrap();
    log.truncate_before(2).unwrap();
    assert!(log.read_retained_row(1).unwrap().is_none());
    let recovered = Ledger::load(&log, &staged, 2).unwrap();
    assert_eq!(recovered.entries[&"a".repeat(64)].0, 2);
    assert!(recovered.frame_prefix.is_none());
    assert!(
        checkpoint(&log, &path, &staged, 1).is_err(),
        "retired prefix was invented"
    );
    assert_eq!(std::fs::read(path.join(FILE)).unwrap(), live);
}

#[tokio::test]
#[serial_test::serial]
async fn retry_frame_checkpoint_rejects_foreign_invalid_and_expired_prefixes() {
    let (_root, path, log) = prefix().await;
    let original: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path.join(FILE)).unwrap()).unwrap();
    finish(&log).await;
    for (field, bad) in [
        ("number", json!(0)),
        ("eligible", json!(false)),
        ("seen", json!(0)),
        ("seen", json!(2)),
        ("total", json!(0)),
        ("sequence", json!(2)),
    ] {
        let mut altered = original.clone();
        altered["frame_prefix"]["frame"][field] = bad;
        std::fs::write(path.join(FILE), serde_json::to_vec(&altered).unwrap()).unwrap();
        assert!(
            Ledger::load(&log, &path, 2).is_err(),
            "accepted bad frame {field}"
        );
    }
    for (field, bad) in [
        ("index", json!("foreign")),
        ("expires", json!(0)),
        ("expires", json!(now_ms() + RETENTION_MS * 2)),
    ] {
        let mut altered = original.clone();
        altered["frame_prefix"][field] = bad;
        std::fs::write(path.join(FILE), serde_json::to_vec(&altered).unwrap()).unwrap();
        assert!(
            Ledger::load(&log, &path, 2).is_err(),
            "accepted bad prefix {field}"
        );
    }
    let mut expired = original;
    let expiry = now_ms() - 1;
    expired["frame_prefix"]["started"] = json!(expiry - RETENTION_MS);
    expired["frame_prefix"]["expires"] = json!(expiry);
    std::fs::write(path.join(FILE), serde_json::to_vec(&expired).unwrap()).unwrap();
    log.rotate_segment_for_test().unwrap();
    log.truncate_before(2).unwrap();
    let loaded = Ledger::load(&log, &path, 2).unwrap();
    assert_eq!(
        loaded.entries[&"a".repeat(64)].0,
        0,
        "expired proof certified a save"
    );
    assert!(loaded.frame_prefix.is_none());
}
