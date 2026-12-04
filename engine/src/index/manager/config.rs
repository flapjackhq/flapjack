use super::*;

pub(crate) const SETTINGS_FILE: &str = "settings.json";
pub(crate) const RULES_FILE: &str = "rules.json";
pub(crate) const SYNONYMS_FILE: &str = "synonyms.json";

impl super::IndexManager {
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
        let path = self.base_path.join(tenant_id).join(SETTINGS_FILE);
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        let unavailable =
            |error| FlapjackError::Config(format!("Cannot read index settings: {error}"));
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
        if path.exists() {
            if let Ok(s) = IndexSettings::load(&path) {
                let arc = Arc::new(s);
                #[cfg(test)]
                self.cache_load_checkpoint(tenant_id, "settings");
                if participation.is_some() {
                    self.settings_cache
                        .insert(tenant_id.to_string(), Arc::clone(&arc));
                }
                return Some(arc);
            }
        }
        None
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
        if path.exists() {
            if let Ok(s) = RuleStore::load(&path) {
                let arc = Arc::new(s);
                #[cfg(test)]
                self.cache_load_checkpoint(tenant_id, "rules");
                if participation.is_some() {
                    self.rules_cache
                        .insert(tenant_id.to_string(), Arc::clone(&arc));
                }
                return Some(arc);
            }
        }
        None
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
        if path.exists() {
            if let Ok(s) = SynonymStore::load(&path) {
                let arc = Arc::new(s);
                #[cfg(test)]
                self.cache_load_checkpoint(tenant_id, "synonyms");
                if participation.is_some() {
                    self.synonyms_cache
                        .insert(tenant_id.to_string(), Arc::clone(&arc));
                }
                return Some(arc);
            }
        }
        None
    }

    /// Remove the cached settings for a tenant and reload languages/separators
    /// from disk so subsequent searches pick up the latest configuration.
    pub fn invalidate_settings_cache(&self, tenant_id: &str) {
        self.settings_cache.remove(tenant_id);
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

    pub fn invalidate_rules_cache(&self, tenant_id: &str) {
        self.rules_cache.remove(tenant_id);
    }

    pub fn invalidate_synonyms_cache(&self, tenant_id: &str) {
        self.synonyms_cache.remove(tenant_id);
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
