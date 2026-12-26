//! Maintenance must preserve main's never-enabled disk and hold behavior.
use super::*;
use crate::index::ha_log::{task_numbers::retry_results, SnapshotNote};
use crate::index::oplog::OpLog;
use std::fs;

struct RetryOff(Option<std::ffi::OsString>);
impl RetryOff {
    fn set() -> Self {
        let old = std::env::var_os("FLAPJACK_HA_RETRY_RESULTS");
        std::env::set_var("FLAPJACK_HA_RETRY_RESULTS", "0");
        Self(old)
    }
}
impl Drop for RetryOff {
    fn drop(&mut self) {
        match &self.0 {
            Some(value) => std::env::set_var("FLAPJACK_HA_RETRY_RESULTS", value),
            None => std::env::remove_var("FLAPJACK_HA_RETRY_RESULTS"),
        }
    }
}
fn files(root: &Path) -> BTreeSet<PathBuf> {
    fn collect(root: &Path, at: &Path, result: &mut BTreeSet<PathBuf>) {
        for entry in fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect(root, &path, result);
            } else {
                result.insert(path.strip_prefix(root).unwrap().to_owned());
            }
        }
    }
    let mut result = BTreeSet::new();
    collect(root, root, &mut result);
    result
}
fn note() -> SnapshotNote {
    SnapshotNote {
        format: 1,
        tenant_id: "docs".into(),
        index_identity: "fixture".into(),
        cursor: Default::default(),
        floor: 0,
        snapshot_key: String::new(),
        snapshot_sha256: String::new(),
        promotion_number: 0,
        writer_id: String::new(),
    }
}
fn capture(index: &crate::index::Index) -> HaSnapshotStage {
    stage_ha_commit(
        index,
        &note(),
        0,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    )
    .unwrap()
}

#[test]
#[serial_test::serial]
fn retry_off_snapshot_keeps_exact_pre_feature_file_inventory() {
    let _off = RetryOff::set();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("docs");
    let index = crate::index::Index::create_in_dir(&path).unwrap();
    let oplog = OpLog::open(&path.join("oplog"), "docs", "fixture").unwrap();
    fs::write(path.join("committed_seq"), b"0").unwrap();
    fs::write(path.join("settings.json"), b"retained settings").unwrap();
    let mut stage = capture(&index);
    // This is the runtime's actual post-hold projection call, with no history.
    stage.capture_retry(&path, &oplog, 0).unwrap();
    let expected = BTreeSet::from_iter(
        [
            ".managed.json",
            ".tantivy-meta.lock",
            "committed_seq",
            "ha-snapshot.json",
            "meta.json",
            "oplog/.retention_floor.json",
            "settings.json",
        ]
        .map(PathBuf::from),
    );
    assert_eq!(
        files(stage.path()),
        expected,
        "OFF snapshot changed main's files"
    );
    assert_eq!(fs::read(stage.path().join("committed_seq")).unwrap(), b"0");
    assert_eq!(
        fs::read(stage.path().join("settings.json")).unwrap(),
        b"retained settings"
    );
}

#[test]
#[serial_test::serial]
fn retry_off_trim_checkpoint_adds_no_file_or_bytes() {
    let _off = RetryOff::set();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("docs");
    fs::create_dir(&path).unwrap();
    let oplog = OpLog::open(&path.join("oplog"), "docs", "fixture").unwrap();
    let receipts = oplog
        .append_batch_for_task(
            "ordinary",
            &[(
                "upsert".into(),
                serde_json::json!({"objectID":"one","body":{"count":1}}),
            )],
        )
        .unwrap();
    let through = receipts.last().unwrap().seq;
    fs::write(path.join("committed_seq"), through.to_string()).unwrap();
    let before = files(&path);
    let written = HaSnapshotStage::checkpoint_retry(&oplog, &path, &path, through).unwrap();
    assert_eq!(written, 0, "never-enabled trim must not export retry state");
    assert_eq!(
        files(&path),
        before,
        "OFF trim changed the live file inventory"
    );
}

#[test]
#[serial_test::serial]
fn retry_ledger_never_enters_guarded_snapshot_copy() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("docs");
    let index = crate::index::Index::create_in_dir(&path).unwrap();
    fs::write(path.join("committed_seq"), b"0").unwrap();
    fs::write(path.join("settings.json"), b"ordinary mutable file").unwrap();
    // A retained ledger exists after ON -> OFF too. It is regenerated later,
    // never copied while the production writer/apply hold is still owned.
    fs::write(path.join(retry_results::FILE), vec![b'x'; 16 * 1024]).unwrap();
    let stage = capture(&index);
    assert!(
        !stage.path().join(retry_results::FILE).exists(),
        "guarded staging copied the retry ledger before post-hold capture"
    );
    assert_eq!(
        fs::read(stage.path().join("settings.json")).unwrap(),
        b"ordinary mutable file"
    );
}

#[test]
#[serial_test::serial]
fn retry_off_keeps_established_history_until_explicit_drain() {
    let _off = RetryOff::set();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("docs");
    let index = crate::index::Index::create_in_dir(&path).unwrap();
    let oplog = OpLog::open(&path.join("oplog"), "docs", "fixture").unwrap();
    fs::write(path.join("committed_seq"), b"0").unwrap();
    // An unexpired retained receipt survives OFF until its original horizon.
    let record = retry_results::Record {
        index: "docs".into(),
        key: "a".repeat(64),
        fingerprint: "b".repeat(64),
        expires: retry_results::now_ms() + retry_results::RETENTION_MS,
        number: 701,
        at: chrono::Utc::now().to_rfc3339(),
        ..Default::default()
    };
    let mut ledger = retry_results::Ledger::default();
    ledger.entries.insert(record.key.clone(), (0, record));
    let bytes = serde_json::to_vec(&ledger).unwrap();
    fs::write(path.join(retry_results::FILE), bytes).unwrap();
    let mut stage = capture(&index);
    stage.capture_retry(&path, &oplog, 0).unwrap();
    assert!(stage.path().join(retry_results::FILE).is_file());
    let bytes = fs::read(stage.path().join(retry_results::FILE)).unwrap();
    let restored: retry_results::Ledger = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(restored.through, 0);
    assert!(path.join(retry_results::FILE).is_file());
}

#[test]
#[serial_test::serial]
fn retry_off_existing_corrupt_history_stays_an_error() {
    let _off = RetryOff::set();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("docs");
    let index = crate::index::Index::create_in_dir(&path).unwrap();
    let oplog = OpLog::open(&path.join("oplog"), "docs", "fixture").unwrap();
    fs::write(path.join("committed_seq"), b"0").unwrap();
    fs::write(path.join(retry_results::FILE), b"corrupt owned history").unwrap();
    let mut stage = capture(&index);
    // Historical root name retained: damage remains invalid, but R17:51
    // requires OFF maintenance to retire it and use the ordinary path.
    assert!(retry_results::Ledger::load(&oplog, &path, 0).is_err());
    stage.capture_retry(&path, &oplog, 0).unwrap();
    assert!(!path.join(retry_results::FILE).exists());
    assert!(!stage.path().join(retry_results::FILE).exists());
}

#[test]
#[serial_test::serial]
fn retry_off_checkpoint_never_reads_unowned_log_rows() {
    let _off = RetryOff::set();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("docs");
    fs::create_dir(&path).unwrap();
    let oplog = OpLog::open(&path.join("oplog"), "docs", "fixture").unwrap();
    oplog
        .append_batch_for_task("ordinary", &[("upsert".into(), serde_json::json!({}))])
        .unwrap();
    fs::write(path.join("committed_seq"), b"1").unwrap();
    // A retry-only log read must not add a failure to the OFF maintenance seam.
    let segment = path.join("oplog/segment_0001.jsonl");
    fs::write(&segment, b"not a log row").unwrap();
    assert_eq!(
        HaSnapshotStage::checkpoint_retry(&oplog, &path, &path, 1).unwrap(),
        0
    );
    assert_eq!(fs::read(segment).unwrap(), b"not a log row");
    assert!(!path.join(retry_results::FILE).exists());
}
