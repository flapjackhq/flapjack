//! Replacement admission and durable completion marker; native effects use the queue.
use super::replace_stage::{self, Admission, Part};
use crate::error::{FlapjackError, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Commit {
    pub id: String,
    pub parts: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Marker {
    pub id: String,
    pub parts: u64,
    pub source_seq: u64,
}

fn invalid(message: &str) -> FlapjackError {
    FlapjackError::InvalidQuery(format!("Invalid HA replacement commit: {message}"))
}

fn conflict(message: &str) -> FlapjackError {
    FlapjackError::InvalidQuery(format!("{}{message}", replace_stage::CONFLICT))
}

pub(crate) fn marker(tenant: &Path) -> Result<Option<Marker>> {
    if !replace_stage::checked_directory(&tenant.join("replace"))? {
        return Ok(None);
    }
    let file = tenant.join("replace/committed");
    match std::fs::symlink_metadata(&file) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
            let marker: Marker = serde_json::from_slice(&std::fs::read(file)?)?;
            if !replace_stage::valid_id(&marker.id) || marker.parts == 0 || marker.source_seq == 0 {
                return Err(invalid("invalid committed marker"));
            }
            Ok(Some(marker))
        }
        _ => Err(invalid("committed marker is not a regular file")),
    }
}

impl Commit {
    pub fn validate(&self) -> Result<()> {
        if !replace_stage::valid_id(&self.id) || self.parts == 0 {
            return Err(conflict("commit needs a valid id and a nonzero part count"));
        }
        Ok(())
    }

    pub(crate) fn admission(&self, tenant: &Path) -> Result<Admission> {
        self.validate()?;
        if let Some(marker) = marker(tenant)? {
            if marker.id == self.id {
                return if marker.parts == self.parts {
                    Ok(Admission::Duplicate(marker.source_seq))
                } else {
                    Err(conflict("committed id has a different part count"))
                };
            }
        }
        let root = tenant.join("replace");
        let stages = replace_stage::stage_directories(&root)?;
        if stages != [self.id.clone()] {
            return Err(conflict("commit id is not the active stage"));
        }
        let parts = replace_stage::part_numbers(&root.join(&self.id))?;
        if parts.len() as u64 != self.parts
            || parts.iter().enumerate().any(|(i, part)| *part != i as u64)
        {
            return Err(conflict(
                "commit part count does not match the complete stage",
            ));
        }
        for part in parts {
            self.read_part(tenant, part)?;
        }
        Ok(Admission::Append)
    }

    pub(crate) fn read_part(&self, tenant: &Path, number: u64) -> Result<replace_stage::Stage> {
        self.validate()?;
        if !replace_stage::checked_directory(&tenant.join("replace"))? {
            return Err(invalid("replacement root missing"));
        }
        let folder = tenant.join("replace").join(&self.id);
        if !replace_stage::checked_directory(&folder)? {
            return Err(invalid("replacement part directory missing"));
        }
        let file = folder.join(number.to_string());
        let meta = std::fs::symlink_metadata(&file)?;
        if !meta.is_file() || meta.file_type().is_symlink() {
            return Err(invalid("replacement part is not a regular file"));
        }
        let part: Part = serde_json::from_slice(&std::fs::read(file)?)?;
        if part.source_seq == 0 || part.payload.id != self.id || part.payload.part != number {
            return Err(invalid("replacement part coordinates differ"));
        }
        part.payload.validate()?;
        Ok(part.payload)
    }

    pub(crate) fn write_marker(&self, tenant: &Path, sequence: u64) -> Result<()> {
        if sequence == 0 {
            return Err(invalid("commit has no row sequence"));
        }
        if !replace_stage::checked_directory(&tenant.join("replace"))? {
            return Err(invalid("replacement root missing"));
        }
        crate::index::atomic_write_file(
            &tenant.join("replace/committed"),
            &serde_json::to_vec(&Marker {
                id: self.id.clone(),
                parts: self.parts,
                source_seq: sequence,
            })?,
        )?;
        Ok(())
    }
}

/// Only a watermark covering the committed marker permits part deletion. A newer
/// stage belongs to another id and survives cleanup of the previous commit.
pub(crate) fn cleanup(tenant: &Path, committed: u64) -> Result<()> {
    if let Some(marker) = marker(tenant)? {
        if marker.source_seq <= committed {
            let folder = tenant.join("replace").join(&marker.id);
            if replace_stage::checked_directory(&folder)? {
                std::fs::remove_dir_all(folder)?;
                crate::index::utils::sync_directory(&tenant.join("replace"))?;
            }
        }
    }
    Ok(())
}

#[cfg(any(test, feature = "fault-injection"))]
pub(crate) fn checkpoint(sequence: u64, phase: &str) -> Result<()> {
    let Some(path) = std::env::var_os("FLAPJACK_HA_TEST_REPLACE_COMMIT_GATE") else {
        return Ok(());
    };
    let path = std::path::PathBuf::from(path);
    if !path.with_extension("armed").exists() {
        return Ok(());
    }
    std::fs::write(
        path.with_extension(format!("{phase}.seen")),
        sequence.to_string(),
    )?;
    if std::env::var("FLAPJACK_HA_TEST_REPLACE_COMMIT_PHASE").as_deref() != Ok(phase) {
        return Ok(());
    }
    std::fs::write(path.with_extension("reached"), sequence.to_string())?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while !path.with_extension("release").exists() {
        if std::time::Instant::now() >= deadline {
            return Err(invalid("commit checkpoint was not released"));
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    if path.with_extension("panic").exists() {
        panic!("injected replacement publication panic");
    }
    if path.with_extension("refuse").exists() {
        return Err(invalid("injected replacement checkpoint refusal"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replace_commit_certificate_preserves_parts_until_watermark_and_newer_stage() {
        let temp = tempfile::tempdir().unwrap();
        let stage = replace_stage::Stage {
            id: "first".into(),
            part: 0,
            records: vec![json!({"objectID":"one"})],
            vectors: vec![None],
        };
        stage.apply_at(temp.path(), 1).unwrap();
        let commit = Commit {
            id: "first".into(),
            parts: 1,
        };
        assert_eq!(commit.admission(temp.path()).unwrap(), Admission::Append);
        assert!(Commit {
            id: "first".into(),
            parts: 2
        }
        .admission(temp.path())
        .is_err());
        commit.write_marker(temp.path(), 2).unwrap();
        assert_eq!(
            commit.admission(temp.path()).unwrap(),
            Admission::Duplicate(2)
        );
        assert!(stage.admission(temp.path()).is_err());
        cleanup(temp.path(), 1).unwrap();
        assert!(temp.path().join("replace/first/0").is_file());
        cleanup(temp.path(), 2).unwrap();
        assert!(!temp.path().join("replace/first").exists());
        let next = replace_stage::Stage {
            id: "second".into(),
            ..stage
        };
        next.apply_at(temp.path(), 3).unwrap();
        cleanup(temp.path(), 3).unwrap();
        assert!(temp.path().join("replace/second/0").is_file());
        assert_eq!(
            commit.admission(temp.path()).unwrap(),
            Admission::Duplicate(2)
        );
        assert!(Commit {
            id: "first".into(),
            parts: 2
        }
        .admission(temp.path())
        .is_err());
    }

    #[test]
    fn replace_commit_missing_part_refuses_admission_and_effect_input() {
        let temp = tempfile::tempdir().unwrap();
        let stage = replace_stage::Stage {
            id: "missing".into(),
            part: 0,
            records: vec![json!({"objectID":"one"})],
            vectors: vec![None],
        };
        stage.apply_at(temp.path(), 1).unwrap();
        let commit = Commit {
            id: "missing".into(),
            parts: 1,
        };
        std::fs::remove_file(temp.path().join("replace/missing/0")).unwrap();
        assert!(commit.admission(temp.path()).is_err());
        assert!(commit.read_part(temp.path(), 0).is_err());
        assert!(marker(temp.path()).unwrap().is_none());
    }
    #[cfg(unix)]
    #[test]
    fn replace_commit_cleanup_refuses_a_symlinked_replacement_root() {
        let temp = tempfile::tempdir().unwrap();
        let tenant = temp.path().join("tenant");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&tenant).unwrap();
        std::fs::create_dir(&outside).unwrap();
        replace_stage::Stage {
            id: "kept".into(),
            part: 0,
            records: vec![json!({"objectID":"one"})],
            vectors: vec![None],
        }
        .apply_at(&outside, 1)
        .unwrap();
        let commit = Commit {
            id: "kept".into(),
            parts: 1,
        };
        commit.write_marker(&outside, 2).unwrap();
        std::os::unix::fs::symlink(outside.join("replace"), tenant.join("replace")).unwrap();
        assert!(
            cleanup(&tenant, 2).is_err(),
            "cleanup followed a root outside its owned tenant"
        );
        assert!(outside.join("replace/kept/0").is_file());
        assert!(marker(&tenant).is_err());
        assert!(commit.read_part(&tenant, 0).is_err());
        assert!(commit.write_marker(&tenant, 3).is_err());
        assert_eq!(marker(&outside).unwrap().unwrap().source_seq, 2);
    }
}
