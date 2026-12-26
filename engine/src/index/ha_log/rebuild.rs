//! Restart-only quarantine. Markers are outside the tenant tree being replaced.
use super::*;
mod startup_exit;
pub use startup_exit::StartupRebuildWatch;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RebuildMark {
    format: u32,
    identity: String,
    prefix: String,
    reason: String,
}

fn marker_path(base: &Path, tenant: &str) -> Result<PathBuf> {
    crate::validate_index_name(tenant)?;
    Ok(base.join(format!(".ha-rebuild-{tenant}.json")))
}

pub(super) fn mark(
    manager: &IndexManager,
    tenant: &str,
    upload: &IndexUpload,
    journal: &Journal,
    reason: &str,
) -> Result<()> {
    mark_with_cause(manager, tenant, upload, journal, reason, false)
}

pub(super) fn mark_superseded(
    manager: &IndexManager,
    tenant: &str,
    upload: &IndexUpload,
    journal: &Journal,
) -> Result<()> {
    mark_with_cause(
        manager,
        tenant,
        upload,
        journal,
        "writer superseded by a confirmed takeover; rebuild on restart",
        true,
    )
}

fn mark_with_cause(
    manager: &IndexManager,
    tenant: &str,
    upload: &IndexUpload,
    journal: &Journal,
    reason: &str,
    superseded: bool,
) -> Result<()> {
    // Fence in memory before any blocking disk operation. A failed marker write
    // never leaves this process able to confirm another document operation.
    upload.invalidate_end();
    upload.writable.store(false, Ordering::Release);
    upload.set_hold_cause(reason.to_owned(), superseded);
    let mark = RebuildMark {
        format: 1,
        identity: journal.identity.clone(),
        prefix: journal.prefix.clone(),
        reason: reason.into(),
    };
    let result: Result<()> = (|| {
        atomic_write(
            &marker_path(&manager.base_path, tenant)?,
            &serde_json::to_vec(&mark)?,
        )?;
        Ok(())
    })();
    if result.is_err() {
        upload.superseded.store(false, Ordering::Release);
    }
    result
}

/// Called before the existing-folder restore skip, and before any writers open.
/// Repeating after a crash is safe: no newly published tree has served a request
/// until startup completes. The discarded generations remain available on disk.
pub fn quarantine_marked_indexes(base: &Path, config: &HaLogConfig) -> Result<()> {
    for (tenant, identity) in &config.identities {
        let marker = marker_path(base, tenant)?;
        let bytes = match std::fs::read(&marker) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let mark: RebuildMark = serde_json::from_slice(&bytes)?;
        if mark.format != 1 || mark.identity != *identity || mark.prefix != config.prefix {
            return Err(invalid("rebuild marker namespace mismatch"));
        }
        let live = base.join(tenant);
        if !live.exists() {
            continue;
        }
        let parent = base
            .parent()
            .ok_or_else(|| invalid("data root has no quarantine parent"))?;
        let name = base
            .file_name()
            .ok_or_else(|| invalid("data root has no name"))?
            .to_string_lossy();
        let quarantine = parent.join(format!(".{name}-ha-quarantine"));
        std::fs::create_dir_all(&quarantine)?;
        let destination = quarantine.join(format!("{tenant}-{}", uuid::Uuid::new_v4()));
        std::fs::rename(&live, &destination)?;
        std::fs::File::open(base)?.sync_all()?;
        std::fs::File::open(&quarantine)?.sync_all()?;
        tracing::warn!(tenant,path=%destination.display(),reason=mark.reason,"HA index quarantined before fresh-folder restore");
    }
    Ok(())
}

pub fn finish_rebuild(base: &Path, tenant: &str) -> Result<()> {
    crate::validate_index_name(tenant)?;
    startup_exit::finish_receipt(base, tenant)?;
    match std::fs::remove_file(marker_path(base, tenant)?) {
        Ok(()) => std::fs::File::open(base)?.sync_all()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}
