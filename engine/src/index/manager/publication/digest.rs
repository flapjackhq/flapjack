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

/// Compute the canonical publication digest for a tenant tree.
pub fn canonical_tenant_tree_digest(
    root: &Path,
    inventory: &TantivyManagedInventory,
) -> Result<ContentDigest> {
    digest_tree(root, inventory, || {})
}

/// Test seam: runs `after_listing` once every path is listed and sorted, before
/// any file byte is read, so a test can change the tree in that window.
#[cfg(test)]
pub(super) fn canonical_tenant_tree_digest_after_listing(
    root: &Path,
    inventory: &TantivyManagedInventory,
    after_listing: impl FnOnce(),
) -> Result<ContentDigest> {
    digest_tree(root, inventory, after_listing)
}

fn digest_tree(
    root: &Path,
    inventory: &TantivyManagedInventory,
    after_listing: impl FnOnce(),
) -> Result<ContentDigest> {
    // Every path is listed, validated and sorted before any content is read.
    let mut records = Vec::new();
    collect_tree_records(root, root, inventory, &mut records)?;
    records.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    after_listing();

    // Framing per entry (unchanged): len-prefixed path, entry type byte, then
    // len-prefixed content. Directories have empty content.
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; DIGEST_READ_BUFFER_BYTES];
    for record in records {
        write_len_prefixed(&mut hasher, record.relative_path.as_bytes());
        hasher.update([record.entry_type]);
        match &record.file {
            Some(file) => hash_file_len_prefixed(&mut hasher, file, &mut buffer)?,
            None => write_len_prefixed(&mut hasher, &[]),
        }
    }
    ContentDigest::new(format!("sha256:{:x}", hasher.finalize()))
}

struct DigestRecord {
    relative_path: String,
    entry_type: u8,
    /// A regular file whose bytes are hashed; `None` for directories.
    file: Option<ListedFile>,
}

struct ListedFile {
    path: PathBuf,
    /// Size seen when the tree was listed. It is written into the framing before
    /// the bytes, so the bytes read afterwards must add up to exactly this.
    len: u64,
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
                file: None,
            });
            collect_tree_records(root, &path, inventory, records)?;
        } else if metadata.is_file() {
            classify_tenant_relative_path(&relative, inventory)?;
            records.push(DigestRecord {
                relative_path: path_to_digest_key(&relative)?,
                entry_type: b'f',
                file: Some(ListedFile {
                    path,
                    len: metadata.len(),
                }),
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
