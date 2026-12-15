//! Reader-first, data-root compatibility gate shared by future storage formats.
//!
//! This reader emits no marker and supports no new required feature. A future
//! writer must install the root requirement while the service is stopped,
//! before writing any dependent generation. Never remove it to downgrade.
use serde::Deserialize;
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

pub const REQUIRED_FORMAT_FILE: &str = ".flapjack-required-format.json";
const MAX_MANIFEST_BYTES: u64 = 65_536;
const SUPPORTED_REQUIRED_FEATURES: &[&str] = &[];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RequiredFormat {
    version: u32,
    required_features: Vec<String>,
}

fn refused(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("unsupported engine data format: {reason}; use a compatible engine; do not remove the format requirement"))
}

fn check_manifest(directory: &Path) -> io::Result<()> {
    let path = directory.join(REQUIRED_FORMAT_FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(value) => value,
        // A non-directory entry cannot hold a requirement. Keep checking its
        // parents; ordinary storage/readiness validation still owns that error.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(())
        }
        Err(_) => return Err(refused("cannot inspect requirement")),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(refused("requirement must be a regular file, not a symlink"));
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .map_err(|_| refused("cannot open requirement"))?
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| refused("cannot read requirement"))?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(refused("requirement exceeds 64 KiB"));
    }
    let manifest: RequiredFormat =
        serde_json::from_slice(&bytes).map_err(|_| refused("invalid requirement schema"))?;
    if manifest.version != 1 {
        return Err(refused("unknown requirement version"));
    }
    if manifest
        .required_features
        .iter()
        .any(|feature| !SUPPORTED_REQUIRED_FEATURES.contains(&feature.as_str()))
    {
        return Err(refused("required feature is not supported by this reader"));
    }
    Ok(())
}

fn existing_ancestor(path: &Path) -> io::Result<PathBuf> {
    for ancestor in path.ancestors() {
        match fs::canonicalize(ancestor) {
            Ok(value) => return Ok(value),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Err(refused("cannot resolve data path"))
}

/// Read only. Absence is legacy; unknown/malformed requirements fail closed.
/// Check lexical and physical ancestors so direct index opens and symlinked
/// aliases cannot bypass the data-root requirement. No query-time scan is added.
pub fn require_compatible(path: &Path) -> io::Result<()> {
    let absolute = std::path::absolute(path)?;
    let physical = existing_ancestor(&absolute)?;
    for directory in absolute.ancestors().chain(physical.ancestors()) {
        check_manifest(directory)?;
    }
    Ok(())
}

// The legacy constructor is infallible. Refuse before its first disk mutation;
// the server calls require_compatible first and returns an ordinary startup error.
pub(crate) fn assert_compatible(path: &Path) {
    if let Err(error) = require_compatible(path) {
        panic!("{error}");
    }
}
