//! HA's durable row order, rather than the ordinary LWW clock, owns recovery.
use super::*;
use crate::index::ha_log::tests::Credentials;
use crate::index::oplog::{OpLogOperation, OpLogOrigin};
use crate::types::{Document, FieldValue};
use serde_json::json;

async fn crash_image(ha: bool) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    manager
        .add_documents_durable(
            "docs",
            ["a", "b"]
                .into_iter()
                .map(|id| Document::from_json(&json!({"objectID":id,"title":"baseline"})).unwrap())
                .collect(),
        )
        .await
        .unwrap();
    let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
    assert_eq!(oplog.committed_seq().unwrap(), Some(2));
    manager.graceful_shutdown().await;
    // These are synthetic unacknowledged rows. Their clock goes backwards,
    // as it may between appenders; the canonical row sequence still increases.
    let operations = [
        (
            "upsert",
            json!({"objectID":"a","body":{"objectID":"a","title":"first tail"}}),
            300,
        ),
        ("delete", json!({"objectID":"b"}), 200),
        (
            "upsert",
            json!({"objectID":"a","body":{"objectID":"a","title":"last tail"}}),
            100,
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(ordinal, (op, payload, timestamp))| {
        OpLogOperation::replicated(
            op,
            payload,
            OpLogOrigin::new(timestamp, "local-row").with_origin_seq(ordinal as u64 + 3),
        )
    })
    .collect();
    oplog
        .append_operations_for_task("unacknowledged-tail", operations)
        .unwrap();
    assert_eq!(oplog.current_seq(), 5);
    assert_eq!(oplog.committed_seq().unwrap(), Some(2));
    if ha {
        // Recovery can run before the HA owner is installed at startup. The
        // flag and durable journal presence select the same production path.
        std::fs::write(
            root.path()
                .join("docs")
                .join(crate::index::ha_log::STATE_FILE),
            b"{}",
        )
        .unwrap();
    }
    drop(oplog);
    drop(manager);
    root
}

#[tokio::test]
#[serial_test::serial]
async fn pipeline6_ha_recovery_applies_every_row_despite_an_older_clock() {
    let _credentials = Credentials::local();
    let root = crash_image(true).await;
    let manager = IndexManager::new(root.path());
    let recovered = manager.get_document("docs", "a").unwrap().unwrap();
    let deleted = manager.get_document("docs", "b").unwrap();
    let committed = manager
        .get_existing_oplog("docs")
        .unwrap()
        .unwrap()
        .committed_seq()
        .unwrap();
    manager.graceful_shutdown().await;
    assert_eq!(
        recovered.fields.get("title"),
        Some(&FieldValue::Text("last tail".into()))
    );
    assert!(
        deleted.is_none(),
        "the ordered delete was skipped by a version comparison"
    );
    assert_eq!(committed, Some(5));
}

#[tokio::test]
#[serial_test::serial]
async fn pipeline6_ordinary_recovery_keeps_its_version_comparison() {
    let _credentials = Credentials::local();
    let root = crash_image(false).await;
    let manager = IndexManager::new(root.path());
    let recovered = manager.get_document("docs", "a").unwrap().unwrap();
    let retained = manager.get_document("docs", "b").unwrap();
    manager.graceful_shutdown().await;
    assert_eq!(
        recovered.fields.get("title"),
        Some(&FieldValue::Text("baseline".into()))
    );
    assert!(
        retained.is_some(),
        "ordinary LWW recovery applied an older delete"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn pipeline6_ha_recovery_needs_no_ordinary_version_database() {
    let _credentials = Credentials::local();
    let root = crash_image(true).await;
    let path = root.path().join("docs");
    let database = path
        .join(crate::index::version_store::VERSION_STORE_DIR)
        .join("versions.sqlite3");
    std::fs::write(&database, b"not an ordinary version database").unwrap();
    let manager = IndexManager::new(root.path());
    let index = Arc::new(Index::open(&path).unwrap());
    let recovered = manager.recover_from_oplog("docs", &index, &path);
    let committed = read_checked_committed_seq(&path).unwrap();
    manager.graceful_shutdown().await;
    assert!(
        recovered.is_ok(),
        "HA consulted ordinary version proof: {recovered:?}"
    );
    assert_eq!(committed, Some(5));
    assert_eq!(
        std::fs::read(&database).unwrap(),
        b"not an ordinary version database"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn pipeline6_ha_startup_rejects_a_gap_before_a_config_only_tail() {
    let _credentials = Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("docs");
    let manager = IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    let settings = IndexSettings::default();
    settings.save(path.join("settings.json")).unwrap();
    manager
        .get_or_create_oplog_result("docs")
        .unwrap()
        .append_operations_for_task(
            "unacknowledged-settings",
            vec![OpLogOperation::local(
                "settings",
                serde_json::to_value(settings).unwrap(),
            )],
        )
        .unwrap();
    manager.graceful_shutdown().await;
    drop(manager);
    let segment = std::fs::read_dir(path.join("oplog"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|file| {
            file.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .unwrap();
    let mut row: serde_json::Value =
        serde_json::from_str(std::fs::read_to_string(&segment).unwrap().trim()).unwrap();
    // A damaged synthetic unacknowledged tail, not a lost accepted write.
    row["seq"] = json!(2);
    std::fs::write(
        &segment,
        format!("{}\n", serde_json::to_string(&row).unwrap()),
    )
    .unwrap();
    std::fs::write(path.join(crate::index::ha_log::STATE_FILE), b"{}").unwrap();
    let manager = IndexManager::new(root.path());
    let index = Arc::new(Index::open(&path).unwrap());
    let recovered = manager.recover_from_oplog("docs", &index, &path);
    let committed = read_checked_committed_seq(&path).unwrap().unwrap_or(0);
    manager.graceful_shutdown().await;
    assert!(
        recovered.is_err(),
        "HA startup certified a missing sequence: {recovered:?}"
    );
    assert_eq!(committed, 0, "a gap advanced the HA committed certificate");
}
