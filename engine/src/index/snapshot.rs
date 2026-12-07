//! Stub summary for snapshot.rs.
use crate::error::{FlapjackError, Result};
use crate::index::utils::copy_dir_recursive;
use aes_gcm_siv::aead::{Aead, KeyInit, Payload};
use aes_gcm_siv::{Aes256GcmSiv, Nonce};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use rand::RngCore;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path};
use tar::{Archive, Builder};

mod ha_copy;
mod ha_stage;
#[cfg(feature = "s3-snapshots")]
mod ha_tasks;
#[cfg(feature = "s3-snapshots")]
pub(crate) use ha_copy::gate_for as ha_copy_gate;
#[cfg(any(test, feature = "test-support", feature = "fault-injection"))]
pub use ha_copy::ha_snapshot_checkpoint_for_test;
#[cfg(any(test, feature = "test-support", feature = "fault-injection"))]
pub use ha_copy::set_ha_copy_hook_for_test;
pub use ha_copy::with_ha_snapshot_copy;
pub(crate) use ha_stage::stage_ha_commit;
pub use ha_stage::{stage_ha_snapshot, HaSnapshotStage, SnapshotStageStats};

const SNAPSHOT_KEY_FILE_ENV: &str = "FLAPJACK_SNAPSHOT_KEY_FILE";

// These constants define an on-disk/on-wire format and are not free to change.
const SNAPSHOT_ENCRYPTION_MAGIC: &[u8; 8] = b"FJSNAPE1";
const SNAPSHOT_ENCRYPTION_VERSION: u8 = 1;
const SNAPSHOT_ENCRYPTION_NONCE_LEN: usize = 12;
const SNAPSHOT_ENCRYPTION_HEADER_LEN: usize = 21;

/// TODO: Document reject_invalid_snapshot_entry_path.
fn reject_invalid_snapshot_entry_path(entry_path: &Path) -> Result<()> {
    if entry_path.is_absolute() {
        return Err(crate::error::FlapjackError::InvalidDocument(format!(
            "snapshot entry path must be relative: {}",
            entry_path.display()
        )));
    }

    for component in entry_path.components() {
        if matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(crate::error::FlapjackError::InvalidDocument(format!(
                "snapshot entry path escapes destination: {}",
                entry_path.display()
            )));
        }
    }

    Ok(())
}

/// TODO: Document validate_archive_entries.
fn validate_snapshot_entry(entry_path: &Path, entry_type: tar::EntryType) -> Result<()> {
    reject_invalid_snapshot_entry_path(entry_path)?;
    let root = entry_path
        .components()
        .find_map(|component| match component {
            std::path::Component::Normal(name) => Some(name),
            _ => None,
        });
    if root.is_some_and(|name| {
        [
            crate::dictionaries::persistence::DICTIONARIES_DIR,
            crate::dictionaries::persistence::APPLICATIONS_DIR,
            crate::personalization::profile::PERSONALIZATION_DIR,
        ]
        .iter()
        .any(|reserved| name == *reserved)
    }) {
        return Err(FlapjackError::InvalidDocument(format!(
            "index snapshot contains unsupported application/server storage: {}",
            entry_path.display()
        )));
    }

    // Links can pivot writes outside the destination tree at extraction time.
    // Reject link entries so snapshot imports are fail-closed by default.
    if entry_type.is_symlink() || entry_type.is_hard_link() {
        return Err(crate::error::FlapjackError::InvalidDocument(format!(
            "snapshot archive contains unsupported link entry: {}",
            entry_path.display()
        )));
    }

    Ok(())
}

fn validate_archive_entries<R: std::io::Read>(archive: &mut Archive<R>) -> Result<()> {
    for entry_result in archive.entries()? {
        let mut entry = entry_result?;
        validate_snapshot_entry(&entry.path()?, entry.header().entry_type())?;

        // Reading only the headers can accept a tar entry whose declared payload
        // was truncated while the source index was changing underneath export.
        // Drain every payload so validation proves that the bytes import will
        // consume are actually present, not merely that their paths are safe.
        std::io::copy(&mut entry, &mut std::io::sink())?;
    }

    Ok(())
}

fn validate_snapshot_bytes(data: &[u8]) -> Result<()> {
    let decoder = GzDecoder::new(data);
    let mut archive = Archive::new(decoder);
    validate_archive_entries(&mut archive)
}

fn stage_snapshot_tree(index_path: &Path) -> Result<tempfile::TempDir> {
    let staged = tempfile::tempdir()?;
    if std::env::var("FLAPJACK_HA_S3_LOG").as_deref() == Ok("1") {
        with_ha_snapshot_copy(index_path, || copy_dir_recursive(index_path, staged.path()))?;
    } else {
        copy_dir_recursive(index_path, staged.path())?;
    }
    Ok(staged)
}

fn build_plaintext_snapshot_bytes(index_path: &Path) -> Result<Vec<u8>> {
    let staged = stage_snapshot_tree(index_path)?;
    let mut buffer = Vec::new();
    {
        let encoder = GzEncoder::new(&mut buffer, Compression::fast());
        let mut archive = Builder::new(encoder);
        archive.append_dir_all(".", staged.path())?;
        let encoder = archive.into_inner()?;
        encoder.finish()?;
    }
    // A live Tantivy directory can churn while tar walks it. Never publish
    // generated bytes until a complete decode has consumed every entry. HTTP
    // callers can then retry the resulting transient I/O error instead of
    // returning a snapshot that fails later at import_extract.
    validate_snapshot_bytes(&buffer)?;
    Ok(buffer)
}

fn snapshot_key_file_error(message: impl Into<String>) -> FlapjackError {
    FlapjackError::Config(format!(
        "{SNAPSHOT_KEY_FILE_ENV} key file: {}",
        message.into()
    ))
}

fn parse_snapshot_key(file_bytes: &[u8]) -> Result<[u8; 32]> {
    let key_bytes = match file_bytes.len() {
        32 | 64 => file_bytes,
        33 | 65 if file_bytes.ends_with(b"\n") => &file_bytes[..file_bytes.len() - 1],
        _ => {
            return Err(snapshot_key_file_error(
                "expected exactly 64 hex characters or 32 raw bytes, with at most one trailing newline",
            ));
        }
    };

    let mut key = [0u8; 32];
    match key_bytes.len() {
        32 => key.copy_from_slice(key_bytes),
        64 => {
            let decoded = hex::decode(key_bytes).map_err(|_| {
                snapshot_key_file_error(
                    "expected exactly 64 hex characters or 32 raw bytes, with at most one trailing newline",
                )
            })?;
            key.copy_from_slice(&decoded);
        }
        _ => unreachable!("snapshot key length was validated above"),
    }
    Ok(key)
}

fn resolve_snapshot_key_file() -> Result<Option<[u8; 32]>> {
    let Some(key_path) = std::env::var_os(SNAPSHOT_KEY_FILE_ENV) else {
        return Ok(None);
    };
    let key_path = Path::new(&key_path);
    let key_file = File::open(key_path).map_err(|error| {
        snapshot_key_file_error(format!("could not open {}: {error}", key_path.display()))
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode = key_file
            .metadata()
            .map_err(|error| snapshot_key_file_error(format!("could not inspect mode: {error}")))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            tracing::warn!(
                path = %key_path.display(),
                mode = format_args!("{:#o}", mode & 0o777),
                "snapshot encryption key file is accessible by group or other users"
            );
        }
    }

    let mut file_bytes = Vec::with_capacity(66);
    key_file
        .take(66)
        .read_to_end(&mut file_bytes)
        .map_err(|error| snapshot_key_file_error(format!("could not be read: {error}")))?;
    parse_snapshot_key(&file_bytes).map(Some)
}

fn encrypt_snapshot_bytes(plaintext: &[u8], key: &[u8; 32]) -> Result<Vec<u8>> {
    let cipher = Aes256GcmSiv::new_from_slice(key)
        .map_err(|error| FlapjackError::Config(format!("invalid snapshot key: {error}")))?;
    let mut nonce_bytes = [0u8; SNAPSHOT_ENCRYPTION_NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce_bytes);

    let mut envelope = Vec::with_capacity(SNAPSHOT_ENCRYPTION_HEADER_LEN);
    envelope.extend_from_slice(SNAPSHOT_ENCRYPTION_MAGIC);
    envelope.push(SNAPSHOT_ENCRYPTION_VERSION);
    envelope.extend_from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: plaintext,
                aad: &envelope,
            },
        )
        .map_err(|error| {
            FlapjackError::Config(format!("snapshot AEAD encryption failed: {error}"))
        })?;
    envelope.extend_from_slice(&ciphertext);
    Ok(envelope)
}

fn decrypt_snapshot_bytes(envelope: &[u8], key: &[u8; 32]) -> Result<Vec<u8>> {
    if envelope.len() < SNAPSHOT_ENCRYPTION_HEADER_LEN {
        return Err(FlapjackError::Config(
            "encrypted snapshot envelope is truncated".to_string(),
        ));
    }
    let version = envelope[SNAPSHOT_ENCRYPTION_MAGIC.len()];
    if version != SNAPSHOT_ENCRYPTION_VERSION {
        return Err(FlapjackError::Config(format!(
            "unsupported snapshot encryption version {version}"
        )));
    }

    let cipher = Aes256GcmSiv::new_from_slice(key)
        .map_err(|error| FlapjackError::Config(format!("invalid snapshot key: {error}")))?;
    let nonce_start = SNAPSHOT_ENCRYPTION_MAGIC.len() + 1;
    let nonce_end = nonce_start + SNAPSHOT_ENCRYPTION_NONCE_LEN;
    cipher
        .decrypt(
            Nonce::from_slice(&envelope[nonce_start..nonce_end]),
            Payload {
                msg: &envelope[SNAPSHOT_ENCRYPTION_HEADER_LEN..],
                aad: &envelope[..SNAPSHOT_ENCRYPTION_HEADER_LEN],
            },
        )
        .map_err(|error| {
            FlapjackError::Config(format!(
                "snapshot AEAD authentication/decryption failed: {error}"
            ))
        })
}

pub fn export_to_bytes(index_path: &Path) -> Result<Vec<u8>> {
    // Keep this production-call signature stable while configuration stays file-backed.
    let key = resolve_snapshot_key_file()?;
    export_to_bytes_with_key(index_path, key.as_ref())
}

pub fn export_to_bytes_with_key(index_path: &Path, key: Option<&[u8; 32]>) -> Result<Vec<u8>> {
    let plaintext = build_plaintext_snapshot_bytes(index_path)?;
    match key {
        None => Ok(plaintext),
        Some(key) => encrypt_snapshot_bytes(&plaintext, key),
    }
}

pub fn import_from_bytes(data: &[u8], dest_dir: &Path) -> Result<()> {
    // Keep this production-call signature stable while configuration stays file-backed.
    let key = resolve_snapshot_key_file()?;
    import_from_bytes_with_key(data, dest_dir, key.as_ref())
}

pub fn import_from_bytes_with_key(
    data: &[u8],
    dest_dir: &Path,
    key: Option<&[u8; 32]>,
) -> Result<()> {
    let decrypted;
    let plaintext = if data.starts_with(SNAPSHOT_ENCRYPTION_MAGIC) {
        let key = key.ok_or_else(|| {
            snapshot_key_file_error("is required to import an encrypted snapshot")
        })?;
        // Decrypt first because validate_snapshot_bytes is the SD-008 traversal guard
        // and must inspect attacker-controlled plaintext before archive extraction.
        decrypted = decrypt_snapshot_bytes(data, key)?;
        decrypted.as_slice()
    } else {
        data
    };

    std::fs::create_dir_all(dest_dir)?;
    validate_snapshot_bytes(plaintext)?;

    let decoder = GzDecoder::new(plaintext);
    let mut archive = Archive::new(decoder);
    archive.unpack(dest_dir)?;

    Ok(())
}

/// Reject the unsupported whole-message envelope before HA startup does I/O.
pub fn validate_ha_encryption_config() -> Result<()> {
    if std::env::var_os(SNAPSHOT_KEY_FILE_ENV).is_some() {
        return Err(FlapjackError::InvalidDocument("HA streaming does not support the FJSNAPE1 whole-message encrypted envelope; a chunk-authenticated format is required".into()));
    }
    Ok(())
}

/// Called once at startup, before restore or upload workers can own these names.
/// Only tempfile's exact HA prefixes plus its six-character random suffix match.
/// Never traverse a symlink or remove arbitrary similarly named user files.
pub fn cleanup_ha_work_files(volume: &Path) -> Result<Vec<(String, FlapjackError)>> {
    #[cfg(feature = "vector-search")]
    let mut index_errors = Vec::new();
    #[cfg(not(feature = "vector-search"))]
    let index_errors = Vec::new();
    for entry in std::fs::read_dir(volume)? {
        let entry = entry?;
        #[cfg(feature = "vector-search")]
        if entry.file_type()?.is_dir() {
            if let Err(error) = crate::vector::index::VectorIndex::cleanup_abandoned_saves(
                &entry.path().join("vectors"),
            ) {
                index_errors.push((
                    entry.file_name().to_string_lossy().into_owned(),
                    error.into(),
                ));
            }
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let owned = [
            ".tmp-ha-export-tree-",
            ".tmp-ha-export-",
            ".tmp-ha-download-",
            ".tmp-ha-verify-",
            ".tmp-ha-restore-",
        ]
        .iter()
        .any(|prefix| {
            name.strip_prefix(prefix).is_some_and(|suffix| {
                suffix.len() == 6 && suffix.bytes().all(|c| c.is_ascii_alphanumeric())
            })
        });
        if !owned {
            continue;
        }
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    File::open(volume)?.sync_all()?;
    Ok(index_errors)
}

/// HA-only disk-backed snapshot. The existing whole-message AEAD format cannot
/// use this bounded-memory API; never silently export plaintext with a key set.
pub fn export_ha_to_file(index_path: &Path) -> Result<tempfile::NamedTempFile> {
    stage_ha_snapshot(index_path)?.archive()
}

fn archive_ha_staged_tree(staged: &Path, volume: &Path) -> Result<tempfile::NamedTempFile> {
    let mut output = tempfile::Builder::new()
        .prefix(".tmp-ha-export-")
        .tempfile_in(volume)?;
    let encoder = GzEncoder::new(
        std::io::BufWriter::new(output.as_file_mut()),
        Compression::fast(),
    );
    let mut archive = Builder::new(encoder);
    archive.append_dir_all(".", staged)?;
    let mut writer = archive.into_inner()?.finish()?;
    std::io::Write::flush(&mut writer)?;
    drop(writer);
    output.as_file().sync_all()?;
    let mut archive = Archive::new(GzDecoder::new(std::io::BufReader::new(File::open(
        output.path(),
    )?)));
    validate_archive_entries(&mut archive)?;
    #[cfg(any(test, feature = "test-support", feature = "fault-injection"))]
    ha_snapshot_checkpoint_for_test("ARCHIVE")?;
    Ok(output)
}

/// Validate and extract in one compressed-input pass, publishing only a fully
/// checked staged tree without buffering the archive or plaintext in memory.
pub fn import_ha_from_file(source: &Path, destination: &Path) -> Result<()> {
    import_ha_from_reader(File::open(source)?, destination)
}

fn import_ha_from_reader<R: Read>(source: R, destination: &Path) -> Result<()> {
    use std::io::BufRead;
    let mut source = std::io::BufReader::new(source);
    if source.fill_buf()?.starts_with(SNAPSHOT_ENCRYPTION_MAGIC) {
        return Err(FlapjackError::InvalidDocument("HA streaming cannot read the FJSNAPE1 whole-message encrypted envelope; a chunk-authenticated format is required".into()));
    }
    let parent = destination
        .parent()
        .ok_or_else(|| FlapjackError::Io("restore destination has no parent".into()))?;
    std::fs::create_dir_all(parent)?;
    if destination.exists() && std::fs::read_dir(destination)?.next().is_some() {
        return Err(FlapjackError::Io("restore destination is not empty".into()));
    }
    let staged = tempfile::Builder::new()
        .prefix(".tmp-ha-restore-")
        .tempdir_in(parent)?;
    let mut archive = Archive::new(GzDecoder::new(source));
    let mut directories = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        validate_snapshot_entry(&entry.path()?, entry.header().entry_type())?;
        if entry.header().entry_type().is_dir() {
            // Match tar::Archive::unpack: defer restrictive directory metadata
            // until all children exist, deepest directories first.
            std::io::copy(&mut entry, &mut std::io::sink())?;
            directories.push(entry);
        } else if !entry.unpack_in(staged.path())? {
            return Err(FlapjackError::InvalidDocument(
                "snapshot entry escaped restore staging".into(),
            ));
        }
    }
    directories.sort_by(|a, b| b.path_bytes().cmp(&a.path_bytes()));
    for mut directory in directories {
        if !directory.unpack_in(staged.path())? {
            return Err(FlapjackError::InvalidDocument(
                "snapshot directory escaped restore staging".into(),
            ));
        }
    }
    // Tar stops at its end marker. Finish the gzip stream as well so a missing
    // trailer or checksum failure cannot publish a partially validated tree.
    let mut decoder = archive.into_inner();
    std::io::copy(&mut decoder, &mut std::io::sink())?;
    // Consume any buffered compressed remainder once; the HTTP caller has
    // already checked the digest over the complete downloaded object.
    std::io::copy(&mut decoder.into_inner(), &mut std::io::sink())?;
    #[cfg(feature = "s3-snapshots")]
    ha_tasks::install(staged.path())?;
    sync_ha_tree(staged.path())?;
    if destination.exists() {
        std::fs::remove_dir(destination)?;
    }
    std::fs::rename(staged.path(), destination)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

/// Sync the staged generation before publication, including the version DB and
/// directory entries. The caller must already have stopped its writers.
pub fn sync_ha_tree(path: &Path) -> Result<()> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_ha_tree(&entry.path())?;
        } else {
            File::open(entry.path())?.sync_all()?;
        }
    }
    File::open(path)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::version_store::{VersionRecord, VersionStore};
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn slice4_a7_bad_gzip_trailer_never_installs_a_partial_tree() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("control"), b"validated payload").unwrap();
        let archive = export_ha_to_file(&source).unwrap();
        let mut bytes = fs::read(archive.path()).unwrap();
        let crc = bytes.len() - 8;
        bytes[crc] ^= 1;
        fs::write(archive.path(), bytes).unwrap();
        let destination = root.path().join("restored");
        assert!(import_ha_from_file(archive.path(), &destination).is_err());
        assert!(!destination.exists());
        assert!(!fs::read_dir(root.path()).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".tmp-ha-restore-")));
    }

    #[test]
    fn slice4_a7_restore_publishes_into_empty_destination_only() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("control"), b"new").unwrap();
        let archive = export_ha_to_file(&source).unwrap();
        let destination = root.path().join("restored");
        fs::create_dir(&destination).unwrap();
        import_ha_from_file(archive.path(), &destination).unwrap();
        assert_eq!(fs::read(destination.join("control")).unwrap(), b"new");
        fs::write(destination.join("control"), b"existing").unwrap();
        assert!(import_ha_from_file(archive.path(), &destination).is_err());
        assert_eq!(fs::read(destination.join("control")).unwrap(), b"existing");
    }

    #[cfg(unix)]
    #[test]
    fn slice4_a7_restore_defers_read_only_directory_permissions() {
        let mut tar = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        let mut directory = tar::Header::new_gnu();
        directory.set_entry_type(tar::EntryType::Directory);
        directory.set_mode(0o555);
        directory.set_size(0);
        directory.set_cksum();
        tar.append_data(&mut directory, "nested", std::io::empty())
            .unwrap();
        let payload = b"child survives restrictive parent metadata";
        let mut file = tar::Header::new_gnu();
        file.set_mode(0o600);
        file.set_size(payload.len() as u64);
        file.set_cksum();
        tar.append_data(&mut file, "nested/control", payload.as_slice())
            .unwrap();
        let archive = tar.into_inner().unwrap().finish().unwrap();
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("restored");
        import_ha_from_reader(std::io::Cursor::new(archive), &destination).unwrap();
        assert_eq!(
            fs::read(destination.join("nested/control")).unwrap(),
            payload
        );
        // Restore fixture ownership so TempDir can remove its read-only tree.
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            destination.join("nested"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn slice4_a7_extraction_consumes_compressed_source_once() {
        use std::cell::Cell;
        use std::io::{Cursor, Seek, SeekFrom};
        struct Counted<'a> {
            inner: Cursor<&'a [u8]>,
            bytes: &'a Cell<usize>,
        }
        impl Read for Counted<'_> {
            fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
                let count = self.inner.read(output)?;
                self.bytes.set(self.bytes.get() + count);
                Ok(count)
            }
        }
        impl Seek for Counted<'_> {
            fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
                self.inner.seek(position)
            }
        }
        let payload = b"one compressed input pass".repeat(4096);
        let mut tar = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        let mut header = tar::Header::new_gnu();
        header.set_size(payload.len() as u64);
        header.set_mode(0o600);
        header.set_cksum();
        tar.append_data(&mut header, "control", payload.as_slice())
            .unwrap();
        let archive = tar.into_inner().unwrap().finish().unwrap();
        let bytes = Cell::new(0);
        let source = Counted {
            inner: Cursor::new(archive.as_slice()),
            bytes: &bytes,
        };
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("restored");
        import_ha_from_reader(source, &destination).unwrap();
        assert_eq!(std::fs::read(destination.join("control")).unwrap(), payload);
        assert_eq!(
            bytes.get(),
            archive.len(),
            "HA extraction consumed its compressed source more than once"
        );
    }

    #[test]
    fn revision_file_snapshot_roundtrip_uses_data_volume() {
        let root = tempfile::tempdir().unwrap();
        let index = root.path().join("index");
        fs::create_dir(&index).unwrap();
        fs::write(index.join("control"), b"file snapshot").unwrap();
        let file = export_ha_to_file(&index).unwrap();
        assert_eq!(file.path().parent(), Some(root.path()));
        let restored = root.path().join("restored");
        import_ha_from_file(file.path(), &restored).unwrap();
        assert_eq!(
            fs::read(restored.join("control")).unwrap(),
            b"file snapshot"
        );
    }

    #[test]
    fn revision_file_snapshot_rejects_encrypted_envelope() {
        let root = tempfile::tempdir().unwrap();
        let archive = root.path().join("encrypted");
        fs::write(&archive, b"FJSNAPE1encrypted").unwrap();
        let error = import_ha_from_file(&archive, &root.path().join("out")).unwrap_err();
        assert!(error.to_string().contains("FJSNAPE1"));
        assert!(!root.path().join("out").exists());
    }

    const LEGACY_WRITER_TEMP_NAMES: [&str; 8] = [
        ".stopwords.tmp",
        ".plurals.tmp",
        ".compounds.tmp",
        ".settings.tmp",
        "manifest.json.tmp",
        "rollup_1hour_123.parquet.456.tmp",
        "_id_map.json.tmp",
        "experiment-id.json.tmp",
    ];

    fn restored_entry_names(root: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn assert_snapshot_tree_excludes_writer_temps(restored: &Path, artifact: &str) {
        let entries = restored_entry_names(restored);
        println!("{artifact} restored tree: {entries:?}");
        assert_eq!(
            fs::read(restored.join("control.txt")).unwrap(),
            b"durable control contents"
        );

        let leaked: Vec<_> = LEGACY_WRITER_TEMP_NAMES
            .iter()
            .copied()
            .filter(|name| restored.join(name).exists())
            .collect();
        assert!(
            leaked.is_empty(),
            "{artifact} restored writer temporaries: {leaked:?}; restored tree: {entries:?}"
        );
    }

    #[test]
    fn snapshot_exports_exclude_writer_temp_files() {
        let source = TempDir::new().unwrap();
        fs::write(
            source.path().join("control.txt"),
            b"durable control contents",
        )
        .unwrap();
        for name in LEGACY_WRITER_TEMP_NAMES {
            fs::write(source.path().join(name), b"in-flight writer contents").unwrap();
        }

        let bytes = export_to_bytes(source.path()).unwrap();
        let bytes_restored = TempDir::new().unwrap();
        import_from_bytes(&bytes, bytes_restored.path()).unwrap();
        assert_snapshot_tree_excludes_writer_temps(bytes_restored.path(), "bytes artifact");
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_exports_reject_source_symlinks() {
        use std::os::unix::fs::symlink;

        let fixture = TempDir::new().unwrap();
        let source = fixture.path().join("source");
        let external_dir = fixture.path().join("external");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&external_dir).unwrap();
        fs::write(
            external_dir.join("secret.txt"),
            b"external directory contents",
        )
        .unwrap();
        let external_file = fixture.path().join("external.txt");
        fs::write(&external_file, b"external file contents").unwrap();

        for (kind, target) in [("file", external_file), ("directory", external_dir)] {
            let source = source.join(kind);
            fs::create_dir(&source).unwrap();
            symlink(target, source.join("linked_entry")).unwrap();

            assert!(
                export_to_bytes(&source).is_err(),
                "bytes export accepted a source {kind} symlink"
            );
        }
    }

    #[test]
    fn test_bytes_roundtrip() {
        let src = TempDir::new().unwrap();
        fs::write(src.path().join("data.json"), r#"{"key": "value"}"#).unwrap();

        let bytes = export_to_bytes(src.path()).unwrap();
        assert!(!bytes.is_empty());

        let restored = TempDir::new().unwrap();
        import_from_bytes(&bytes, restored.path()).unwrap();

        assert_eq!(
            fs::read_to_string(restored.path().join("data.json")).unwrap(),
            r#"{"key": "value"}"#
        );
    }

    #[test]
    fn version_store_survives_snapshot_export_import_roundtrip() {
        let source = TempDir::new().unwrap();
        let live = VersionRecord::new(1_700_000_000_001, "node-a", false, 17);
        let deleted = VersionRecord::new(1_700_000_000_002, "node-b", true, 18);
        {
            let store = VersionStore::open(source.path()).unwrap();
            assert!(store.upsert("live-object", &live).unwrap());
            assert!(store.upsert("deleted-object", &deleted).unwrap());
        }

        let bytes = export_to_bytes(source.path()).unwrap();
        let restored = TempDir::new().unwrap();
        import_from_bytes(&bytes, restored.path()).unwrap();

        let store = VersionStore::open(restored.path()).unwrap();
        assert_eq!(store.get("live-object").unwrap(), Some(live));
        assert_eq!(store.get("deleted-object").unwrap(), Some(deleted));
    }

    #[test]
    fn generated_snapshot_validation_rejects_truncated_entry_payload() {
        let src = TempDir::new().unwrap();
        fs::write(src.path().join("payload.bin"), vec![0x5a; 64 * 1024]).unwrap();

        let mut bytes = export_to_bytes(src.path()).unwrap();
        bytes.truncate(bytes.len() / 2);

        assert!(
            validate_snapshot_bytes(&bytes).is_err(),
            "a truncated generated archive must fail before publication"
        );
    }

    #[test]
    fn snapshot_key_parser_accepts_raw_key_with_trailing_newline() {
        let expected = [0xa5; 32];
        let mut file_bytes = expected.to_vec();
        file_bytes.push(b'\n');

        assert_eq!(parse_snapshot_key(&file_bytes).unwrap(), expected);
    }

    #[test]
    fn snapshot_key_parser_rejects_unrecognized_shape_with_accepted_forms() {
        let error = parse_snapshot_key(b"too-short\n").unwrap_err();
        let message = error.to_string();

        assert!(message.contains("64 hex characters"), "{message}");
        assert!(message.contains("32 raw bytes"), "{message}");
    }
}

#[cfg(test)]
mod storage_ownership_tests {
    use super::*;
    #[test]
    fn storage_ownership_rejects_application_and_legacy_artifacts_in_index_snapshots() {
        for name in [".dictionaries", ".applications", ".personalization"] {
            let source = tempfile::tempdir().unwrap();
            std::fs::create_dir(source.path().join(name)).unwrap();
            std::fs::write(source.path().join(name).join("sentinel.json"), b"{}").unwrap();
            assert!(
                export_to_bytes_with_key(source.path(), None).is_err(),
                "index snapshot must reject {name}"
            );
            // Build an untrusted archive directly, without the production exporter.
            let mut archive = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
            archive.append_dir_all(".", source.path()).unwrap();
            let bytes = archive.into_inner().unwrap().finish().unwrap();
            let target = tempfile::tempdir().unwrap();
            assert!(import_from_bytes_with_key(&bytes, target.path(), None).is_err());
            assert!(
                target.path().read_dir().unwrap().next().is_none(),
                "rejected archive must not extract any entry"
            );
        }
    }
}
