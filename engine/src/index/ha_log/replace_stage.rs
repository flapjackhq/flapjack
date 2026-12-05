//! One durable replacement stage per primary, owned by metadata row effects.
use crate::error::{FlapjackError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
#[cfg(any(test, feature = "fault-injection"))]
use std::path::PathBuf;

pub const MAX_RECORDS: usize = 1000;
pub const MAX_RECORDS_BYTES: usize = 1024 * 1024;
pub const CONFLICT: &str = "HA replacement conflict: ";
pub const EMBEDDING_UNAVAILABLE: &str = "HA replacement embedding unavailable: ";

pub type RecordVectors = Option<std::collections::BTreeMap<String, Vec<f32>>>;

/// Walk every live record of a local index in doc-store order. Each segment's
/// doc store is read block by block (each compressed block is decompressed
/// once), so the cost is linear in the number of records. One searcher pins a
/// point-in-time segment set for the whole walk. Returns false when the sink
/// stops early. Stored documents never hold `_vectors`: a caller that needs
/// them reads the vector index (`replace_job::SourceVectors`).
pub fn read_local_records(
    index: &crate::index::Index,
    mut sink: impl FnMut(Value) -> bool,
) -> Result<bool> {
    let searcher = index.reader().searcher();
    let schema = index.inner().schema();
    let converter = index.converter();
    for segment in searcher.segment_readers() {
        let store = segment.get_store_reader(1)?;
        for document in store.iter::<tantivy::TantivyDocument>(segment.alive_bitset()) {
            let document = converter.from_tantivy(document?, &schema, String::new())?;
            if !sink(document.to_json()) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stage {
    pub id: String,
    pub part: u64,
    pub records: Vec<Value>,
    /// Aligned to record positions, including rejected records and duplicates.
    /// Required in the sole current row format; raw records own retry identity.
    pub vectors: Vec<RecordVectors>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    Append,
    Duplicate(u64),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Part {
    pub(super) source_seq: u64,
    pub(super) payload: Stage,
}

fn invalid(message: &str) -> FlapjackError {
    FlapjackError::InvalidQuery(format!("Invalid HA replacement stage: {message}"))
}

fn conflict(message: &str) -> FlapjackError {
    FlapjackError::InvalidQuery(format!("{CONFLICT}{message}"))
}

pub fn is_conflict(error: &FlapjackError) -> bool {
    match error {
        FlapjackError::InvalidQuery(message) => message.starts_with(CONFLICT),
        FlapjackError::Tantivy(message) => message
            .strip_prefix("Invalid query: ")
            .is_some_and(|value| value.starts_with(CONFLICT)),
        _ => false,
    }
}

pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id != "committed"
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}

pub(super) fn checked_directory(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => Ok(true),
        Ok(_) => Err(invalid("stage directory is not a real directory")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn stage_directories(root: &Path) -> Result<Vec<String>> {
    if !checked_directory(root)? {
        return Ok(Vec::new());
    }
    let mut stages = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| invalid("invalid stage name"))?;
        let kind = entry.file_type()?;
        if name.starts_with(".tmp") && kind.is_file() {
            continue;
        }
        if name == "committed" && kind.is_file() {
            continue;
        }
        if !valid_id(&name) || !kind.is_dir() || kind.is_symlink() {
            return Err(invalid("unexpected replacement entry"));
        }
        stages.push(name);
    }
    Ok(stages)
}

pub(super) fn part_numbers(path: &Path) -> Result<Vec<u64>> {
    if !checked_directory(path)? {
        return Err(invalid("stage directory missing"));
    }
    let mut parts = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| invalid("invalid part name"))?;
        let kind = entry.file_type()?;
        if name.starts_with(".tmp") && kind.is_file() {
            continue;
        }
        let part = name
            .parse::<u64>()
            .map_err(|_| invalid("invalid part name"))?;
        if name != part.to_string() || !kind.is_file() || kind.is_symlink() {
            return Err(invalid("unexpected replacement part"));
        }
        parts.push(part);
    }
    parts.sort_unstable();
    Ok(parts)
}

impl Stage {
    pub fn validate_limits(&self) -> Result<()> {
        if !valid_id(&self.id) {
            return Err(invalid(
                "id must be a safe nonempty token other than committed",
            ));
        }
        if self.records.len() > MAX_RECORDS
            || serde_json::to_vec(&self.records)?.len() > MAX_RECORDS_BYTES
        {
            return Err(invalid("part exceeds 1000 records or 1 MiB of record JSON"));
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_limits()?;
        if self.vectors.len() != self.records.len()
            || self.vectors.iter().flatten().any(|names| {
                names
                    .values()
                    .any(|v| v.is_empty() || v.iter().any(|f| !f.is_finite()))
            })
        {
            return Err(invalid("resolved vectors do not match record positions"));
        }
        for record in &self.records {
            crate::types::Document::from_json(record)?;
        }
        Ok(())
    }

    pub(crate) fn admission(&self, tenant: &Path) -> Result<Admission> {
        self.validate()?;
        if super::replace_commit::marker(tenant)?.is_some_and(|marker| marker.id == self.id) {
            return Err(conflict("stage id has already committed"));
        }
        let root = tenant.join("replace");
        let stages = stage_directories(&root)?;
        let current = stages.len() == 1 && stages[0] == self.id;
        if self.part == 0 && !current {
            return Ok(Admission::Append);
        }
        if !current {
            return Err(conflict("part zero must start a new id"));
        }
        let parts = part_numbers(&root.join(&self.id))?;
        if parts.iter().enumerate().any(|(i, part)| *part != i as u64) {
            return Err(invalid("staged parts are not contiguous"));
        }
        let next = parts.len() as u64;
        if self.part == next {
            return Ok(Admission::Append);
        }
        if next.checked_sub(1) == Some(self.part) {
            let prior: Part = serde_json::from_slice(&std::fs::read(
                root.join(&self.id).join(self.part.to_string()),
            )?)?;
            prior.payload.validate()?;
            if prior.source_seq > 0
                && prior.payload.id == self.id
                && prior.payload.part == self.part
                && prior.payload.records == self.records
            {
                return Ok(Admission::Duplicate(prior.source_seq));
            }
        }
        Err(conflict(
            "only the next part or identical last part is accepted",
        ))
    }

    /// Replay uses the written row, not the live admission rule. The append
    /// receipt owns this entire file effect and its following watermark.
    pub(crate) fn apply_at(&self, tenant: &Path, sequence: u64) -> Result<()> {
        self.validate()?;
        if sequence == 0 {
            return Err(invalid("part has no row sequence"));
        }
        let root = tenant.join("replace");
        let stages = stage_directories(&root)?;
        if !checked_directory(&root)? {
            std::fs::create_dir(&root)?;
            crate::index::utils::sync_directory(tenant)?;
        }
        let current = stages.len() == 1 && stages[0] == self.id;
        if self.part == 0 && !current {
            for prior in stages {
                std::fs::remove_dir_all(root.join(prior))?;
            }
            crate::index::utils::sync_directory(&root)?;
        } else if self.part > 0 && !current {
            return Err(invalid("replayed stage has no preceding part zero"));
        }
        let folder = root.join(&self.id);
        if !checked_directory(&folder)? {
            std::fs::create_dir(&folder)?;
            crate::index::utils::sync_directory(&root)?;
        }
        let parts = part_numbers(&folder)?;
        if (0..self.part).any(|prior| parts.binary_search(&prior).is_err()) {
            return Err(invalid("replayed stage is missing a preceding part"));
        }
        let bytes = serde_json::to_vec(&Part {
            source_seq: sequence,
            payload: self.clone(),
        })?;
        crate::index::atomic_write_file(&folder.join(self.part.to_string()), &bytes)?;
        #[cfg(any(test, feature = "fault-injection"))]
        effect_checkpoint(sequence)?;
        Ok(())
    }
}

impl super::HaLog {
    /// A retry reuses a prior row instead of attempting a fresh conditional PUT.
    /// Under the writer's journal lock there can be at most one own pending
    /// object past its cursor. Look through that exact immutable object only;
    /// a takeover, foreign object, gap or failed end check refuses the reply.
    pub async fn confirm_replacement_tail(
        &self,
        tenant: &str,
        generation: uuid::Uuid,
    ) -> Result<()> {
        self.validate_admission_generation(tenant, generation)?;
        let upload = self.index_upload(tenant)?;
        let journal = upload.journal.lock().await;
        if journal.role != super::Role::Writer
            || journal.leadership.writer_id != journal.own_writer_id
        {
            return Err(FlapjackError::WriteAckTimeout);
        }
        let mut cursor = journal.cursor.clone();
        loop {
            match upload
                .config
                .next_log_object(tenant, &journal.identity, &cursor)
                .await?
            {
                super::NextLogObject::End => {
                    return self.validate_admission_generation(tenant, generation)
                }
                super::NextLogObject::Object(bytes) => {
                    let own_pending = cursor == journal.cursor
                        && journal
                            .pending_wire
                            .as_ref()
                            .is_some_and(|wire| wire.as_bytes() == bytes.as_slice())
                        && journal.pending.as_ref().is_some_and(|object| {
                            object.record_type == "batch"
                                && object.promotion_number == journal.leadership.promotion_number
                                && object.writer_id == journal.leadership.writer_id
                        });
                    if !own_pending {
                        return Err(FlapjackError::WriteAckTimeout);
                    }
                    let (_, next) = super::LogObject::decode_stored_after(
                        &bytes,
                        tenant,
                        &journal.identity,
                        &cursor,
                    )?;
                    cursor = next;
                }
                _ => return Err(FlapjackError::WriteAckTimeout),
            }
        }
    }
}

#[cfg(any(test, feature = "fault-injection"))]
fn effect_checkpoint(sequence: u64) -> Result<()> {
    let Some(path) = std::env::var_os("FLAPJACK_HA_TEST_REPLACE_STAGE_GATE") else {
        return Ok(());
    };
    let path = PathBuf::from(path);
    if !path.with_extension("armed").exists() {
        return Ok(());
    }
    std::fs::write(path.with_extension("reached"), sequence.to_string())?;
    while !path.with_extension("release").exists() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_vectors_require_current_format_and_preserve_raw_retry_identity() {
        assert!(!super::super::metadata::is_metadata("replace_stage"));
        assert!(super::super::metadata::is_metadata("replace_stage_vectors"));
        assert!(serde_json::from_value::<Stage>(serde_json::json!({
            "id":"current", "part":0, "records":[{"objectID":"one"}]
        }))
        .is_err());
        let root = tempfile::tempdir().unwrap();
        let retry = stage("current", 0);
        let mut resolved = retry.clone();
        resolved.vectors[0] = Some(std::collections::BTreeMap::from([(
            "default".into(),
            vec![1., 0., 0.],
        )]));
        resolved.apply_at(root.path(), 7).unwrap();
        assert_eq!(
            retry.admission(root.path()).unwrap(),
            Admission::Duplicate(7)
        );
        resolved.vectors.clear();
        assert!(resolved.validate().is_err());
        resolved
            .vectors
            .push(Some(std::collections::BTreeMap::from([(
                "default".into(),
                vec![f32::NAN],
            )])));
        assert!(resolved.validate().is_err());
    }

    fn stage(id: &str, part: u64) -> Stage {
        Stage {
            id: id.into(),
            part,
            records: vec![serde_json::json!({"objectID": format!("row-{part}")})],
            vectors: vec![None],
        }
    }

    #[test]
    fn replace_stage_next_duplicate_gap_and_reset_are_distinct() {
        let root = tempfile::tempdir().unwrap();
        let first = stage("one", 0);
        assert_eq!(first.admission(root.path()).unwrap(), Admission::Append);
        first.apply_at(root.path(), 7).unwrap();
        assert_eq!(
            first.admission(root.path()).unwrap(),
            Admission::Duplicate(7)
        );
        assert!(is_conflict(
            &stage("one", 2).admission(root.path()).unwrap_err()
        ));
        let mut changed = first.clone();
        changed.records[0]["objectID"] = "different".into();
        assert!(is_conflict(&changed.admission(root.path()).unwrap_err()));
        stage("one", 1).apply_at(root.path(), 8).unwrap();
        assert!(is_conflict(&first.admission(root.path()).unwrap_err()));
        let next = stage("two", 0);
        next.apply_at(root.path(), 9).unwrap();
        assert!(!root.path().join("replace/one").exists());
        assert_eq!(
            next.admission(root.path()).unwrap(),
            Admission::Duplicate(9)
        );
    }

    #[test]
    fn replace_stage_replay_preserves_later_parts_and_rewrites_identical_bytes() {
        let root = tempfile::tempdir().unwrap();
        stage("one", 0).apply_at(root.path(), 7).unwrap();
        stage("one", 1).apply_at(root.path(), 8).unwrap();
        let bytes = std::fs::read(root.path().join("replace/one/0")).unwrap();
        stage("one", 0).apply_at(root.path(), 7).unwrap();
        assert_eq!(
            std::fs::read(root.path().join("replace/one/0")).unwrap(),
            bytes
        );
        assert_eq!(
            stage("one", 1).admission(root.path()).unwrap(),
            Admission::Duplicate(8)
        );
        std::fs::remove_file(root.path().join("replace/one/0")).unwrap();
        assert!(stage("one", 2).apply_at(root.path(), 9).is_err());
    }

    #[test]
    fn replace_stage_bounds_paths_and_empty_replacement() {
        let root = tempfile::tempdir().unwrap();
        for id in ["", "..", "a/b", "committed", ".tmp-stage"] {
            assert!(stage(id, 0).admission(root.path()).is_err());
        }
        let mut value = stage("valid", 0);
        value.records = vec![serde_json::json!({"objectID":"x"}); 1001];
        assert!(value.validate().is_err());
        value.records =
            vec![serde_json::json!({"objectID":"x","body":"x".repeat(MAX_RECORDS_BYTES)})];
        assert!(value.validate().is_err());
        value.records.clear();
        value.vectors.clear();
        value.apply_at(root.path(), 1).unwrap();
        assert_eq!(
            value.admission(root.path()).unwrap(),
            Admission::Duplicate(1)
        );
    }
}
