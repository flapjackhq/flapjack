//! Standard HA replicas are settings-only projections of one canonical primary file.
use super::*;
use crate::index::replica::{validate_replicas, ReplicaEntry};
use crate::index::settings::IndexSettings;
use std::sync::{Mutex, MutexGuard};

fn conflict(message: &str) -> FlapjackError {
    FlapjackError::InvalidQuery(format!("HA replica: {message}"))
}

pub(crate) fn normalize_settings(
    primary: &str,
    mut settings: IndexSettings,
) -> Result<IndexSettings> {
    if settings.primary.is_some() {
        return Err(conflict(
            "a primary settings row cannot contain a primary link",
        ));
    }
    let entries = validate_replicas(primary, settings.replicas.as_deref().unwrap_or_default())?;
    let mut previous = settings.ha_replica_settings.take().unwrap_or_default();
    let mut views = BTreeMap::new();
    let mut names = Vec::new();
    for entry in entries {
        let ReplicaEntry::Standard(name) = entry else {
            return Err(conflict("virtual() replicas are unavailable"));
        };
        let mut child = previous.remove(&name).unwrap_or_else(|| settings.clone());
        child.primary = Some(primary.to_owned());
        child.replicas = None;
        child.ha_replica_settings = None;
        views.insert(name.clone(), child);
        names.push(name);
    }
    if settings.replicas.is_some() {
        settings.replicas = Some(names);
    }
    settings.ha_replica_settings = (!views.is_empty()).then_some(views);
    Ok(settings)
}

impl IndexManager {
    pub(crate) fn ha_replica_guard(&self) -> Result<MutexGuard<'_, ()>> {
        self.ha_replica_view_gate
            .get_or_init(|| Mutex::new(()))
            .lock()
            .map_err(|_| conflict("view publication lock poisoned"))
    }

    fn ha_primary_registered(&self, name: &str) -> Result<bool> {
        if let Some(log) = self.ha_log() {
            return Ok(log.contains_index(name));
        }
        let file = self.base_path.join(super::registry::REGISTRY_FILE);
        match std::fs::read(file) {
            Ok(bytes) => {
                let registry: super::registry::Registry = serde_json::from_slice(&bytes)?;
                if registry.format != 1 {
                    return Err(conflict("unknown registry format"));
                }
                Ok(registry.indexes.contains_key(name))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Refusal is generation-local and observes memory only. Policy I/O below
    /// may race removal, so a failed read never holds a replacement generation.
    pub fn check_ha_read_health(&self, name: &str) -> Result<()> {
        if let Some(context) = self.ha_log().and_then(|log| log.index_context(name)) {
            if context
                .upload
                .held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
                || context.stopped()
                || context.upload.retired.load(Ordering::Acquire)
            {
                return Err(FlapjackError::IndexPaused(name.into()));
            }
        }
        Ok(())
    }

    fn ha_policy_error(&self, name: &str, error: FlapjackError) -> FlapjackError {
        if self.ha_log().is_some() {
            FlapjackError::IndexPaused(name.into())
        } else {
            error
        }
    }

    /// Serving reads add health refusal to the canonical policy classification.
    pub fn ha_replica_primary(&self, name: &str) -> Result<Option<String>> {
        crate::validate_index_name(name)?;
        self.check_ha_read_health(name)?;
        let primary = self
            .ha_replica_primary_for_catalog(name)
            .map_err(|error| match error {
                error @ FlapjackError::TenantNotFound(_) => error,
                other => self.ha_policy_error(name, other),
            })?;
        if let Some(primary) = &primary {
            self.check_ha_read_health(primary)?;
        }
        Ok(primary)
    }

    /// Read-only namespace classification for inventories, independent of health.
    /// A sidecar alone never proves membership in the canonical parent's map.
    pub fn ha_replica_primary_for_catalog(&self, name: &str) -> Result<Option<String>> {
        crate::validate_index_name(name)?;
        let child = self.base_path.join(name).join("settings.json");
        let settings = match IndexSettings::load(&child) {
            Ok(settings) => settings,
            Err(_) if !child.exists() => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some(primary) = settings.primary else {
            return Ok(None);
        };
        crate::validate_index_name(&primary)?;
        if primary == name {
            return Err(conflict("self-referencing primary"));
        }
        let parent = IndexSettings::load(self.base_path.join(&primary).join("settings.json"))?;
        if parent.primary.is_some() {
            return Err(conflict("nested primary link"));
        }
        if parent
            .ha_replica_settings
            .as_ref()
            .is_some_and(|views| views.contains_key(name))
        {
            Ok(Some(primary))
        } else {
            Err(FlapjackError::TenantNotFound(name.to_owned()))
        }
    }

    pub(crate) fn ha_replica_read_settings(&self, name: &str) -> Result<Option<IndexSettings>> {
        crate::validate_index_name(name)?;
        self.check_ha_read_health(name)?;
        let file = self.base_path.join(name).join("settings.json");
        let settings = match IndexSettings::load(&file) {
            Ok(settings) => settings,
            Err(_) if !file.exists() => return Ok(None),
            Err(error) => return Err(self.ha_policy_error(name, error)),
        };
        if settings.primary.is_none() {
            return Ok(Some(settings));
        }
        let primary = self
            .ha_replica_primary(name)?
            .ok_or_else(|| FlapjackError::TenantNotFound(name.to_owned()))?;
        let parent = IndexSettings::load(self.base_path.join(&primary).join("settings.json"))
            .map_err(|error| self.ha_policy_error(&primary, error))?;
        Ok(parent
            .ha_replica_settings
            .and_then(|mut views| views.remove(name)))
    }

    /// Called under the same namespace lock as publication and dynamic registration.
    pub(crate) fn ha_replica_name_claimed(&self, name: &str) -> Result<bool> {
        let file = self.base_path.join(name).join("settings.json");
        if file.is_file() && IndexSettings::load(file)?.primary.is_some() {
            return Ok(true);
        }
        for entry in std::fs::read_dir(&self.base_path)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let owner = entry.file_name().to_string_lossy().into_owned();
            if crate::validate_index_name(&owner).is_err() {
                continue;
            }
            let file = entry.path().join("settings.json");
            if !file.is_file() {
                continue;
            }
            let settings = match IndexSettings::load(file) {
                Ok(settings) => settings,
                Err(error) => {
                    // Only a target's own artifacts or a readable canonical map
                    // can claim it. An unrelated damaged file grants no names.
                    tracing::warn!(tenant = owner, %error, "cannot infer HA namespace ownership from unreadable settings");
                    continue;
                }
            };
            if settings.primary.is_none()
                && settings
                    .ha_replica_settings
                    .as_ref()
                    .is_some_and(|views| views.contains_key(name))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn prepare_ha_replica_settings(
        &self,
        primary: &str,
        settings: IndexSettings,
    ) -> Result<IndexSettings> {
        let settings = normalize_settings(primary, settings)?;
        let _guard = self.ha_replica_guard()?;
        self.validate_ha_replica_targets(primary, &settings)?;
        Ok(settings)
    }

    fn validate_ha_replica_targets(&self, primary: &str, settings: &IndexSettings) -> Result<()> {
        if let Some(views) = &settings.ha_replica_settings {
            for name in views.keys() {
                if self.ha_primary_registered(name)? {
                    return Err(conflict("name is a registered primary"));
                }
                self.validate_ha_view_folder(primary, name)?;
            }
        }
        Ok(())
    }

    fn validate_ha_view_folder(&self, primary: &str, name: &str) -> Result<()> {
        crate::validate_index_name(name)?;
        let folder = self.base_path.join(name);
        match std::fs::symlink_metadata(&folder) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
            Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
                return Err(conflict("view path is not an owned directory"))
            }
            Ok(_) => {}
        }
        for entry in std::fs::read_dir(&folder)? {
            let entry = entry?;
            if entry.file_name() != "settings.json" || !entry.file_type()?.is_file() {
                return Err(conflict("replica name has physical index artifacts"));
            }
        }
        let file = folder.join("settings.json");
        if file.exists() {
            let existing = IndexSettings::load(file)?;
            if existing.primary.as_deref() != Some(primary) {
                return Err(conflict("replica name is owned by another index"));
            }
        }
        Ok(())
    }

    fn owned_ha_view_names(&self, primary: &str) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&self.base_path)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if crate::validate_index_name(&name).is_err() || name == primary {
                continue;
            }
            let file = entry.path().join("settings.json");
            if !file.is_file() {
                continue;
            }
            // An unreadable sibling cannot prove ownership. Leave it untouched;
            // its own registration will be held by startup activation.
            let settings = match IndexSettings::load(file) {
                Ok(settings) => settings,
                Err(error) => {
                    tracing::warn!(tenant = name, %error, "cannot infer replica ownership from unreadable settings");
                    continue;
                }
            };
            if settings.primary.as_deref() == Some(primary) {
                names.push(name);
            }
        }
        Ok(names)
    }

    fn materialize_ha_views_locked(&self, primary: &str, settings: &IndexSettings) -> Result<()> {
        self.validate_ha_replica_targets(primary, settings)?;
        let stale = self.owned_ha_view_names(primary)?;
        for name in &stale {
            self.validate_ha_view_folder(primary, name)?;
        }
        if let Some(views) = &settings.ha_replica_settings {
            for (name, child) in views {
                let folder = self.base_path.join(name);
                if !folder.exists() {
                    std::fs::create_dir(&folder)?;
                    std::fs::File::open(&self.base_path)?.sync_all()?;
                }
                child.save(folder.join("settings.json"))?;
                self.invalidate_settings_cache(name);
            }
        }
        for name in stale {
            if settings
                .ha_replica_settings
                .as_ref()
                .is_some_and(|views| views.contains_key(&name))
            {
                continue;
            }
            std::fs::remove_dir_all(self.base_path.join(&name))?;
            std::fs::File::open(&self.base_path)?.sync_all()?;
            self.invalidate_settings_cache(&name);
        }
        Ok(())
    }

    pub(crate) fn apply_ha_replica_settings(
        &self,
        primary: &str,
        settings: &IndexSettings,
    ) -> Result<()> {
        let _guard = self.ha_replica_guard()?;
        self.validate_ha_replica_targets(primary, settings)?;
        settings.save(self.base_path.join(primary).join("settings.json"))?;
        self.materialize_ha_views_locked(primary, settings)?;
        self.invalidate_settings_cache(primary);
        self.invalidate_facet_cache(primary);
        Ok(())
    }

    /// Native settings rebuild has already atomically saved this complete parent file.
    pub(crate) fn materialize_ha_replica_views(
        &self,
        primary: &str,
        settings: &IndexSettings,
    ) -> Result<()> {
        let _guard = self.ha_replica_guard()?;
        self.materialize_ha_views_locked(primary, settings)
    }

    pub fn reconcile_ha_replica_views(&self, primary: &str) -> Result<()> {
        let file = self.base_path.join(primary).join("settings.json");
        if !file.exists() {
            return Ok(());
        }
        let settings = IndexSettings::load(file)?;
        if settings.primary.is_some() {
            return Ok(());
        }
        let normalized = normalize_settings(primary, settings.clone())?;
        // A primary list without its complete map is not an HA settings publication.
        if serde_json::to_value(&normalized.ha_replica_settings)?
            != serde_json::to_value(&settings.ha_replica_settings)?
        {
            return Err(conflict("primary list has no canonical view settings"));
        }
        self.materialize_ha_replica_views(primary, &normalized)
    }

    pub(crate) fn remove_ha_replica_views(&self, primary: &str) -> Result<()> {
        if self.ha_log().is_none() {
            return Ok(());
        }
        let _guard = self.ha_replica_guard()?;
        let names = self.owned_ha_view_names(primary)?;
        for name in &names {
            self.validate_ha_view_folder(primary, name)?;
        }
        for name in names {
            std::fs::remove_dir_all(self.base_path.join(&name))?;
            self.invalidate_settings_cache(&name);
        }
        std::fs::File::open(&self.base_path)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::index::settings::IndexSettings;
    use serde_json::json;

    fn settings_with_view() -> IndexSettings {
        serde_json::from_value(json!({
            "replicas":["price"],
            "_flapjack_ha_replicas":{
                "price":{"primary":"docs","customRanking":["desc(price)"]}
            }
        }))
        .unwrap()
    }

    #[test]
    fn ha_replica_view_settings_survive_native_save() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("settings.json");
        settings_with_view().save(&file).unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        assert_eq!(
            saved["_flapjack_ha_replicas"]["price"]["customRanking"],
            json!(["desc(price)"])
        );
    }

    #[test]
    fn ha_replica_private_settings_never_enter_public_response() {
        let response = serde_json::to_value(settings_with_view().redacted_for_response()).unwrap();
        assert!(response.get("_flapjack_ha_replicas").is_none());
        assert_eq!(response["replicas"], json!(["price"]));
    }

    #[test]
    fn ha_replica_normalization_preserves_existing_settings_and_clones_new_views() {
        let mut parent = settings_with_view();
        parent.replicas = Some(vec!["price".into(), "fresh".into()]);
        parent.custom_ranking = Some(vec!["asc(price)".into()]);
        let normalized = super::normalize_settings("docs", parent).unwrap();
        let views = normalized.ha_replica_settings.unwrap();
        assert_eq!(
            views["price"].custom_ranking,
            Some(vec!["desc(price)".into()])
        );
        assert_eq!(
            views["fresh"].custom_ranking,
            Some(vec!["asc(price)".into()])
        );
        for view in views.values() {
            assert_eq!(view.primary.as_deref(), Some("docs"));
            assert!(view.replicas.is_none());
            assert!(view.ha_replica_settings.is_none());
        }
    }

    #[tokio::test]
    async fn ha_replica_namespace_refuses_physical_data_and_registered_primary() {
        let root = tempfile::tempdir().unwrap();
        let manager = crate::IndexManager::new(root.path());
        let settings = settings_with_view();
        manager.create_tenant("price").unwrap();
        assert!(manager
            .prepare_ha_replica_settings("docs", settings.clone())
            .is_err());
        std::fs::remove_dir_all(root.path().join("price")).unwrap();
        std::fs::write(
            root.path().join(super::super::registry::REGISTRY_FILE),
            serde_json::to_vec(&json!({"format":1,"indexes":{"price":{
                "configuration":{"tenant_id":"price","identity":"other","bucket":"local",
                    "region":"us-east-1","prefix":"ha/","snapshots":false},
                "generation":uuid::Uuid::new_v4().to_string()
            }},"suppressed_bootstrap":[],"retired_identities":[]}))
            .unwrap(),
        )
        .unwrap();
        assert!(manager
            .prepare_ha_replica_settings("docs", settings)
            .is_err());
        assert!(!root.path().join("price").exists());
    }

    /// Removing a replica erases its folder without a deletion of its analytics.
    #[tokio::test]
    async fn removed_replica_gives_back_the_room_of_its_waiting_events() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let manager = crate::IndexManager::new(&data);
        let collector =
            crate::analytics::AnalyticsCollector::new(crate::analytics::AnalyticsConfig {
                enabled: true,
                data_dir: root.path().join("analytics"),
                flush_interval_secs: 3600,
                flush_size: 10_000,
                retention_days: 90,
            });
        manager.set_analytics_collector(std::sync::Arc::clone(&collector));
        manager.create_tenant("docs").unwrap();
        let apply = |settings| {
            let settings = manager
                .prepare_ha_replica_settings("docs", settings)
                .unwrap();
            manager
                .apply_ha_replica_settings("docs", &settings)
                .unwrap();
        };
        let event = |name: &str| {
            serde_json::from_value(json!({"eventType": "view", "eventName": name,
                "index": "price", "userToken": "customer-1", "objectIDs": ["sku"]}))
            .unwrap()
        };
        apply(settings_with_view());
        collector.record_insight(event("waiting"));
        assert_eq!(collector.pending_insight_events(), 1);

        apply(serde_json::from_value(json!({"replicas": []})).unwrap());
        assert!(!data.join("price").exists());
        collector.flush_insights();
        assert_eq!(collector.pending_insight_events(), 0);
        let dropped = collector.analytics_metrics_snapshot().dropped_events_total;
        assert_eq!(dropped, 1);

        apply(settings_with_view());
        collector.record_insight(event("new"));
        collector.flush_insights();
        let stored = crate::analytics::AnalyticsQueryEngine::new(collector.config().clone())
            .query_events("price", "SELECT event_name FROM events")
            .await
            .unwrap();
        assert_eq!(stored, [json!({"event_name": "new"})]);
    }

    #[test]
    fn ordinary_default_settings_have_no_private_replica_map() {
        let value = serde_json::to_value(IndexSettings::default()).unwrap();
        assert!(value.get("_flapjack_ha_replicas").is_none());
    }
}
