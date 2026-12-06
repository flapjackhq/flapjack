//! MOVE and COPY staging hard-link committed segment files. Two names that
//! share those files must still be fully independent: writes, merges and
//! deletes on one never change the other's records, settings or file bytes.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn document(id: String) -> Document {
    Document::from_json(&serde_json::json!({"objectID": id, "title": "linked staging"})).unwrap()
}

async fn seed(manager: &IndexManager, tenant: &str, records: usize) {
    manager.create_tenant(tenant).unwrap();
    manager
        .add_documents_sync(
            tenant,
            (0..records)
                .map(|i| document(format!("{tenant}_seed_{i}")))
                .collect(),
        )
        .await
        .unwrap();
    std::fs::write(
        manager.base_path.join(tenant).join("settings.json"),
        format!(r#"{{"hitsPerPage":{}}}"#, 10 + records),
    )
    .unwrap();
    manager.invalidate_settings_cache(tenant);
    // A committed delete before staging: the source carries a `.del` file.
    manager
        .delete_documents_sync(tenant, vec![format!("{tenant}_seed_0")])
        .await
        .unwrap();
}

/// 1,000 records in 20 commits (many segments), a full merge, then a delete.
async fn churn(manager: &IndexManager, tenant: &str) {
    for batch in 0..20 {
        manager
            .add_documents_sync(
                tenant,
                (0..50)
                    .map(|i| document(format!("{tenant}_churn_{batch}_{i}")))
                    .collect(),
            )
            .await
            .unwrap();
    }
    manager.compact_index_sync(tenant).await.unwrap();
    manager
        .delete_documents_sync(tenant, vec![format!("{tenant}_churn_0_0")])
        .await
        .unwrap();
}

fn record_ids(manager: &IndexManager, tenant: &str) -> BTreeSet<String> {
    manager
        .search(tenant, "", None, None, 10_000)
        .unwrap()
        .documents
        .into_iter()
        .map(|hit| hit.document.id)
        .collect()
}

/// Stable file bytes, using the same temporary classifier as COPY/MOVE and
/// snapshot staging. The final pause JSON is a live diagnostic rewritten after
/// task publication, so it is excluded separately.
fn tree_bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn collect(root: &Path, current: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(current).unwrap() {
            let path = entry.unwrap().path();
            if crate::index::utils::is_temporary_entry(&path) {
                continue;
            }
            if path.is_dir() {
                collect(root, &path, files);
            } else {
                let relative = path.strip_prefix(root).unwrap().to_path_buf();
                if relative.as_os_str()
                    == crate::index::write_queue::backpressure::WRITE_BACKPRESSURE_PAUSE_FILE_NAME
                {
                    continue;
                }
                files.insert(relative, std::fs::read(&path).unwrap());
            }
        }
    }
    let mut files = BTreeMap::new();
    collect(root, root, &mut files);
    files
}

#[test]
fn byte_snapshot_excludes_a_live_pause_artifact_replacement() {
    use crate::index::write_queue::backpressure;
    use std::sync::{Arc, Mutex};
    let root = tempfile::tempdir().unwrap();
    let tenant = "pause_snapshot";
    let index = root.path().join(tenant);
    std::fs::create_dir(&index).unwrap();
    let settings = br#"{"hitsPerPage":17}"#.to_vec();
    std::fs::write(index.join("settings.json"), &settings).unwrap();
    let observed = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&observed);
    let during_publication = index.clone();
    let _hook = backpressure::set_pause_artifact_publication_hook_for_test(
        &backpressure::pause_artifact_path(root.path(), tenant),
        Arc::new(move |temporary| {
            assert!(
                temporary.is_file(),
                "the real replacement must be in flight"
            );
            assert!(crate::index::utils::is_temporary_entry(temporary));
            *captured.lock().unwrap() = Some(tree_bytes(&during_publication));
        }),
    );
    backpressure::force_backpressure_pause_for_test(root.path(), tenant).unwrap();
    backpressure::remove_tenant_state(root.path(), tenant);
    let before_rename = observed
        .lock()
        .unwrap()
        .take()
        .expect("real publication hook");
    assert_eq!(
        before_rename.get(Path::new("settings.json")),
        Some(&settings)
    );
    assert_eq!(
        before_rename,
        tree_bytes(&index),
        "an atomic pause-artifact replacement must not appear in the stable tree snapshot"
    );
}

struct NameState {
    records: BTreeSet<String>,
    hits_per_page: u32,
    bytes: BTreeMap<PathBuf, Vec<u8>>,
}

fn name_state(manager: &IndexManager, tenant: &str) -> NameState {
    NameState {
        records: record_ids(manager, tenant),
        hits_per_page: manager.get_settings(tenant).unwrap().hits_per_page,
        bytes: tree_bytes(&manager.base_path.join(tenant)),
    }
}

fn assert_unchanged(manager: &IndexManager, tenant: &str, before: &NameState, context: &str) {
    assert_unchanged_except(manager, tenant, before, context, &[]);
}

/// [`assert_unchanged`], ignoring files under the given top-level folders.
fn assert_unchanged_except(
    manager: &IndexManager,
    tenant: &str,
    before: &NameState,
    context: &str,
    ignored_folders: &[&str],
) {
    let after = name_state(manager, tenant);
    assert_eq!(
        after.records, before.records,
        "{context}: records of {tenant}"
    );
    assert_eq!(
        after.hits_per_page, before.hits_per_page,
        "{context}: settings of {tenant}"
    );
    let changed: Vec<&PathBuf> = before
        .bytes
        .keys()
        .chain(after.bytes.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|path| {
            !ignored_folders
                .iter()
                .any(|folder| path.starts_with(folder))
        })
        .filter(|path| before.bytes.get(*path) != after.bytes.get(*path))
        .collect();
    assert!(
        changed.is_empty(),
        "{context}: file bytes of {tenant} changed: {changed:?}"
    );
}

/// Top-level files the two names share by inode (linked at staging).
#[cfg(unix)]
fn shared_segment_files(left: &Path, right: &Path) -> usize {
    use std::os::unix::fs::MetadataExt;
    std::fs::read_dir(left)
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().unwrap().is_file())
        .filter(|entry| {
            std::fs::metadata(right.join(entry.file_name()))
                .is_ok_and(|other| other.ino() == entry.metadata().unwrap().ino())
        })
        .count()
}

/// Both names exist and share segment files: each side's churn leaves the
/// other unchanged, and both serve their own records after a restart.
async fn assert_names_independent(
    root: &Path,
    manager: std::sync::Arc<IndexManager>,
    left: &str,
    right: &str,
) {
    let left_before = name_state(&manager, left);
    let right_before = name_state(&manager, right);

    churn(&manager, left).await;
    assert_unchanged(
        &manager,
        right,
        &right_before,
        &format!("after churn on {left}"),
    );
    let left_after = record_ids(&manager, left);
    assert_eq!(left_after.len(), left_before.records.len() + 999);

    let left_settled = name_state(&manager, left);
    churn(&manager, right).await;
    assert_unchanged(
        &manager,
        left,
        &left_settled,
        &format!("after churn on {right}"),
    );
    let right_after = record_ids(&manager, right);
    assert_eq!(right_after.len(), right_before.records.len() + 999);
    manager.graceful_shutdown().await;
    drop(manager);

    let restarted = IndexManager::new(root);
    assert_eq!(
        record_ids(&restarted, left),
        left_after,
        "{left} after restart"
    );
    assert_eq!(
        record_ids(&restarted, right),
        right_after,
        "{right} after restart"
    );
    for (name, before) in [(left, &left_before), (right, &right_before)] {
        assert_eq!(
            restarted.get_settings(name).unwrap().hits_per_page,
            before.hits_per_page,
            "{name} settings after restart"
        );
    }
    restarted.graceful_shutdown().await;
}

/// A delete right after staging, before any merge, lands on a segment both
/// names share: Tantivy writes a new `<id>.<opstamp>.del` under the deleting
/// name only. The other name keeps the record and its bytes, also after a
/// restart.
async fn assert_delete_on_shared_segment_is_private(
    root: &Path,
    manager: std::sync::Arc<IndexManager>,
    left: &str,
    right: &str,
    shared_record: &str,
) {
    assert!(record_ids(&manager, left).contains(shared_record));
    let right_before = name_state(&manager, right);
    assert!(right_before.records.contains(shared_record));

    manager
        .delete_documents_sync(left, vec![shared_record.to_string()])
        .await
        .unwrap();
    assert!(!record_ids(&manager, left).contains(shared_record));
    assert_unchanged(
        &manager,
        right,
        &right_before,
        &format!("after delete on {left}"),
    );
    manager.graceful_shutdown().await;
    drop(manager);

    let restarted = IndexManager::new(root);
    assert!(!record_ids(&restarted, left).contains(shared_record));
    // A shutdown and restart rewrite each name's own version-store SQLite
    // file, which staging always copies and never links (checked below), so
    // after a restart its bytes are not compared; every other file still is.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let store = |name: &str| {
            std::fs::metadata(root.join(name).join("version_store/versions.sqlite3"))
                .unwrap()
                .ino()
        };
        assert_ne!(
            store(left),
            store(right),
            "version stores must not be shared"
        );
    }
    assert_unchanged_except(
        &restarted,
        right,
        &right_before,
        &format!("after delete on {left} and a restart"),
        &["version_store"],
    );
    restarted.graceful_shutdown().await;
}

/// `alpha` (40 records, one deleted) COPIED to `beta`; both share segments.
async fn copied_pair(root: &Path) -> std::sync::Arc<IndexManager> {
    let manager = IndexManager::new(root);
    seed(&manager, "alpha", 40).await;
    manager.copy_index("alpha", "beta", None).await.unwrap();
    assert_eq!(record_ids(&manager, "beta"), record_ids(&manager, "alpha"));
    #[cfg(unix)]
    assert!(
        shared_segment_files(&root.join("alpha"), &root.join("beta")) > 0,
        "COPY staging must hard-link committed segment files"
    );
    manager
}

/// `alpha` MOVED onto `beta`, committed, then stopped before removing its
/// source: the state a crash or failed removal leaves, with both names on
/// disk sharing segments.
async fn moved_pair_with_source_left_behind(root: &Path) -> std::sync::Arc<IndexManager> {
    use publication::PublicationFaultPoint;
    let manager = IndexManager::new(root);
    seed(&manager, "alpha", 40).await;
    seed(&manager, "beta", 5).await;
    let interrupted = manager
        .move_index_with_fault_for_test("alpha", "beta", PublicationFaultPoint::BeforeSourceCleanup)
        .await;
    assert!(interrupted.is_err());
    assert_eq!(record_ids(&manager, "beta"), record_ids(&manager, "alpha"));
    #[cfg(unix)]
    assert!(
        shared_segment_files(&root.join("alpha"), &root.join("beta")) > 0,
        "MOVE staging must hard-link committed segment files"
    );
    manager
}

#[tokio::test]
async fn copy_shares_segment_files_and_leaves_both_names_independent() {
    let root = tempfile::TempDir::new().unwrap();
    let manager = copied_pair(root.path()).await;
    assert_names_independent(root.path(), manager, "alpha", "beta").await;
}

#[tokio::test]
async fn move_source_left_behind_shares_segment_files_and_stays_independent() {
    let root = tempfile::TempDir::new().unwrap();
    let manager = moved_pair_with_source_left_behind(root.path()).await;
    assert_names_independent(root.path(), manager, "alpha", "beta").await;
}

#[tokio::test]
async fn copy_then_delete_on_a_shared_segment_leaves_the_other_name_unchanged() {
    let root = tempfile::TempDir::new().unwrap();
    let manager = copied_pair(root.path()).await;
    assert_delete_on_shared_segment_is_private(
        root.path(),
        manager,
        "alpha",
        "beta",
        "alpha_seed_1",
    )
    .await;
}

#[tokio::test]
async fn move_then_delete_on_a_shared_segment_leaves_the_other_name_unchanged() {
    let root = tempfile::TempDir::new().unwrap();
    let manager = moved_pair_with_source_left_behind(root.path()).await;
    // The destination deletes here: the left-behind source keeps the record.
    assert_delete_on_shared_segment_is_private(
        root.path(),
        manager,
        "beta",
        "alpha",
        "alpha_seed_1",
    )
    .await;
}
