//! Freeze an HA checkpoint while its write-refusing boundary is held.
use super::*;
use crate::index::utils::is_temporary_entry;
use std::collections::BTreeSet;
use std::path::PathBuf;

/// Owned immutable input for compression. Callers must hold the HA snapshot
/// boundary until staging returns, then release it before archiving this tree.
pub struct HaSnapshotStage {
    tree: tempfile::TempDir,
}

impl HaSnapshotStage {
    pub fn path(&self) -> &Path {
        self.tree.path()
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

fn stage_using(
    index: &Path,
    link: &impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<HaSnapshotStage> {
    validate_ha_encryption_config()?;
    let volume = index
        .parent()
        .ok_or_else(|| FlapjackError::Io("index has no data volume".into()))?;
    let tree = tempfile::Builder::new()
        .prefix(".tmp-ha-export-tree-")
        .tempdir_in(volume)?;
    with_ha_snapshot_copy(index, || {
        let managed = managed_files(index)?;
        stage_tree(index, tree.path(), index, &managed, link)
    })?;
    Ok(HaSnapshotStage { tree })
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
            stage_tree(&path, &target, root, managed, link)?;
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|_| FlapjackError::Io("snapshot source escaped its index".into()))?;
        if immutable(relative, managed) {
            if link(&path, &target).is_ok() {
                continue;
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
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !path.try_exists()? => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
