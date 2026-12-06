//! Stub summary for engine/src/index/manager/publication/digest.rs.
use super::{
    classify_tenant_relative_path, invalid_publication, ContentDigest, Result,
    TantivyManagedInventory,
};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

/// Size of the one read buffer reused for every file in a tree. File bytes go
/// to the hasher as they are read, so hashing holds this much plus one path per
/// entry, never memory proportional to a file or to the tree (indexes reach GBs).
const DIGEST_READ_BUFFER_BYTES: usize = 64 * 1024;

/// Which tree digest a publication journal's digests were computed with.
///
/// Rollback rule: a journal records V2 only through its optional
/// `digest_version` field; a journal without it (every journal written before
/// V2) is checked with V1, so the journal schema stays 2. A binary that does
/// not know a journal's version cannot prove its trees: this one quarantines
/// and removes nothing (an older binary ignores the field and leaves such an
/// index unavailable), hence V2 is written only after a release that reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeDigestVersion {
    /// Every file contributes its full content.
    V1,
    /// Top-level Tantivy segment files contribute name and length only; every
    /// other file (oplog, version store, vectors, settings, ...) its content.
    V2,
}

impl TreeDigestVersion {
    /// The version every new publication journal is written with: the one
    /// switch for writing V2. It stays V1 until the release that reads V2 is
    /// the retained rollback target everywhere; a binary without V2 support
    /// cannot prove a V2 digest and would leave crash-state indexes unavailable.
    pub const WRITTEN: Self = Self::V1;
    const V2_JOURNAL_VALUE: u32 = 2;

    /// Value of the journal's `digest_version` field; V1 is the field's absence.
    pub fn journal_value(self) -> Option<u32> {
        match self {
            Self::V1 => None,
            Self::V2 => Some(Self::V2_JOURNAL_VALUE),
        }
    }

    /// `None` for a version this binary does not know (written by a newer one):
    /// no tree can then be proven to match that journal's digests.
    pub fn from_journal_value(value: Option<u32>) -> Option<Self> {
        match value {
            None => Some(Self::V1),
            Some(Self::V2_JOURNAL_VALUE) => Some(Self::V2),
            Some(_) => None,
        }
    }
}

/// Compute the V1 canonical publication digest for a tenant tree.
pub fn canonical_tenant_tree_digest(
    root: &Path,
    inventory: &TantivyManagedInventory,
) -> Result<ContentDigest> {
    tenant_tree_digest(root, inventory, TreeDigestVersion::V1)
}

/// Compute the canonical publication digest of `version` for a tenant tree.
pub fn tenant_tree_digest(
    root: &Path,
    inventory: &TantivyManagedInventory,
    version: TreeDigestVersion,
) -> Result<ContentDigest> {
    digest_tree(root, inventory, version, || {})
}

/// Test seam: runs `after_listing` once every path is listed and sorted, before
/// any file byte is read, so a test can change the tree in that window.
#[cfg(test)]
pub(super) fn canonical_tenant_tree_digest_after_listing(
    root: &Path,
    inventory: &TantivyManagedInventory,
    after_listing: impl FnOnce(),
) -> Result<ContentDigest> {
    digest_tree(root, inventory, TreeDigestVersion::V1, after_listing)
}

fn digest_tree(
    root: &Path,
    inventory: &TantivyManagedInventory,
    version: TreeDigestVersion,
    after_listing: impl FnOnce(),
) -> Result<ContentDigest> {
    // Every path is listed, validated and sorted before any content is read.
    let mut records = Vec::new();
    collect_tree_records(root, root, inventory, version, &mut records)?;
    records.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    after_listing();

    // Framing per entry: len-prefixed path, entry type byte, then the content.
    // Directories (`d`) and files (`f`) carry len-prefixed content, empty for a
    // directory. A V2 segment file (`s`) carries only its u64 length. V1 never
    // emits `s`, so a tree holding a segment never has equal V1 and V2 digests.
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; DIGEST_READ_BUFFER_BYTES];
    for record in records {
        write_len_prefixed(&mut hasher, record.relative_path.as_bytes());
        hasher.update([record.entry_type]);
        match &record.content {
            RecordContent::Directory => write_len_prefixed(&mut hasher, &[]),
            RecordContent::Streamed(file) => {
                hash_file_len_prefixed(&mut hasher, file, &mut buffer)?
            }
            RecordContent::LengthOnly(len) => hasher.update(len.to_be_bytes()),
        }
    }
    ContentDigest::new(format!("sha256:{:x}", hasher.finalize()))
}

struct DigestRecord {
    relative_path: String,
    entry_type: u8,
    content: RecordContent,
}

enum RecordContent {
    Directory,
    /// A regular file whose bytes are hashed.
    Streamed(ListedFile),
    /// A V2 top-level segment file: identified by name and this length.
    LengthOnly(u64),
}

struct ListedFile {
    path: PathBuf,
    /// Size seen when the tree was listed. It is written into the framing before
    /// the bytes, so the bytes read afterwards must add up to exactly this.
    len: u64,
}

fn is_v2_length_only_file(version: TreeDigestVersion, relative: &Path) -> bool {
    version == TreeDigestVersion::V2
        && relative.components().count() == 1
        && relative
            .to_str()
            .is_some_and(crate::index::utils::is_tantivy_segment_file_name)
}

/// Feed the listed length (`u64` big-endian) then the file's bytes through
/// `buffer`. A file that grew or shrank after listing fails the digest instead
/// of yielding a value for bytes that do not match their framed length.
fn hash_file_len_prefixed(hasher: &mut Sha256, file: &ListedFile, buffer: &mut [u8]) -> Result<()> {
    hasher.update(file.len.to_be_bytes());
    let mut reader = fs::File::open(&file.path)?;
    let mut hashed: u64 = 0;
    loop {
        let read = match reader.read(buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        hasher.update(&buffer[..read]);
        hashed += read as u64;
    }
    if hashed != file.len {
        return Err(invalid_publication(format!(
            "publication artifact '{}' changed size while being digested (listed {} bytes, read {hashed})",
            file.path.display(),
            file.len
        )));
    }
    Ok(())
}

/// TODO: Document collect_tree_records.
fn collect_tree_records(
    root: &Path,
    current: &Path,
    inventory: &TantivyManagedInventory,
    version: TreeDigestVersion,
    records: &mut Vec<DigestRecord>,
) -> Result<()> {
    if !current.exists() {
        return Err(invalid_publication(format!(
            "digest root '{}' does not exist",
            current.display()
        )));
    }
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        if crate::index::utils::is_temporary_entry(&path) {
            continue;
        }
        let relative = normalize_digest_relative_path(root, &path)?;
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            return Err(invalid_publication(format!(
                "refusing symlink publication artifact '{}'",
                relative.display()
            )));
        }
        if metadata.is_dir() {
            validate_directory_artifact(&relative, inventory)?;
            records.push(DigestRecord {
                relative_path: path_to_digest_key(&relative)?,
                entry_type: b'd',
                content: RecordContent::Directory,
            });
            collect_tree_records(root, &path, inventory, version, records)?;
        } else if metadata.is_file() {
            classify_tenant_relative_path(&relative, inventory)?;
            let (entry_type, content) = if is_v2_length_only_file(version, &relative) {
                (b's', RecordContent::LengthOnly(metadata.len()))
            } else {
                let file = ListedFile {
                    path,
                    len: metadata.len(),
                };
                (b'f', RecordContent::Streamed(file))
            };
            records.push(DigestRecord {
                relative_path: path_to_digest_key(&relative)?,
                entry_type,
                content,
            });
        } else {
            return Err(invalid_publication(format!(
                "unsupported publication artifact '{}'",
                relative.display()
            )));
        }
    }
    Ok(())
}

fn validate_directory_artifact(relative: &Path, inventory: &TantivyManagedInventory) -> Result<()> {
    if inventory.has_descendant(relative)
        || classify_tenant_relative_path(relative, inventory).is_ok()
    {
        return Ok(());
    }
    Err(super::unknown_artifact(relative))
}

fn normalize_digest_relative_path(root: &Path, path: &Path) -> Result<PathBuf> {
    let relative = path.strip_prefix(root).map_err(|_| {
        invalid_publication(format!(
            "publication artifact '{}' escaped digest root '{}'",
            path.display(),
            root.display()
        ))
    })?;
    super::validate_relative_path("publication digest path", relative)?;
    Ok(relative.to_path_buf())
}

fn path_to_digest_key(path: &Path) -> Result<String> {
    path.to_str()
        .map(|value| value.replace('\\', "/"))
        .ok_or_else(|| invalid_publication("publication digest path is not UTF-8"))
}

fn write_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}
