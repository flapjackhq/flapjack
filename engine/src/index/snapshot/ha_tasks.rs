//! Bounded task certificates travel with the exact frozen native prefix.
use super::*;
use crate::index::version_store::{ClientTaskRow, VersionStore, CLIENT_TASK_KEEP};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub(super) const FILE: &str = "ha-client-tasks.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Certificates {
    contents: u64,
    tasks: Vec<ClientTaskRow>,
}

pub(super) fn capture(source: &Path, contents: u64) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&Certificates {
        contents,
        tasks: VersionStore::snapshot_client_tasks(source, contents)?,
    })?)
}

/// Install before the restored tree becomes visible. Absence carries no proof;
/// a complete version DB in a local export already owns its task certificates.
pub(super) fn install(tree: &Path) -> Result<()> {
    install_with_limit(tree, CLIENT_TASK_KEEP)
}

fn install_with_limit(tree: &Path, keep: usize) -> Result<()> {
    let path = tree.join(FILE);
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    // Each certificate has two bounded integers. Refuse oversized metadata
    // before allocating its JSON; the log/archive digest remains the authority.
    if file.metadata()?.len() > (keep as u64 * 96 + 128) {
        return Err(FlapjackError::InvalidDocument(
            "HA snapshot task certificates exceed their bound".into(),
        ));
    }
    let certificates: Certificates = serde_json::from_reader(file)?;
    let mut numbers = BTreeSet::new();
    let mut positions = BTreeSet::new();
    if certificates.contents != crate::index::oplog::read_checked_committed_seq(tree)?.unwrap_or(0)
        || certificates.tasks.len() > keep
        || certificates.tasks.iter().any(|task| {
            task.number <= 0
                || task.number == i64::MAX
                || task.last_seq == 0
                || task.last_seq > certificates.contents
                || !numbers.insert(task.number)
                || !positions.insert(task.last_seq)
        })
    {
        return Err(FlapjackError::InvalidDocument(
            "HA snapshot task certificate is outside its captured prefix".into(),
        ));
    }
    VersionStore::record_client_tasks(tree, &certificates.tasks)?;
    // The live task table is the sole owner; do not carry a stale export into
    // a later ordinary snapshot of this restored folder.
    std::fs::remove_file(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_task_metadata_refuses_unproven_or_duplicate_certificates_before_install() {
        for value in [
            serde_json::json!({"contents":3,"tasks":[{"number":701,"last_seq":2}]}),
            serde_json::json!({"contents":2,"tasks":[{"number":701,"last_seq":3}]}),
            serde_json::json!({"contents":2,"tasks":[{"number":701,"last_seq":0}]}),
            serde_json::json!({"contents":2,"tasks":[{"number":0,"last_seq":1}]}),
            serde_json::json!({"contents":2,"tasks":[{"number":701,"last_seq":1},{"number":701,"last_seq":2}]}),
            serde_json::json!({"contents":2,"tasks":[{"number":701,"last_seq":1},{"number":702,"last_seq":1}]}),
        ] {
            let tree = tempfile::tempdir().unwrap();
            std::fs::write(tree.path().join("committed_seq"), b"2").unwrap();
            std::fs::write(tree.path().join(FILE), serde_json::to_vec(&value).unwrap()).unwrap();
            assert!(install(tree.path()).is_err(), "accepted {value}");
            assert!(
                !tree.path().join("version_store").exists(),
                "invalid proof created a task table"
            );
        }
    }

    #[test]
    fn snapshot_task_metadata_retention_bound_never_infers_an_older_task() {
        use crate::index::version_store::ClientTaskRead;
        let source = tempfile::tempdir().unwrap();
        VersionStore::record_client_tasks(
            source.path(),
            &[
                ClientTaskRow {
                    number: 10,
                    last_seq: 1,
                },
                ClientTaskRow {
                    number: 20,
                    last_seq: 2,
                },
                ClientTaskRow {
                    number: 30,
                    last_seq: 3,
                },
                ClientTaskRow {
                    number: 40,
                    last_seq: 4,
                },
            ],
        )
        .unwrap();
        let tasks = VersionStore::snapshot_client_tasks_limited(source.path(), 3, 2).unwrap();
        assert_eq!(
            tasks.iter().map(|row| row.number).collect::<Vec<_>>(),
            vec![30, 20]
        );
        let tree = tempfile::tempdir().unwrap();
        std::fs::write(tree.path().join("committed_seq"), b"3").unwrap();
        std::fs::write(
            tree.path().join(FILE),
            serde_json::to_vec(&Certificates { contents: 3, tasks }).unwrap(),
        )
        .unwrap();
        install_with_limit(tree.path(), 2).unwrap();
        for (number, expected) in [
            (10, ClientTaskRead::Unknown),
            (19, ClientTaskRead::Unknown),
            (20, ClientTaskRead::Published(2)),
            (30, ClientTaskRead::Published(3)),
            (40, ClientTaskRead::Unknown),
        ] {
            assert_eq!(
                VersionStore::read_client_task(tree.path(), number),
                expected
            );
        }
    }

    #[test]
    fn snapshot_task_metadata_refuses_count_and_byte_overflow_before_install() {
        for oversize_file in [false, true] {
            let tree = tempfile::tempdir().unwrap();
            std::fs::write(tree.path().join("committed_seq"), b"3").unwrap();
            let path = tree.path().join(FILE);
            if oversize_file {
                std::fs::File::create(path)
                    .unwrap()
                    .set_len(2 * 96 + 129)
                    .unwrap();
            } else {
                std::fs::write(path, serde_json::to_vec(&serde_json::json!({"contents":3,"tasks":[{"number":10,"last_seq":1},{"number":20,"last_seq":2},{"number":30,"last_seq":3}]})).unwrap()).unwrap();
            }
            assert!(install_with_limit(tree.path(), 2).is_err());
            assert!(!tree.path().join("version_store").exists());
        }
    }
}
