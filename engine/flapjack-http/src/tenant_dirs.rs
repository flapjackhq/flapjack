//! Canonical discovery of API-valid tenant directories in the shared data root.
use flapjack::validate_index_name;
use std::path::Path;

/// Visible tenant folders that hold, or should hold, an index: those
/// [`visible_tenant_dir_names`] lists, less any folder a creator abandoned
/// before its index existed (`IndexManager::index_folder_is_abandoned`, the
/// rule a create heals by). Walkers that require every folder to load or be
/// counted (readiness, release inventory, storage) use this; nothing would
/// otherwise ever clear such a folder for them. The first skip of each
/// folder in a process logs one warning naming it.
pub(crate) fn durable_tenant_dir_names(
    manager: &flapjack::IndexManager,
) -> Result<Vec<String>, std::io::Error> {
    static WARNED: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
    > = std::sync::OnceLock::new();
    let mut names = visible_tenant_dir_names(&manager.base_path)?;
    names.retain(|name| {
        // A folder that cannot be read is not shown to be abandoned: keep it,
        // so its load failure is reported.
        if !manager.index_folder_is_abandoned(name).unwrap_or(false) {
            return true;
        }
        let path = manager.base_path.join(name);
        let mut warned = WARNED
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if warned.insert(path.clone()) {
            tracing::warn!(
                folder = %path.display(),
                "skipping an index folder abandoned before its index existed (empty, or Tantivy dot files only); the next create of this name builds the index there"
            );
        }
        false
    });
    Ok(names)
}

/// Name of one directory entry if it is a visible index folder.
///
/// A file-type lookup failure must invalidate the whole inventory rather than
/// make one tenant look deleted, so this is fallible.
fn try_visible_tenant_dir_name(
    entry: &std::fs::DirEntry,
) -> Result<Option<String>, std::io::Error> {
    let kind = entry.file_type()?;
    if kind.is_symlink()
        && visible_tenant_name_if_visible_directory(entry.file_name(), true).is_some()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "index directory must not be a symlink",
        ));
    }
    let is_directory = kind.is_dir();
    Ok(visible_tenant_name_if_visible_directory(
        entry.file_name(),
        is_directory,
    ))
}

/// TODO: Document visible_tenant_name_if_visible_directory.
fn visible_tenant_name_if_visible_directory(
    name: std::ffi::OsString,
    is_directory: bool,
) -> Option<String> {
    let name = utf8_directory_name(name, is_directory)?;
    // Validation owns both path safety and the internal-storage namespace. All
    // discovery consumers therefore see exactly the names the API can create.
    validate_index_name(&name).ok()?;
    Some(name)
}

pub(crate) fn valid_index_tenant_dir_name(entry: &std::fs::DirEntry) -> Option<String> {
    let is_directory = entry
        .file_type()
        .map(|file_type| file_type.is_dir())
        .unwrap_or(false);
    valid_index_tenant_name_if_directory(entry.file_name(), is_directory)
}

fn valid_index_tenant_name_if_directory(
    name: std::ffi::OsString,
    is_directory: bool,
) -> Option<String> {
    let name = utf8_directory_name(name, is_directory)?;
    validate_index_name(&name).ok()?;
    Some(name)
}

fn utf8_directory_name(name: std::ffi::OsString, is_directory: bool) -> Option<String> {
    if !is_directory {
        return None;
    }

    name.into_string().ok()
}

pub(crate) fn visible_tenant_dir_names(data_path: &Path) -> Result<Vec<String>, std::io::Error> {
    flapjack::dictionaries::persistence::DictionaryStore::validate_data_layout(data_path)?;
    flapjack::personalization::PersonalizationProfileStore::validate_data_layout(data_path)
        .map_err(std::io::Error::other)?;
    collect_visible_tenant_dir_names(data_path.read_dir()?)
}

/// Collect a complete visible-tenant inventory or fail the whole generation.
///
/// Keeping this logic in the tenant-directory owner gives every caller of the
/// complete-list API the same all-or-error inventory rule.
fn collect_visible_tenant_dir_names<I>(entries: I) -> Result<Vec<String>, std::io::Error>
where
    I: IntoIterator<Item = Result<std::fs::DirEntry, std::io::Error>>,
{
    let mut tenant_names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if let Some(tenant_name) = try_visible_tenant_dir_name(&entry)? {
            tenant_names.push(tenant_name);
        }
    }
    Ok(tenant_names)
}

pub(crate) fn valid_index_tenant_dir_names(
    data_path: &Path,
) -> Result<Vec<String>, std::io::Error> {
    Ok(data_path
        .read_dir()?
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| valid_index_tenant_dir_name(&entry))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::{
        collect_visible_tenant_dir_names, try_visible_tenant_dir_name,
        valid_index_tenant_dir_names, visible_tenant_dir_names,
        visible_tenant_name_if_visible_directory,
    };
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;
    use tempfile::TempDir;

    /// TODO: Document visible_tenant_dir_name_returns_only_visible_directories.
    #[test]
    fn visible_tenant_dir_name_returns_only_visible_directories() {
        let temp_dir = TempDir::new().unwrap();
        fs::create_dir(temp_dir.path().join("products")).unwrap();
        fs::create_dir(temp_dir.path().join(".hidden")).unwrap();
        fs::create_dir(temp_dir.path().join(".publication")).unwrap();
        fs::create_dir(temp_dir.path().join(".publication_quarantine")).unwrap();
        fs::write(temp_dir.path().join("notes.txt"), "not a directory").unwrap();

        let mut names: Vec<Option<String>> = fs::read_dir(temp_dir.path())
            .unwrap()
            .map(|entry| try_visible_tenant_dir_name(&entry.unwrap()).unwrap())
            .collect();
        names.sort();

        assert_eq!(
            names,
            vec![None, None, None, None, Some("products".to_string())]
        );
    }

    #[test]
    fn visible_tenant_dir_names_skip_hidden_dirs_and_files() {
        let temp_dir = TempDir::new().unwrap();
        fs::create_dir(temp_dir.path().join("products")).unwrap();
        fs::create_dir(temp_dir.path().join(".internal")).unwrap();
        fs::create_dir(temp_dir.path().join(".publication")).unwrap();
        fs::create_dir(temp_dir.path().join(".publication_quarantine")).unwrap();
        fs::write(temp_dir.path().join("README.txt"), "not a tenant").unwrap();

        let tenant_dirs = visible_tenant_dir_names(temp_dir.path()).unwrap();

        assert_eq!(tenant_dirs, vec!["products".to_string()]);
    }

    #[test]
    fn visible_tenant_inventory_propagates_iteration_errors() {
        let injected_error = std::io::Error::other("injected directory iteration failure");

        let result = collect_visible_tenant_dir_names(std::iter::once(Err(injected_error)));

        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::Other,
            "an incomplete inventory must fail instead of silently proving deletion"
        );
    }

    #[test]
    fn visible_tenant_dir_names_skip_underscore_infrastructure_dirs() {
        // Dirs like `_usage` are created by internal server components on startup
        // and must not be probed as tenant indexes by the readiness handler.
        let temp_dir = TempDir::new().unwrap();
        fs::create_dir(temp_dir.path().join("products")).unwrap();
        fs::create_dir(temp_dir.path().join("_usage")).unwrap();
        fs::create_dir(temp_dir.path().join("analytics")).unwrap();

        let mut tenant_dirs = visible_tenant_dir_names(temp_dir.path()).unwrap();
        tenant_dirs.sort();

        assert_eq!(tenant_dirs, vec!["products".to_string()]);
    }

    #[test]
    fn visible_tenant_dir_names_skip_migration_export_spool() {
        let temp_dir = TempDir::new().unwrap();
        fs::create_dir(temp_dir.path().join("products")).unwrap();
        fs::create_dir(temp_dir.path().join("migration_exports")).unwrap();

        let tenant_dirs = visible_tenant_dir_names(temp_dir.path()).unwrap();

        assert_eq!(tenant_dirs, vec!["products".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn visible_tenant_dir_name_skips_non_utf8_directories() {
        let invalid_name = std::ffi::OsString::from_vec(vec![0x66, 0x80, 0x6f]);

        assert_eq!(
            visible_tenant_name_if_visible_directory(invalid_name, true),
            None
        );
    }

    #[test]
    fn publication_lookalike_dirs_remain_visible_tenant_names() {
        let temp_dir = TempDir::new().unwrap();
        fs::create_dir(temp_dir.path().join(".publication_archive")).unwrap();
        fs::create_dir(temp_dir.path().join("publication")).unwrap();

        let mut tenant_dirs = visible_tenant_dir_names(temp_dir.path()).unwrap();
        tenant_dirs.sort();

        assert_eq!(tenant_dirs, vec!["publication".to_string()]);
    }

    /// Server-owned names must be absent from both visible and complete tenant
    /// discovery; otherwise backup/replication would disagree with API validity.
    #[test]
    fn valid_index_tenant_dir_names_exclude_server_owned_names() {
        let temp_dir = TempDir::new().unwrap();
        fs::create_dir(temp_dir.path().join("_shadow")).unwrap();
        fs::create_dir(temp_dir.path().join("analytics")).unwrap();
        fs::create_dir(temp_dir.path().join("products")).unwrap();
        fs::create_dir(temp_dir.path().join(".publication")).unwrap();
        fs::create_dir(temp_dir.path().join(".publication_quarantine")).unwrap();
        fs::write(temp_dir.path().join("notes.txt"), "not a directory").unwrap();

        let mut tenant_dirs = valid_index_tenant_dir_names(temp_dir.path()).unwrap();
        tenant_dirs.sort();

        assert_eq!(tenant_dirs, vec!["products".to_string()]);
    }
}
