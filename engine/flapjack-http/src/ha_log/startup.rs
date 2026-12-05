//! Startup policy errors belong to a registered family, never its neighbours.
use super::*;
use flapjack::index::settings::IndexSettings;

/// The volume-wide ordinary-settings intent store is a mode-transition gate.
/// No HA restore may erase accepted work whose global intent is unresolved.
pub(crate) fn reject_pending_settings(manager: &IndexManager) -> Result<()> {
    for record in manager.settings_task_records()? {
        if matches!(
            record.task.status,
            flapjack::TaskStatus::Enqueued | flapjack::TaskStatus::Processing
        ) {
            return Err(FlapjackError::InvalidDocument(format!(
                "HA cannot reopen unfinished ordinary settings on index {}",
                record.tenant
            )));
        }
    }
    Ok(())
}

/// Run after restore: an absent primary may still be restored, or already have
/// an explicit restore hold. Never trust a surviving sidecar to manufacture it.
pub(crate) fn prepare_startup_families(
    manager: &IndexManager,
    config: &mut HaLogConfig,
) -> Result<()> {
    for tenant in config.identities.keys().cloned().collect::<Vec<_>>() {
        if config.startup_is_held(&tenant) {
            continue;
        }
        let validated = flapjack::index::ha_log::validate_user_provided_settings(
            &manager.base_path.join(&tenant),
        )
        .and_then(|()| manager.reconcile_ha_replica_views(&tenant));
        if let Err(error) = validated {
            config.hold_startup_index(&tenant, error);
        }
    }
    // A root-directory enumeration failure is global catalog failure. Once an
    // entry has a name, a bad file within it can only hold that named family.
    for entry in std::fs::read_dir(&manager.base_path)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if flapjack::validate_index_name(&name).is_err() {
            continue;
        }
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => (),
            Ok(_) => continue,
            Err(error) => {
                if config.identities.contains_key(&name) {
                    config.hold_startup_index(&name, error);
                }
                continue;
            }
        }
        let file = entry.path().join("settings.json");
        if matches!(std::fs::symlink_metadata(&file), Err(ref error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            continue;
        }
        let settings = match IndexSettings::load(&file) {
            Ok(settings) => settings,
            Err(error) => {
                // Registered primaries were held above. A damaged view is
                // already caught through its canonical parent's target list.
                // Unknown files cannot confer ownership of unrelated names.
                if config.identities.contains_key(&name) {
                    config.hold_startup_index(&name, error);
                }
                continue;
            }
        };
        let Some(primary) = settings.primary else {
            continue;
        };
        if config.startup_is_held(&primary) {
            continue;
        }
        if !config.identities.contains_key(&primary) {
            tracing::warn!(
                tenant = name,
                "orphan HA view has no registered primary; leaving it unserved"
            );
            continue;
        }
        match manager.ha_replica_primary(&name) {
            Ok(Some(_)) => (),
            Ok(None) => config.hold_startup_index(&primary, "HA view has no canonical primary"),
            Err(error) => config.hold_startup_index(&primary, error),
        }
    }
    Ok(())
}
