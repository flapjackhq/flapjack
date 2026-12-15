use super::*;
use crate::index::format_gate::{require_compatible, REQUIRED_FORMAT_FILE};

fn future_requirement(root: &Path) -> Vec<u8> {
    let bytes = br#"{"version":1,"requiredFeatures":["geo_lossless_v1"]}"#.to_vec();
    std::fs::write(root.join(REQUIRED_FORMAT_FILE), &bytes).unwrap();
    bytes
}

#[test]
fn format_gate_legacy_and_empty_requirements_are_read_only() {
    let tmp = TempDir::new().unwrap();
    require_compatible(&tmp.path().join("new-index")).unwrap();
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    let bytes = br#"{"version":1,"requiredFeatures":[]}"#;
    std::fs::write(tmp.path().join(REQUIRED_FORMAT_FILE), bytes).unwrap();
    require_compatible(tmp.path()).unwrap();
    assert_eq!(
        std::fs::read(tmp.path().join(REQUIRED_FORMAT_FILE)).unwrap(),
        bytes
    );
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
}

#[test]
fn format_gate_refuses_constructor_before_retired_cleanup() {
    let tmp = TempDir::new().unwrap();
    let retired = tmp.path().join(".retired_indexes").join("keep");
    std::fs::create_dir_all(&retired).unwrap();
    std::fs::write(retired.join("proof"), b"keep these exact bytes").unwrap();
    let manifest = future_requirement(tmp.path());
    assert!(std::panic::catch_unwind(|| IndexManager::new(tmp.path())).is_err());
    assert_eq!(
        std::fs::read(retired.join("proof")).unwrap(),
        b"keep these exact bytes"
    );
    assert_eq!(
        std::fs::read(tmp.path().join(REQUIRED_FORMAT_FILE)).unwrap(),
        manifest
    );
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 2);
}

#[test]
fn format_gate_direct_open_create_and_existing_writer_refuse() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("legacy");
    let index = Index::create_in_dir(&path).unwrap();
    let meta = std::fs::read(path.join("meta.json")).unwrap();
    future_requirement(tmp.path());
    assert!(Index::open(&path).is_err());
    assert!(index.writer().is_err());
    let new_path = tmp.path().join("must-not-create");
    assert!(Index::create_in_dir(&new_path).is_err());
    assert!(!new_path.exists());
    assert_eq!(std::fs::read(path.join("meta.json")).unwrap(), meta);
}

#[tokio::test]
async fn format_gate_precedes_open_error_recovery_and_publication_repair() {
    let tmp = TempDir::new().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant("legacy").unwrap();
    manager.unload(&"legacy".into()).unwrap();
    let path = tmp.path().join("legacy");
    std::fs::create_dir_all(path.join("oplog")).unwrap();
    std::fs::write(path.join("committed_seq"), b"50").unwrap();
    future_requirement(tmp.path());
    let load = manager.get_or_load("legacy");
    assert!(load
        .err()
        .unwrap()
        .to_string()
        .contains("unsupported engine data format"));
    assert!(manager
        .repair_publications_before_serve()
        .unwrap_err()
        .to_string()
        .contains("unsupported engine data format"));
    assert_eq!(std::fs::read(path.join("committed_seq")).unwrap(), b"50");
}

#[test]
fn format_gate_rejects_unknown_schema_version_and_features() {
    let tmp = TempDir::new().unwrap();
    for raw in [
        "{",
        "{}",
        "{\"version\":1,\"requiredFeatures\":null}",
        "{\"version\":2,\"requiredFeatures\":[]}",
        "{\"version\":1,\"requiredFeatures\":[],\"ignored\":true}",
        "{\"version\":1,\"requiredFeatures\":[\"import_resume_upsert_v1\"]}",
    ] {
        std::fs::write(tmp.path().join(REQUIRED_FORMAT_FILE), raw).unwrap();
        let error = require_compatible(tmp.path()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("unsupported engine data format"));
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(REQUIRED_FORMAT_FILE)).unwrap(),
            raw
        );
    }
}

#[cfg(unix)]
#[test]
fn format_gate_physical_parent_prevents_alias_bypass() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("root");
    let index = root.join("index");
    std::fs::create_dir_all(&index).unwrap();
    future_requirement(&root);
    let alias = tmp.path().join("alias");
    std::os::unix::fs::symlink(&index, &alias).unwrap();
    assert!(require_compatible(&alias).is_err());
    assert!(require_compatible(&alias.join("new-child")).is_err());
}

#[test]
fn format_gate_regular_file_entry_preserves_legacy_errors_and_checks_ancestors() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("not-a-directory");
    std::fs::write(&file, b"unchanged").unwrap();
    require_compatible(&file).unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"unchanged");
    let manifest = future_requirement(tmp.path());
    let error = require_compatible(&file).unwrap_err();
    assert!(error.to_string().contains("unsupported engine data format"));
    assert_eq!(std::fs::read(&file).unwrap(), b"unchanged");
    assert_eq!(
        std::fs::read(tmp.path().join(REQUIRED_FORMAT_FILE)).unwrap(),
        manifest
    );
}
