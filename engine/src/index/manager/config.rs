use super::*;

pub(crate) const SETTINGS_FILE: &str = "settings.json";
pub(crate) const RULES_FILE: &str = "rules.json";
pub(crate) const SYNONYMS_FILE: &str = "synonyms.json";

/// The three index-level resources a scoped copy may replace.
#[derive(Clone, Copy)]
pub(super) enum IndexConfigurationKind {
    Settings,
    Rules,
    Synonyms,
}

impl IndexConfigurationKind {
    pub(super) fn filename(self) -> &'static str {
        match self {
            Self::Settings => SETTINGS_FILE,
            Self::Rules => RULES_FILE,
            Self::Synonyms => SYNONYMS_FILE,
        }
    }
}

/// One source file, read and checked before the destination changes.
pub(super) struct PreparedConfiguration {
    kind: IndexConfigurationKind,
    bytes: Option<Vec<u8>>,
    settings: Option<IndexSettings>,
}

impl PreparedConfiguration {
    /// Settings are parsed and validated exactly as `IndexSettings::load` does;
    /// rules and synonyms must parse as their stores do. As on main, a missing
    /// settings file copies default settings and a missing rules or synonyms
    /// file removes the destination's.
    pub(super) fn new(kind: IndexConfigurationKind, bytes: Option<Vec<u8>>) -> Result<Self> {
        let settings = match kind {
            IndexConfigurationKind::Settings => Some(
                bytes
                    .as_deref()
                    .map(IndexSettings::from_reader)
                    .transpose()?
                    .unwrap_or_default(),
            ),
            IndexConfigurationKind::Rules => {
                if let Some(bytes) = &bytes {
                    serde_json::from_slice::<Vec<crate::index::rules::Rule>>(bytes)?;
                }
                None
            }
            IndexConfigurationKind::Synonyms => {
                if let Some(bytes) = &bytes {
                    serde_json::from_slice::<Vec<Synonym>>(bytes)?;
                }
                None
            }
        };
        let bytes = match (&settings, bytes) {
            (Some(settings), None) => Some(serde_json::to_vec_pretty(settings)?),
            (_, bytes) => bytes,
        };
        Ok(Self {
            kind,
            bytes,
            settings,
        })
    }
}

impl super::IndexManager {
    /// Run a rule or synonym read-modify-write under the tenant's load lock, the
    /// lock a scoped copy publishes under, so the store it reads cannot be
    /// replaced between its read and its write. These saves hold no admission
    /// guard, so a copy's exclusive admission fence does not exclude them.
    /// A name without a folder cannot be a copy's destination: it runs unlocked
    /// and leaves no lock entry. HA keeps its own metadata publication owner.
    pub fn with_configuration_load_lock<T>(
        &self,
        tenant: &str,
        mutation: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        #[cfg(feature = "s3-snapshots")]
        if self.ha_log().is_some() {
            return mutation();
        }
        let Some(load_lock) = self.load_lock_if_present(tenant) else {
            return mutation();
        };
        #[cfg(any(test, feature = "test-support"))]
        self.cache_load_checkpoint(tenant, "configuration-before-load");
        let _loading = load_lock
            .lock()
            .map_err(|_| FlapjackError::Io("configuration load lock poisoned".into()))?;
        mutation()
    }

    pub(super) fn check_copied_links(
        previous: &IndexSettings,
        next: &IndexSettings,
        authorized: Option<&[String]>,
    ) -> Result<()> {
        if let Some(authorized) = authorized {
            if crate::index::replica::changed_replica_links(previous, next)?
                .iter()
                .any(|name| !authorized.contains(name))
            {
                return Err(FlapjackError::Forbidden(
                    "Invalid Application-ID or API key".into(),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn check_copied_tree_links(
        &self,
        destination: &str,
        tree: &std::path::Path,
        authorized: Option<&[String]>,
    ) -> Result<()> {
        if authorized.is_none() {
            return Ok(());
        }
        let read = |root: &std::path::Path| -> Result<IndexSettings> {
            match std::fs::read(root.join(SETTINGS_FILE)) {
                Ok(bytes) => IndexSettings::from_reader(bytes.as_slice()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Ok(IndexSettings::default())
                }
                Err(error) => Err(error.into()),
            }
        };
        Self::check_copied_links(
            &read(&self.base_path.join(destination))?,
            &read(tree)?,
            authorized,
        )
    }

    /// Publish a scoped copy's files. The caller holds the exclusive admission
    /// fence of both indexes. Returns false, having changed nothing, when the
    /// copied settings change the destination's embedders: main's path then
    /// handles the old vectors.
    pub(super) fn publish_copied_configurations(
        &self,
        tenant: &str,
        files: Vec<PreparedConfiguration>,
        authorized_links: Option<&[String]>,
    ) -> Result<bool> {
        self.with_configuration_load_lock(tenant, || {
            if let Some(next) = files.iter().find_map(|file| file.settings.as_ref()) {
                let path = self.base_path.join(tenant).join(SETTINGS_FILE);
                publication::reject_symlinked_managed_path(
                    &path,
                    "configuration destination resource",
                )?;
                let previous = match std::fs::read(path) {
                    Ok(bytes) => match IndexSettings::from_reader(bytes.as_slice()) {
                        Ok(settings) => settings,
                        Err(_) => return Ok(false),
                    },
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        IndexSettings::default()
                    }
                    Err(error) => return Err(error.into()),
                };
                Self::check_copied_links(&previous, next, authorized_links)?;
                if previous.embedders != next.embedders {
                    return Ok(false);
                }
            }
            // Each file is replaced atomically (temp, flush, rename, directory
            // flush) in the fixed order settings, rules, synonyms, then evicted
            // as main's setters do. No loader can cache an old file meanwhile:
            // the fence refuses new unfenced loads and excluded running ones.
            for file in files {
                let path = self.base_path.join(tenant).join(file.kind.filename());
                publication::reject_symlinked_managed_path(
                    &path,
                    "configuration destination resource",
                )?;
                match &file.bytes {
                    Some(bytes) => crate::index::atomic_write_file(&path, bytes)?,
                    None => crate::index::durable_remove_file(&path)?,
                }
                match file.kind {
                    IndexConfigurationKind::Settings => {
                        self.invalidate_settings_cache(tenant);
                        self.invalidate_facet_cache(tenant);
                    }
                    IndexConfigurationKind::Rules => self.invalidate_rules_cache(tenant),
                    IndexConfigurationKind::Synonyms => self.invalidate_synonyms_cache(tenant),
                }
                #[cfg(any(test, feature = "test-support"))]
                self.cache_load_checkpoint(tenant, file.kind.filename());
            }
            Ok(true)
        })
    }

    /// A read made while a publication fences `tenant_id`. Such reads open
    /// files by path, and the publication's renames leave the folder briefly
    /// absent: read as one tree (`read_index_files`), so that gap never means
    /// no settings, rules or synonyms, and a restricted search never runs
    /// without its hidden attributes. No lock is held while reading, so
    /// searches do not wait on a scoped copy that publishes under the load lock.
    pub(super) fn read_while_fenced<T>(
        &self,
        tenant_id: &str,
        fenced: bool,
        mut read: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        if !fenced {
            return read();
        }
        self.read_index_files(tenant_id, read)
    }

    fn tenant_dir_if_valid(&self, tenant_id: &str) -> Option<PathBuf> {
        if let Err(e) = validate_index_name(tenant_id) {
            tracing::warn!("Rejected invalid tenant/index name '{}': {}", tenant_id, e);
            return None;
        }
        Some(self.base_path.join(tenant_id))
    }

    /// Fallible policy read: only an absent file means no configured settings.
    /// Restricted reads must never interpret corrupt or unreadable policy as absence.
    pub fn try_get_settings(&self, tenant_id: &str) -> Result<Option<Arc<IndexSettings>>> {
        validate_index_name(tenant_id)?;
        #[cfg(feature = "s3-snapshots")]
        self.check_ha_read_health(tenant_id)?;
        self.with_configuration_load_lock(tenant_id, || self.read_settings_for_policy(tenant_id))
    }

    fn read_settings_for_policy(&self, tenant_id: &str) -> Result<Option<Arc<IndexSettings>>> {
        let path = self.base_path.join(tenant_id).join(SETTINGS_FILE);
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        let unavailable = |error| match error {
            error @ (FlapjackError::IndexPaused(_) | FlapjackError::TenantNotFound(_)) => error,
            other => FlapjackError::Config(format!("Cannot read index settings: {other}")),
        };
        #[cfg(feature = "s3-snapshots")]
        if self.ha_log().is_some() {
            return self
                .ha_replica_read_settings(tenant_id)
                .map_err(unavailable)?
                .map(|settings| Some(Arc::new(settings)))
                .ok_or_else(|| {
                    FlapjackError::Config("Index settings disappeared during policy read".into())
                });
        }
        #[cfg(any(test, feature = "test-support"))]
        self.cache_load_checkpoint(tenant_id, "settings-before-policy-read");
        IndexSettings::load(&path)
            .map(|settings| Some(Arc::new(settings)))
            .map_err(unavailable)
    }

    pub fn get_settings(&self, tenant_id: &str) -> Option<Arc<IndexSettings>> {
        // HA metadata is published through atomic files. A cold reader must
        // not reinsert an old snapshot after the writer's invalidation. Reads
        // bypass these legacy caches only on an HA engine; ordinary caching is
        // unchanged. This also covers callers without the search snapshot lock.
        #[cfg(feature = "s3-snapshots")]
        if self.ha_log().is_some() {
            return self.ha_replica_read_settings(tenant_id).ok()?.map(Arc::new);
        }
        if let Some(cached) = self.settings_cache.get(tenant_id) {
            return Some(Arc::clone(&cached));
        }
        let path = self.tenant_dir_if_valid(tenant_id)?.join(SETTINGS_FILE);
        let participation = self.reserve_runtime_load(tenant_id);
        let loaded = self.read_while_fenced(tenant_id, participation.is_none(), || {
            path.exists()
                .then(|| IndexSettings::load(&path).ok())
                .flatten()
        })?;
        let arc = Arc::new(loaded);
        #[cfg(test)]
        self.cache_load_checkpoint(tenant_id, "settings");
        if participation.is_some() {
            self.settings_cache
                .insert(tenant_id.to_string(), Arc::clone(&arc));
        }
        Some(arc)
    }

    pub fn get_rules(&self, tenant_id: &str) -> Option<Arc<RuleStore>> {
        // HA metadata is published through atomic files. A cold reader must
        // not reinsert an old snapshot after the writer's invalidation. Reads
        // bypass these legacy caches only on an HA engine; ordinary caching is
        // unchanged. This also covers callers without the search snapshot lock.
        #[cfg(feature = "s3-snapshots")]
        if self.ha_log().is_some() {
            let primary = self
                .ha_replica_primary(tenant_id)
                .ok()?
                .unwrap_or_else(|| tenant_id.to_owned());
            let path = self.tenant_dir_if_valid(&primary)?.join(RULES_FILE);
            return RuleStore::load(&path).ok().map(Arc::new);
        }
        if let Some(cached) = self.rules_cache.get(tenant_id) {
            return Some(Arc::clone(&cached));
        }
        let path = self.tenant_dir_if_valid(tenant_id)?.join(RULES_FILE);
        let participation = self.reserve_runtime_load(tenant_id);
        let loaded = self.read_while_fenced(tenant_id, participation.is_none(), || {
            path.exists().then(|| RuleStore::load(&path).ok()).flatten()
        })?;
        let arc = Arc::new(loaded);
        #[cfg(test)]
        self.cache_load_checkpoint(tenant_id, "rules");
        if participation.is_some() {
            self.rules_cache
                .insert(tenant_id.to_string(), Arc::clone(&arc));
        }
        Some(arc)
    }

    pub fn get_synonyms(&self, tenant_id: &str) -> Option<Arc<SynonymStore>> {
        // HA metadata is published through atomic files. A cold reader must
        // not reinsert an old snapshot after the writer's invalidation. Reads
        // bypass these legacy caches only on an HA engine; ordinary caching is
        // unchanged. This also covers callers without the search snapshot lock.
        #[cfg(feature = "s3-snapshots")]
        if self.ha_log().is_some() {
            let primary = self
                .ha_replica_primary(tenant_id)
                .ok()?
                .unwrap_or_else(|| tenant_id.to_owned());
            let path = self.tenant_dir_if_valid(&primary)?.join(SYNONYMS_FILE);
            return SynonymStore::load(path).ok().map(Arc::new);
        }
        if let Some(cached) = self.synonyms_cache.get(tenant_id) {
            return Some(Arc::clone(&cached));
        }
        let path = self.tenant_dir_if_valid(tenant_id)?.join(SYNONYMS_FILE);
        let participation = self.reserve_runtime_load(tenant_id);
        let loaded = self.read_while_fenced(tenant_id, participation.is_none(), || {
            path.exists()
                .then(|| SynonymStore::load(&path).ok())
                .flatten()
        })?;
        let arc = Arc::new(loaded);
        #[cfg(test)]
        self.cache_load_checkpoint(tenant_id, "synonyms");
        if participation.is_some() {
            self.synonyms_cache
                .insert(tenant_id.to_string(), Arc::clone(&arc));
        }
        Some(arc)
    }

    /// Remove the cached settings for a tenant and reload languages/separators
    /// from disk so subsequent searches pick up the latest configuration.
    pub fn invalidate_settings_cache(&self, tenant_id: &str) {
        self.settings_cache.remove(tenant_id);
        self.build_static_ranks_for_settings(tenant_id);
        if let Some(index) = self.loaded.get(tenant_id) {
            let Some(path) = self.tenant_dir_if_valid(tenant_id) else {
                return;
            };
            let index_languages = Self::read_index_languages(&path);
            let indexed_separators = Self::read_indexed_separators(&path);
            let keep_diacritics_on_characters = Self::read_keep_diacritics_on_characters(&path);
            let custom_normalization = Self::read_custom_normalization(&path);
            index.reconfigure_tokenizers(
                &index_languages,
                &indexed_separators,
                &keep_diacritics_on_characters,
                &custom_normalization,
            );
        }
    }

    /// Settings may name new ranking attributes: build their arrays for the
    /// loaded index the settings rank (a virtual replica ranks its primary)
    /// on a separate thread. Requests take the exact ranker until it ends.
    fn build_static_ranks_for_settings(&self, tenant_id: &str) {
        let Some(path) = self.tenant_dir_if_valid(tenant_id) else {
            return;
        };
        let target = IndexSettings::load(path.join(SETTINGS_FILE))
            .ok()
            .and_then(|settings| settings.primary)
            .unwrap_or_else(|| tenant_id.to_string());
        // Not under the map's shard lock: `spawn` reads the settings files.
        let index = self.loaded.get(&target).map(|index| Arc::clone(&index));
        if let Some(index) = index {
            index.unbuilt_ranks().spawn();
        }
    }

    pub fn invalidate_rules_cache(&self, tenant_id: &str) {
        self.rules_cache.remove(tenant_id);
        self.invalidate_facet_cache(tenant_id);
    }

    pub fn invalidate_synonyms_cache(&self, tenant_id: &str) {
        self.synonyms_cache.remove(tenant_id);
        self.invalidate_facet_cache(tenant_id);
    }

    pub fn invalidate_facet_cache(&self, tenant_id: &str) {
        self.facet_cache
            .retain(|cache_key, _| !cache_key.belongs_to_tenant(tenant_id));
    }

    /// Read `indexLanguages` from settings.json at the given index path, for tokenizer selection.
    pub(super) fn read_index_languages(path: &std::path::Path) -> Vec<String> {
        let settings_path = path.join(SETTINGS_FILE);
        if settings_path.exists() {
            if let Ok(settings) = IndexSettings::load(&settings_path) {
                return settings.index_languages;
            }
        }
        Vec::new()
    }

    /// Read `separatorsToIndex` from settings.json at the given index path.
    pub(super) fn read_indexed_separators(path: &std::path::Path) -> Vec<char> {
        let settings_path = path.join(SETTINGS_FILE);
        if settings_path.exists() {
            if let Ok(settings) = IndexSettings::load(&settings_path) {
                return settings.separators_to_index.chars().collect();
            }
        }
        Vec::new()
    }

    pub(super) fn read_keep_diacritics_on_characters(path: &std::path::Path) -> String {
        let settings_path = path.join(SETTINGS_FILE);
        if settings_path.exists() {
            if let Ok(settings) = IndexSettings::load(&settings_path) {
                return settings.keep_diacritics_on_characters;
            }
        }
        String::new()
    }

    pub(super) fn read_custom_normalization(path: &std::path::Path) -> Vec<(char, String)> {
        let settings_path = path.join(SETTINGS_FILE);
        if settings_path.exists() {
            if let Ok(settings) = IndexSettings::load(&settings_path) {
                return IndexSettings::flatten_custom_normalization(&settings);
            }
        }
        Vec::new()
    }
}

#[cfg(all(test, feature = "s3-snapshots"))]
mod ha_cache_tests {
    use super::*;

    struct Environment(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Drop for Environment {
        fn drop(&mut self) {
            for (name, value) in self.0.drain(..).rev() {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn slice4_ha_metadata_reads_reject_cache_resurrection_after_publication() {
        use crate::index::ha_log::{metadata::Plan, HaLogConfig};
        use wiremock::{
            matchers::{method, query_param},
            Mock, MockServer, ResponseTemplate,
        };
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(query_param("list-type", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<ListBucketResult><Name>local-cache</Name><IsTruncated>false</IsTruncated></ListBucketResult>"))
            .with_priority(1).mount(&server).await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .with_priority(2)
            .mount(&server)
            .await;
        let endpoint = server.uri();
        let mut environment = Environment(Vec::new());
        for (name, value) in [
            ("FLAPJACK_HA_S3_LOG", "1"),
            ("FLAPJACK_S3_BUCKET", "local-cache"),
            ("FLAPJACK_S3_REGION", "us-east-1"),
            ("FLAPJACK_S3_ENDPOINT", endpoint.as_str()),
            (
                "FLAPJACK_HA_INDEX_IDENTITIES",
                r#"{"docs":"cache-identity"}"#,
            ),
            ("AWS_ACCESS_KEY_ID", "local-test"),
            ("AWS_SECRET_ACCESS_KEY", "local-test"),
        ] {
            environment.0.push((name, std::env::var_os(name)));
            std::env::set_var(name, value);
        }
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let path = root.path().join("docs");
        let settings = IndexSettings::default();
        settings.save(path.join(SETTINGS_FILE)).unwrap();
        Plan::prepare(
            &path,
            "save_rule",
            &serde_json::json!({"objectID":"old", "consequence":{}}),
        )
        .unwrap()
        .apply(&manager, "docs")
        .unwrap();
        Plan::prepare(
            &path,
            "save_synonym",
            &serde_json::json!({"objectID":"old", "type":"synonym", "synonyms":["oak","tree"]}),
        )
        .unwrap()
        .apply(&manager, "docs")
        .unwrap();
        // These are the three old snapshots a cold reader can load immediately
        // before file publication, then insert after its cache invalidation.
        let old_settings = Arc::new(IndexSettings::load(path.join(SETTINGS_FILE)).unwrap());
        let old_rules = Arc::new(RuleStore::load(&path.join(RULES_FILE)).unwrap());
        let old_synonyms = Arc::new(SynonymStore::load(path.join(SYNONYMS_FILE)).unwrap());
        let mut cfg = HaLogConfig::from_env().unwrap().unwrap();
        cfg.prepare_registrations(root.path()).unwrap();
        manager.enable_ha_log(cfg).await.unwrap();
        let mut settings = settings;
        settings.hits_per_page = 7;
        Plan::prepare(&path, "settings", &serde_json::to_value(settings).unwrap())
            .unwrap()
            .apply(&manager, "docs")
            .unwrap();
        Plan::prepare(&path,"save_rules",&serde_json::json!({"clearExisting":true,"rules":[{"objectID":"new","consequence":{}}]}))
            .unwrap().apply(&manager,"docs").unwrap();
        Plan::prepare(&path,"save_synonyms",&serde_json::json!({"replace":true,"synonyms":[{"objectID":"new","type":"synonym","synonyms":["pine","tree"]}]}))
            .unwrap().apply(&manager,"docs").unwrap();
        // Complete the old-reader side of the exact load/invalidate/insert race.
        manager.settings_cache.insert("docs".into(), old_settings);
        manager.rules_cache.insert("docs".into(), old_rules);
        manager.synonyms_cache.insert("docs".into(), old_synonyms);
        let hits = manager.get_settings("docs").unwrap().hits_per_page;
        let rules = manager.get_rules("docs").unwrap();
        let synonyms = manager.get_synonyms("docs").unwrap();
        manager.graceful_shutdown().await;
        assert_eq!(
            hits, 7,
            "HA reads must not resurrect pre-publication settings"
        );
        assert!(rules.get("new").is_some() && rules.get("old").is_none());
        assert!(synonyms.get("new").is_some() && synonyms.get("old").is_none());
    }
}
