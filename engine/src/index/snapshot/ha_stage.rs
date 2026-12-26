//! Freeze an HA checkpoint while its write-refusing boundary is held.
use super::*;
use crate::index::utils::is_temporary_entry;
use std::collections::BTreeSet;
use std::path::PathBuf;
use tantivy::Directory;
#[path = "retry_retirement.rs"]
mod retirement;

/// Owned immutable input for compression. Callers must hold the HA snapshot
/// boundary until staging returns, then release it before archiving this tree.
pub struct HaSnapshotStage {
    tree: tempfile::TempDir,
    stats: SnapshotStageStats,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SnapshotStageStats {
    pub bytes_copied: u64,
    pub files_linked: u64,
    pub apparent_bytes: u64,
}

impl HaSnapshotStage {
    pub fn stats(&self) -> SnapshotStageStats {
        self.stats
    }

    pub fn path(&self) -> &Path {
        self.tree.path()
    }

    /// Capture immutable certificates bounded by the frozen native prefix.
    /// Run after the writer/apply guards have been released.
    #[cfg(feature = "s3-snapshots")]
    pub(crate) fn capture_tasks(&mut self, source: &Path, contents: u64) -> Result<()> {
        write_staged(
            self.tree.path(),
            super::ha_tasks::FILE,
            &super::ha_tasks::capture(source, contents)?,
            &mut self.stats,
        )
    }

    /// One gate for snapshot and trim: never initialize history while OFF.
    pub(crate) fn retry_history(source: &Path) -> Result<bool> {
        use crate::index::ha_log::task_numbers::retry_results;
        if Self::retry_enabled() {
            return Ok(true);
        }
        match std::fs::symlink_metadata(source.join(retry_results::FILE)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => {
                tracing::warn!(file = retry_results::FILE, %error, "retry history lookup ignored while protection is OFF");
                Ok(false)
            }
            Ok(_) => Ok(true),
        }
    }

    pub(crate) fn retry_result<T>(result: Result<T>, fallback: T) -> Result<T> {
        retirement::best_effort(result, fallback)
    }

    pub(crate) fn retry_enabled() -> bool {
        retirement::enabled()
    }

    pub(crate) fn prepare_retry_owner(
        owner: crate::index::ha_log::task_numbers::retry_results::ProjectionOwner,
        oplog: &crate::index::oplog::OpLog,
        source: &Path,
    ) -> Result<Option<crate::index::ha_log::task_numbers::retry_results::ProjectionOwner>> {
        Ok(
            retirement::best_effort(retirement::keep(&owner, oplog, source), false)?
                .then_some(owner),
        )
    }

    pub(crate) fn retry_owner_blocking(
        oplog: &crate::index::oplog::OpLog,
        source: &Path,
    ) -> Result<Option<crate::index::ha_log::task_numbers::retry_results::ProjectionOwner>> {
        if !Self::retry_history(source)? {
            return Ok(None);
        }
        let owner =
            crate::index::ha_log::task_numbers::retry_results::ProjectionOwner::acquire_blocking(
                source,
            );
        match retirement::best_effort(owner.map(Some), None)? {
            Some(owner) => Self::prepare_retry_owner(owner, oplog, source),
            None => Ok(None),
        }
    }

    pub(crate) fn retire_off_history(
        oplog: &crate::index::oplog::OpLog,
        source: &Path,
    ) -> Result<()> {
        if !Self::retry_enabled() {
            drop(Self::retry_owner_blocking(oplog, source)?);
        }
        Ok(())
    }

    /// Shared maintenance owner; the raw projection also serves explicit recovery.
    pub(crate) fn checkpoint_retry(
        oplog: &crate::index::oplog::OpLog,
        source: &Path,
        staged: &Path,
        through: u64,
    ) -> Result<u64> {
        use crate::index::ha_log::task_numbers::retry_results;
        if !Self::retry_history(source)? {
            return Ok(0);
        }
        if Self::retry_enabled() {
            return retry_results::checkpoint(oplog, source, staged, through);
        }
        match Self::retry_owner_blocking(oplog, source)? {
            Some(owner) => Self::checkpoint_retry_owned(&owner, oplog, staged, through),
            None => Ok(0),
        }
    }

    pub(crate) fn capture_retry(
        &mut self,
        source: &Path,
        oplog: &crate::index::oplog::OpLog,
        through: u64,
    ) -> Result<()> {
        self.capture_retry_using(|staged| Self::checkpoint_retry(oplog, source, staged, through))
    }

    pub(crate) fn capture_retry_owned(
        &mut self,
        oplog: &crate::index::oplog::OpLog,
        through: u64,
        owner: &crate::index::ha_log::task_numbers::retry_results::ProjectionOwner,
    ) -> Result<()> {
        self.capture_retry_using(|staged| {
            Self::checkpoint_retry_owned(owner, oplog, staged, through)
        })
    }

    pub(crate) fn checkpoint_retry_owned(
        owner: &crate::index::ha_log::task_numbers::retry_results::ProjectionOwner,
        oplog: &crate::index::oplog::OpLog,
        staged: &Path,
        through: u64,
    ) -> Result<u64> {
        retirement::best_effort(owner.checkpoint(oplog, staged, through), 0)
    }

    fn capture_retry_using(&mut self, write: impl FnOnce(&Path) -> Result<u64>) -> Result<()> {
        use crate::index::ha_log::task_numbers::retry_results;
        let old = self
            .tree
            .path()
            .join(retry_results::FILE)
            .metadata()
            .map_or(0, |m| m.len());
        let bytes = write(self.tree.path())?;
        self.stats.bytes_copied += bytes;
        self.stats.apparent_bytes = self.stats.apparent_bytes - old + bytes;
        Ok(())
    }

    pub fn archive(self) -> Result<tempfile::NamedTempFile> {
        let volume = self
            .tree
            .path()
            .parent()
            .ok_or_else(|| FlapjackError::Io("snapshot stage has no data volume".into()))?;
        archive_ha_staged_tree(self.tree.path(), volume)
    }
}

pub fn stage_ha_snapshot(index: &Path) -> Result<HaSnapshotStage> {
    stage_using(index, &|source, target| std::fs::hard_link(source, target))
}

pub(crate) fn stage_ha_commit(
    index: &crate::index::Index,
    note: &crate::index::ha_log::SnapshotNote,
    contents: u64,
    deadline: std::time::Instant,
) -> Result<HaSnapshotStage> {
    stage_commit_with(index, note, contents, deadline, |_| {
        #[cfg(any(test, feature = "test-support", feature = "fault-injection"))]
        super::ha_copy::invoke_copy_hook(index.path());
    })
}

fn check_deadline(deadline: std::time::Instant) -> Result<()> {
    if std::time::Instant::now() >= deadline {
        return Err(FlapjackError::IndexPaused(
            "snapshot staging deadline".into(),
        ));
    }
    Ok(())
}

fn stage_commit_with(
    index: &crate::index::Index,
    note: &crate::index::ha_log::SnapshotNote,
    contents: u64,
    deadline: std::time::Instant,
    after_metas: impl FnOnce(&mut Option<tantivy::IndexMeta>),
) -> Result<HaSnapshotStage> {
    validate_ha_encryption_config()?;
    let source = index.path();
    let volume = source
        .parent()
        .ok_or_else(|| FlapjackError::Io("index has no volume".into()))?;
    let tree = tempfile::Builder::new()
        .prefix(".tmp-ha-export-tree-")
        .tempdir_in(volume)?;
    let mut stats = SnapshotStageStats::default();
    let lock = tantivy::directory::Lock {
        filepath: tantivy::directory::META_LOCK.filepath.clone(),
        is_blocking: false,
    };
    let meta_guard = loop {
        check_deadline(deadline)?;
        match index.inner().directory().acquire_lock(&lock) {
            Ok(guard) => break guard,
            Err(tantivy::directory::error::LockError::LockBusy) => {
                std::thread::sleep(std::time::Duration::from_millis(1))
            }
            Err(error) => return Err(FlapjackError::Tantivy(error.to_string())),
        }
    };
    let metas = index.inner().load_metas()?;
    let meta_json = serde_json::to_vec(&metas)?;
    let files = crate::index::utils::committed_segment_files(&metas);
    let mut meta_pin = Some(metas);
    drop(meta_guard);
    // Only metadata from the live Index pins its writer's inventory. Tests
    // release or replace that pin before completing a merge and its GC.
    after_metas(&mut meta_pin);
    let mut managed = BTreeSet::new();
    for file in files {
        check_deadline(deadline)?;
        std::fs::hard_link(source.join(&file), tree.path().join(&file))?;
        stats.files_linked += 1;
        stats.apparent_bytes += tree.path().join(&file).metadata()?.len();
        managed.insert(file);
    }
    managed.insert(PathBuf::from("meta.json"));
    write_staged(tree.path(), "meta.json", &meta_json, &mut stats)?;
    write_staged(
        tree.path(),
        ".managed.json",
        &serde_json::to_vec(&managed)?,
        &mut stats,
    )?;
    drop(meta_pin);
    stage_commit_rest(source, tree.path(), source, deadline, &mut stats)?;
    check_deadline(deadline)?;
    write_staged(
        tree.path(),
        "oplog/.retention_floor.json",
        &serde_json::to_vec(&serde_json::json!({"version":1,"retained_through":contents}))?,
        &mut stats,
    )?;
    write_staged(
        tree.path(),
        "ha-snapshot.json",
        &serde_json::to_vec(note)?,
        &mut stats,
    )?;
    let staged_contents = crate::index::oplog::read_committed_seq(tree.path());
    if staged_contents != contents || note.cursor.source_seq > contents {
        return Err(FlapjackError::InvalidDocument(
            "staged snapshot contents and cursor disagree".into(),
        ));
    }
    check_deadline(deadline)?;
    Ok(HaSnapshotStage { tree, stats })
}

fn write_staged(
    root: &Path,
    name: &str,
    bytes: &[u8],
    stats: &mut SnapshotStageStats,
) -> Result<()> {
    let target = root.join(name);
    std::fs::create_dir_all(target.parent().unwrap())?;
    std::fs::write(target, bytes)?;
    stats.bytes_copied += bytes.len() as u64;
    stats.apparent_bytes += bytes.len() as u64;
    Ok(())
}

fn stage_commit_rest(
    source: &Path,
    destination: &Path,
    root: &Path,
    deadline: std::time::Instant,
    stats: &mut SnapshotStageStats,
) -> Result<()> {
    std::fs::create_dir_all(destination)?;
    for entry in std::fs::read_dir(source)? {
        check_deadline(deadline)?;
        let entry = entry?;
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .map_err(|_| FlapjackError::Io("snapshot path escaped root".into()))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let segment = name.split('.').next().unwrap_or("");
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if is_temporary_entry(&path)
            || (kind.is_file()
                && segment.len() == 32
                && segment.bytes().all(|c| c.is_ascii_hexdigit()))
            || matches!(
                relative.to_str(),
                Some(
                    "meta.json"
                        | ".managed.json"
                        | "ha-snapshot.json"
                        | "ha-retry-results.json"
                        | "write_backpressure_pause.json"
                )
            )
            || ["oplog", "version_store", "write_admission"]
                .iter()
                .any(|prefix| relative.starts_with(prefix))
        {
            continue;
        }
        if kind.is_symlink() {
            return Err(FlapjackError::InvalidDocument(
                "refusing symbolic link in HA snapshot".into(),
            ));
        }
        let target = destination.join(entry.file_name());
        if kind.is_dir() {
            stage_commit_rest(&path, &target, root, deadline, stats)?;
        } else if relative.starts_with("replace") || relative.starts_with("vectors") {
            std::fs::hard_link(&path, &target)?;
            stats.files_linked += 1;
            stats.apparent_bytes += target.metadata()?.len();
        } else {
            let bytes = std::fs::copy(&path, &target)?;
            stats.bytes_copied += bytes;
            stats.apparent_bytes += bytes;
        }
    }
    Ok(())
}

fn stage_using(
    index: &Path,
    link: &impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<HaSnapshotStage> {
    let started = std::time::Instant::now();
    let mut timing = tracing::enabled!(target: "flapjack_snapshot_timing", tracing::Level::DEBUG)
        .then(|| [StageFileTiming::default(); 3]);
    validate_ha_encryption_config()?;
    let volume = index
        .parent()
        .ok_or_else(|| FlapjackError::Io("index has no data volume".into()))?;
    let tree = tempfile::Builder::new()
        .prefix(".tmp-ha-export-tree-")
        .tempdir_in(volume)?;
    with_ha_snapshot_copy(index, || {
        let managed = managed_files(index)?;
        stage_tree(index, tree.path(), index, &managed, link, &mut timing)
    })?;
    if let Some(timing) = timing {
        let classes: serde_json::Map<_, _> = ["oplog", "version_store", "other"]
            .into_iter()
            .zip(timing)
            .map(|(name, value)| {
                (
                    name.to_owned(),
                    serde_json::json!({
                        "linked_files": value.linked_files, "copied_files": value.copied_files,
                        "linked_bytes": value.linked_bytes, "copied_bytes": value.copied_bytes,
                        "linked_ms": value.linked_ms, "copied_ms": value.copied_ms,
                        "failed_links": value.failed_links, "stat_errors": value.stat_errors,
                    }),
                )
            })
            .collect();
        let segments_staged = std::fs::read(tree.path().join("meta.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|value| {
                value
                    .get("segments")
                    .and_then(|v| v.as_array())
                    .map(|v| v.len())
            });
        // The retention copy gate is already released before logging.
        tracing::debug!(target: "flapjack_snapshot_timing", phase = "stage_files",
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            classes = %serde_json::Value::Object(classes), segments_staged);
    }
    Ok(HaSnapshotStage {
        tree,
        stats: SnapshotStageStats::default(),
    })
}

#[derive(Clone, Copy, Default)]
struct StageFileTiming {
    linked_files: u64,
    copied_files: u64,
    linked_bytes: u64,
    copied_bytes: u64,
    linked_ms: f64,
    copied_ms: f64,
    failed_links: u64,
    stat_errors: u64,
}

fn timing_class(relative: &Path) -> usize {
    if relative.starts_with("oplog") {
        0
    } else if relative.starts_with("version_store")
        || relative
            .file_name()
            .is_some_and(|name| name == "versions.sqlite3")
    {
        1
    } else {
        2
    }
}

fn managed_files(index: &Path) -> Result<BTreeSet<PathBuf>> {
    let path = index.join(".managed.json");
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() {
        return Err(FlapjackError::InvalidDocument(
            "refusing symbolic link in HA snapshot".into(),
        ));
    }
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

fn immutable(relative: &Path, managed: &BTreeSet<PathBuf>) -> bool {
    managed.contains(relative)
        && relative != Path::new("meta.json")
        && relative != Path::new(".managed.json")
        && !relative.starts_with("oplog")
        && !relative.starts_with("version_store")
        && relative
            .file_name()
            .is_none_or(|name| name != "versions.sqlite3")
}

fn stage_tree(
    source: &Path,
    destination: &Path,
    root: &Path,
    managed: &BTreeSet<PathBuf>,
    link: &impl Fn(&Path, &Path) -> std::io::Result<()>,
    timing: &mut Option<[StageFileTiming; 3]>,
) -> Result<()> {
    std::fs::create_dir_all(destination)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        if is_temporary_entry(&path) {
            continue;
        }
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if kind.is_symlink() {
            return Err(FlapjackError::InvalidDocument(
                "refusing symbolic link in HA snapshot".into(),
            ));
        }
        let target = destination.join(entry.file_name());
        if kind.is_dir() {
            stage_tree(&path, &target, root, managed, link, timing)?;
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|_| FlapjackError::Io("snapshot source escaped its index".into()))?;
        let file_started = timing.as_ref().map(|_| std::time::Instant::now());
        if immutable(relative, managed) {
            if link(&path, &target).is_ok() {
                if let Some(timing) = timing.as_mut() {
                    let entry = &mut timing[timing_class(relative)];
                    entry.linked_files += 1;
                    entry.linked_ms += file_started.unwrap().elapsed().as_secs_f64() * 1000.0;
                    match target.metadata() {
                        Ok(meta) => entry.linked_bytes += meta.len(),
                        Err(_) => entry.stat_errors += 1,
                    }
                }
                continue;
            }
            if let Some(timing) = timing.as_mut() {
                timing[timing_class(relative)].failed_links += 1;
            }
            // A failed link must not leave a destination alias that copy could
            // truncate in place. This directory belongs only to this stage.
            match std::fs::remove_file(&target) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        match std::fs::copy(&path, &target) {
            Ok(bytes) => {
                if let Some(timing) = timing.as_mut() {
                    let entry = &mut timing[timing_class(relative)];
                    entry.copied_files += 1;
                    entry.copied_bytes += bytes;
                    // Includes a failed link attempt when fallback was required.
                    entry.copied_ms += file_started.unwrap().elapsed().as_secs_f64() * 1000.0;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !path.try_exists()? => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "retry_maintenance_boundary_tests.rs"]
mod retry_maintenance_boundary_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    #[cfg(feature = "s3-snapshots")]
    fn committed_stage_restores_only_task_certificates_inside_contents() {
        use crate::index::version_store::{ClientTaskRead, ClientTaskRow, VersionStore};
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index");
        let index = crate::index::Index::create_in_dir(&path).unwrap();
        index
            .add_documents_simple(&[serde_json::json!({"objectID":"kept"})])
            .unwrap();
        fs::write(path.join("committed_seq"), b"2").unwrap();
        VersionStore::record_client_tasks(
            &path,
            &[
                ClientTaskRow {
                    number: 701,
                    last_seq: 1,
                },
                ClientTaskRow {
                    number: 702,
                    last_seq: 2,
                },
                ClientTaskRow {
                    number: 703,
                    last_seq: 3,
                },
                ClientTaskRow {
                    number: 704,
                    last_seq: 0,
                },
            ],
        )
        .unwrap();
        let note = crate::index::ha_log::SnapshotNote {
            format: 1,
            tenant_id: "index".into(),
            index_identity: "fixture".into(),
            cursor: Default::default(),
            floor: 0,
            snapshot_key: String::new(),
            snapshot_sha256: String::new(),
            promotion_number: 0,
            writer_id: String::new(),
        };
        let mut stage = stage_ha_commit(
            &index,
            &note,
            2,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        )
        .unwrap();
        assert!(
            !stage.path().join(super::super::ha_tasks::FILE).exists(),
            "certificate export must not run inside the native capture hold"
        );
        VersionStore::record_client_tasks(
            &path,
            &[ClientTaskRow {
                number: 705,
                last_seq: 4,
            }],
        )
        .unwrap();
        stage.capture_tasks(&path, 2).unwrap();
        assert!(
            !stage.path().join("version_store").exists(),
            "never copy the object-version database"
        );
        let archive = stage.archive().unwrap();
        let restored = root.path().join("restored");
        import_ha_from_file(archive.path(), &restored).unwrap();
        assert_eq!(
            VersionStore::read_client_task(&restored, 701),
            ClientTaskRead::Published(1)
        );
        assert_eq!(
            VersionStore::read_client_task(&restored, 702),
            ClientTaskRead::Published(2)
        );
        for number in [703, 704, 705] {
            assert_eq!(
                VersionStore::read_client_task(&restored, number),
                ClientTaskRead::Unknown,
                "a snapshot cannot certify an unapplied, zero-position or unknown task"
            );
        }
        assert_eq!(
            VersionStore::read_client_task(&path, 703),
            ClientTaskRead::Published(3)
        );
    }

    #[test]
    fn committed_stage_keeps_hex_named_replacement_directories() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        let part = "replace/0123456789abcdef0123456789abcdef/0";
        fs::create_dir_all(source.join(part).parent().unwrap()).unwrap();
        fs::write(source.join(part), b"immutable replacement part").unwrap();
        let mut stats = SnapshotStageStats::default();
        stage_commit_rest(
            &source,
            &target,
            &source,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
            &mut stats,
        )
        .unwrap();
        assert_eq!(
            fs::read(target.join(part)).unwrap(),
            b"immutable replacement part"
        );
        assert_eq!(stats.files_linked, 1);
    }

    #[test]
    fn committed_stage_pins_live_inventory_across_completed_merge_and_gc() {
        for control in ["retained", "early-drop", "separate-index"] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("index");
            let index = crate::index::Index::create_in_dir(&path).unwrap();
            let mut writer = index.writer().unwrap();
            writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
            let id = index.inner().schema().get_field("_id").unwrap();
            for name in ["keep-a", "drop", "keep-b", "keep-c"] {
                let mut doc = tantivy::schema::TantivyDocument::default();
                doc.add_text(id, name);
                writer.add_document(doc).unwrap();
                writer.commit().unwrap();
            }
            writer.delete_term(tantivy::Term::from_field_text(id, "drop"));
            writer.commit().unwrap();
            let selected = index.inner().searchable_segment_ids().unwrap();
            assert!(selected.len() > 1);
            fs::write(path.join("committed_seq"), b"5").unwrap();
            let note = crate::index::ha_log::SnapshotNote {
                format: 1,
                tenant_id: "index".into(),
                index_identity: "fixture".into(),
                cursor: Default::default(),
                floor: 0,
                snapshot_key: String::new(),
                snapshot_sha256: String::new(),
                promotion_number: 0,
                writer_id: String::new(),
            };
            let separate = tantivy::Index::open_in_dir(&path).unwrap();
            let result = stage_commit_with(
                &index,
                &note,
                5,
                std::time::Instant::now() + std::time::Duration::from_secs(2),
                |pin| {
                    if control == "early-drop" {
                        drop(pin.take());
                    }
                    if control == "separate-index" {
                        *pin = Some(separate.load_metas().unwrap());
                    }
                    writer.merge(&selected).wait().unwrap();
                    writer.garbage_collect_files().wait().unwrap();
                    assert_eq!(index.inner().searchable_segment_ids().unwrap().len(), 1);
                },
            );
            if control != "retained" {
                assert!(
                    result.is_err(),
                    "unprotected metadata unexpectedly survived GC: {control}"
                );
                continue;
            }
            let stage = result.unwrap();
            let restored = tantivy::Index::open_in_dir(stage.path()).unwrap();
            assert_eq!(
                restored
                    .searchable_segment_ids()
                    .unwrap()
                    .into_iter()
                    .collect::<BTreeSet<_>>(),
                selected.into_iter().collect()
            );
            let reader = restored.reader().unwrap();
            let searcher = reader.searcher();
            let mut ids = BTreeSet::new();
            for segment in searcher.segment_readers() {
                let store = segment.get_store_reader(0).unwrap();
                for doc in segment.doc_ids_alive() {
                    use tantivy::schema::Value;
                    let document: tantivy::schema::TantivyDocument = store.get(doc).unwrap();
                    ids.insert(document.get_first(id).unwrap().as_str().unwrap().to_owned());
                }
            }
            assert_eq!(
                ids,
                BTreeSet::from_iter(["keep-a", "keep-b", "keep-c"].map(String::from))
            );
        }
    }

    #[test]
    fn committed_stage_deadline_discards_partial_tree_and_leaves_live_index_healthy() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index");
        let index = crate::index::Index::create_in_dir(&path).unwrap();
        index
            .add_documents_simple(&[serde_json::json!({"objectID":"kept"})])
            .unwrap();
        fs::write(path.join("committed_seq"), b"1").unwrap();
        let note = crate::index::ha_log::SnapshotNote {
            format: 1,
            tenant_id: "index".into(),
            index_identity: "fixture".into(),
            cursor: Default::default(),
            floor: 0,
            snapshot_key: String::new(),
            snapshot_sha256: String::new(),
            promotion_number: 0,
            writer_id: String::new(),
        };
        let result = stage_commit_with(
            &index,
            &note,
            1,
            std::time::Instant::now() + std::time::Duration::from_millis(1),
            |_| {
                std::thread::sleep(std::time::Duration::from_millis(10));
            },
        );
        assert!(matches!(result, Err(FlapjackError::IndexPaused(_))));
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        let stage = stage_ha_commit(
            &index,
            &note,
            1,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(
            tantivy::Index::open_in_dir(stage.path())
                .unwrap()
                .reader()
                .unwrap()
                .searcher()
                .num_docs(),
            1
        );
    }

    #[test]
    fn committed_stage_uses_selected_segments_and_floor_only_log() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index");
        let index = crate::index::Index::create_in_dir(&path).unwrap();
        index
            .add_documents_simple(&[serde_json::json!({"objectID":"one","marker":"captured"})])
            .unwrap();
        for directory in [
            "oplog",
            "version_store",
            "replace/stage",
            "vectors",
            "write_admission",
        ] {
            fs::create_dir_all(path.join(directory)).unwrap();
        }
        for name in [
            "oplog/segment_0001.jsonl",
            "write_admission/owner",
            "write_backpressure_pause.json",
            ".tmp-partial",
            "0123456789abcdef0123456789abcdef.store",
        ] {
            fs::write(path.join(name), b"must not be captured").unwrap();
        }
        crate::index::version_store::VersionStore::open(&path).unwrap();
        for name in [
            "settings.json",
            "rules.json",
            "synonyms.json",
            "ha-log-state.json",
            "replace/stage/0",
            "vectors/index.usearch",
            "vectors/id_map.json",
            "vectors/embedder_fingerprint.json",
        ] {
            fs::write(path.join(name), b"stable fixture").unwrap();
        }
        fs::write(path.join("committed_seq"), b"1").unwrap();
        fs::write(path.join("ha-snapshot.json"), b"stale live note").unwrap();
        let note = crate::index::ha_log::SnapshotNote {
            format: 1,
            tenant_id: "index".into(),
            index_identity: "fixture".into(),
            cursor: Default::default(),
            floor: 0,
            snapshot_key: String::new(),
            snapshot_sha256: String::new(),
            promotion_number: 0,
            writer_id: String::new(),
        };
        let mut stage = stage_ha_commit(
            &index,
            &note,
            1,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        )
        .unwrap();
        // Complete the same post-hold certificate export as the runtime owner.
        stage.capture_tasks(&path, 1).unwrap();
        let committed = tantivy::Index::open_in_dir(stage.path()).unwrap();
        let mut expected = BTreeSet::from_iter(
            [
                "meta.json",
                ".managed.json",
                ".tantivy-meta.lock",
                ".tantivy-writer.lock",
                "committed_seq",
                "ha-snapshot.json",
                "ha-client-tasks.json",
                "settings.json",
                "rules.json",
                "synonyms.json",
                "ha-log-state.json",
                "replace/stage/0",
                "vectors/index.usearch",
                "vectors/id_map.json",
                "vectors/embedder_fingerprint.json",
                "oplog/.retention_floor.json",
            ]
            .map(PathBuf::from),
        );
        for segment in committed.load_metas().unwrap().segments {
            expected.extend(segment.list_files().into_iter().filter(|file| {
                file.extension().is_none_or(|ext| ext != "del")
                    || segment.delete_opstamp().is_some()
            }));
        }
        fn listing(root: &Path, dir: &Path, files: &mut BTreeSet<PathBuf>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    listing(root, &path, files);
                } else {
                    files.insert(path.strip_prefix(root).unwrap().to_owned());
                }
            }
        }
        let mut actual = BTreeSet::new();
        listing(stage.path(), stage.path(), &mut actual);
        assert_eq!(actual, expected);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &fs::read(stage.path().join("oplog/.retention_floor.json")).unwrap()
            )
            .unwrap(),
            serde_json::json!({"version":1,"retained_through":1})
        );
        assert_eq!(
            fs::read(stage.path().join("ha-snapshot.json")).unwrap(),
            serde_json::to_vec(&note).unwrap()
        );
        assert_eq!(committed.reader().unwrap().searcher().num_docs(), 1);
    }

    fn specimen(root: &Path) -> PathBuf {
        let index = root.join("index");
        fs::create_dir_all(index.join("oplog")).unwrap();
        fs::create_dir_all(index.join("version_store")).unwrap();
        for name in [
            "immutable.store",
            "meta.json",
            "settings.json",
            "oplog/segment_0001.jsonl",
            "version_store/versions.sqlite3",
        ] {
            fs::write(index.join(name), format!("before:{name}")).unwrap();
        }
        fs::write(
            index.join(".managed.json"),
            serde_json::to_vec(&[
                "immutable.store",
                "meta.json",
                "oplog/segment_0001.jsonl",
                "version_store/versions.sqlite3",
                "not-yet-created.store",
            ])
            .unwrap(),
        )
        .unwrap();
        index
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn slice4_a6_links_managed_immutable_files_but_copies_mutable_state() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let index = specimen(root.path());
        let staged = stage_ha_snapshot(&index).unwrap();
        assert_eq!(
            fs::metadata(index.join("immutable.store")).unwrap().ino(),
            fs::metadata(staged.path().join("immutable.store"))
                .unwrap()
                .ino()
        );
        for name in [
            "meta.json",
            ".managed.json",
            "settings.json",
            "oplog/segment_0001.jsonl",
            "version_store/versions.sqlite3",
        ] {
            assert_ne!(
                fs::metadata(index.join(name)).unwrap().ino(),
                fs::metadata(staged.path().join(name)).unwrap().ino(),
                "mutable path was linked: {name}"
            );
        }
        // Immutable native files can be unlinked by GC; a new pathname never
        // changes the captured inode. Mutable files can be rewritten in place.
        fs::remove_file(index.join("immutable.store")).unwrap();
        fs::write(index.join("immutable.store"), b"replacement inode").unwrap();
        for name in [
            "meta.json",
            "settings.json",
            "oplog/segment_0001.jsonl",
            "version_store/versions.sqlite3",
        ] {
            fs::write(index.join(name), b"after").unwrap();
        }
        let archive = staged.archive().unwrap();
        let restored = root.path().join("restored");
        import_ha_from_file(archive.path(), &restored).unwrap();
        for name in [
            "immutable.store",
            "meta.json",
            "settings.json",
            "oplog/segment_0001.jsonl",
            "version_store/versions.sqlite3",
        ] {
            assert_eq!(
                fs::read(restored.join(name)).unwrap(),
                format!("before:{name}").as_bytes()
            );
        }
        assert!(!restored.join("not-yet-created.store").exists());
    }

    #[test]
    #[serial_test::serial]
    fn slice4_a6_any_link_error_falls_back_to_an_independent_copy() {
        let root = tempfile::tempdir().unwrap();
        let index = specimen(root.path());
        let staged = stage_using(&index, &|source, target| {
            // Even an error after creating a link must not let fallback copy
            // truncate the source through that destination alias.
            fs::hard_link(source, target)?;
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "forced link failure",
            ))
        })
        .unwrap();
        fs::write(index.join("immutable.store"), b"later mutation").unwrap();
        assert_eq!(
            fs::read(staged.path().join("immutable.store")).unwrap(),
            b"before:immutable.store"
        );
        let archive = staged.archive().unwrap();
        let restored = root.path().join("restored");
        import_ha_from_file(archive.path(), &restored).unwrap();
        assert_eq!(
            fs::read(restored.join("immutable.store")).unwrap(),
            b"before:immutable.store"
        );
    }

    #[test]
    #[serial_test::serial]
    fn slice4_a6_skips_temporaries_and_a_managed_file_that_disappears() {
        let root = tempfile::tempdir().unwrap();
        let index = specimen(root.path());
        for name in [".tmp-writing", ".settings.tmp", "manifest.json.tmp"] {
            fs::write(index.join(name), b"unfinished").unwrap();
        }
        let staged = stage_using(&index, &|source, _| {
            fs::remove_file(source)?;
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "listed before create",
            ))
        })
        .unwrap();
        assert!(!staged.path().join("immutable.store").exists());
        assert!(!staged.path().join("not-yet-created.store").exists());
        for name in [".tmp-writing", ".settings.tmp", "manifest.json.tmp"] {
            assert!(!staged.path().join(name).exists());
        }
        assert!(staged.path().join("meta.json").is_file());
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn slice4_a6_rejects_source_and_managed_list_symlinks() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let index = specimen(root.path());
        symlink(root.path(), index.join("escape")).unwrap();
        assert!(stage_ha_snapshot(&index).is_err());
        fs::remove_file(index.join("escape")).unwrap();
        fs::remove_file(index.join(".managed.json")).unwrap();
        fs::write(root.path().join("external"), b"not an index file").unwrap();
        symlink(root.path().join("external"), index.join(".managed.json")).unwrap();
        assert!(stage_ha_snapshot(&index).is_err());
    }

    #[test]
    #[serial_test::serial]
    fn slice4_a6_actual_oplog_retraction_does_not_rewrite_staged_bytes() {
        use crate::index::oplog::OpLog;
        let root = tempfile::tempdir().unwrap();
        let index = root.path().join("index");
        fs::create_dir_all(&index).unwrap();
        let log = OpLog::open(&index.join("oplog"), "docs", "fixture").unwrap();
        log.append_batch_for_task(
            "before",
            &[(
                "upsert".into(),
                serde_json::json!({"objectID":"old","body":{"value":"before"}}),
            )],
        )
        .unwrap();
        let source = index.join("oplog/segment_0001.jsonl");
        let before = fs::read(&source).unwrap();
        let staged = stage_ha_snapshot(&index).unwrap();
        assert_eq!(log.retract_from(1).unwrap(), 1);
        log.append_batch_for_task(
            "replacement",
            &[(
                "upsert".into(),
                serde_json::json!({"objectID":"replacement","body":{"value":"after"}}),
            )],
        )
        .unwrap();
        assert_ne!(fs::read(&source).unwrap(), before);
        assert_eq!(
            fs::read(staged.path().join("oplog/segment_0001.jsonl")).unwrap(),
            before
        );
    }
}
