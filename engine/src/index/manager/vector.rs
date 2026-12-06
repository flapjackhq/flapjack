use super::*;

// ── Vector index storage (behind vector-search feature) ──

#[cfg(feature = "vector-search")]
impl IndexManager {
    #[cfg(feature = "fault-injection")]
    pub fn vector_read_checkpoint_for_test(&self, kind: &str) -> Result<()> {
        let Some(path) = std::env::var_os("FLAPJACK_HA_TEST_VECTOR_LOOKUP_GATE") else {
            return Ok(());
        };
        let path = std::path::PathBuf::from(path);
        if !path.with_extension("armed").exists() {
            return Ok(());
        }
        if std::env::var("FLAPJACK_HA_TEST_VECTOR_LOOKUP_PHASE").is_ok_and(|phase| phase != kind) {
            return Ok(());
        }
        std::fs::write(
            path.with_extension(format!("{kind}.reached")),
            b"vector lookup",
        )?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while !path.with_extension("release").exists() {
            if std::time::Instant::now() >= deadline {
                return Err(FlapjackError::Io(
                    "vector lookup checkpoint was not released".into(),
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok(())
    }

    #[cfg(all(feature = "fault-injection", feature = "s3-snapshots"))]
    pub fn record_read_wait_checkpoint_for_test(&self, lock: &std::sync::RwLock<()>) -> Result<()> {
        let Some(path) = std::env::var_os("FLAPJACK_HA_TEST_QUERY_RECORD_SNAPSHOT_GATE") else {
            return Ok(());
        };
        let path = std::path::PathBuf::from(path);
        if path.with_extension("armed").exists()
            && matches!(lock.try_read(), Err(std::sync::TryLockError::WouldBlock))
        {
            std::fs::write(path.with_extension("waiting"), b"record snapshot blocked")?;
        }
        Ok(())
    }

    /// Inspect the loaded cache only; never open persisted or fenced state.
    pub(crate) fn has_loaded_vector_index(&self, tenant_id: &str) -> bool {
        self.vector_indices.contains_key(tenant_id)
    }

    /// Recheck serving health at vector lookup, including reads admitted before
    /// their HA generation was held. A healthy cache miss still permits fallback.
    pub fn get_vector_index_for_read(
        &self,
        tenant_id: &str,
    ) -> Result<Option<Arc<std::sync::RwLock<crate::vector::index::VectorIndex>>>> {
        let index = self.get_vector_index(tenant_id);
        #[cfg(feature = "fault-injection")]
        self.vector_read_checkpoint_for_test("cache-access")?;
        // Eviction follows the hold. Check after lookup so a miss caused by
        // concurrent failure cannot masquerade as a healthy no-vector fallback.
        #[cfg(feature = "s3-snapshots")]
        self.check_ha_read_health(tenant_id)?;
        Ok(index)
    }

    /// Load the records among `object_ids` that `filter` admits, compiled with
    /// the keyword search's compiler and settings, so a vector neighbour obeys
    /// exactly the filters (and secured-key filters) a keyword hit obeys.
    /// One query for the whole set; deleted records are simply absent.
    pub fn get_documents_matching_filter(
        &self,
        tenant_id: &str,
        object_ids: &[&str],
        filter: &Filter,
    ) -> Result<HashMap<String, Document>> {
        use tantivy::query::{BooleanQuery, Occur, Query, TermSetQuery};
        let resolved = self.resolve_search_settings(tenant_id, None)?;
        let schema = resolved.searcher.schema().clone();
        let id_field = schema
            .get_field("_id")
            .map_err(|_| FlapjackError::FieldNotFound("_id".to_string()))?;
        let filter_query = crate::query::FilterCompiler::new(schema.clone())
            .compile(filter, resolved.settings.as_deref())?;
        let ids = object_ids
            .iter()
            .map(|id| tantivy::Term::from_field_text(id_field, id));
        let ids_query: Box<dyn Query> = Box::new(TermSetQuery::new(ids));
        let query = BooleanQuery::new(vec![(Occur::Must, ids_query), (Occur::Must, filter_query)]);
        let addresses = resolved
            .searcher
            .search(&query, &tantivy::collector::DocSetCollector)?;
        let mut documents = HashMap::with_capacity(addresses.len());
        for address in addresses {
            let stored = resolved.searcher.doc(address)?;
            let document =
                resolved
                    .index
                    .converter()
                    .from_tantivy(stored, &schema, String::new())?;
            documents.insert(document.id.clone(), document);
        }
        Ok(documents)
    }

    /// Discard memory only; failed HA publication leaves its durable replay
    /// inputs intact. The caller owns the record-snapshot write guard.
    #[cfg(feature = "s3-snapshots")]
    pub(crate) fn evict_ha_vector_cache(&self, tenant_id: &str) {
        self.vector_indices.remove(tenant_id);
    }

    /// Get the vector index for a tenant, if one has been stored.
    pub fn get_vector_index(
        &self,
        tenant_id: &str,
    ) -> Option<Arc<std::sync::RwLock<crate::vector::index::VectorIndex>>> {
        if let Some(index) = self.vector_indices.get(tenant_id) {
            return Some(Arc::clone(&index));
        }
        let target = publication::PublicationTarget::new(tenant_id).ok()?;
        if !publication::publication_admission_is_fenced(&self.base_path, &target) {
            return None;
        }
        // Fenced reads use persisted vectors without publishing shared runtime,
        // including when their fence ends during I/O. Loading them grows with
        // the index, so it holds no lock: a read that overlapped a
        // publication's renames reads again, so all files come from one tree
        // and none reads as missing.
        let tenant_path = self.base_path.join(tenant_id);
        self.read_index_files(tenant_id, || {
            #[cfg(any(test, feature = "test-support"))]
            self.cache_load_checkpoint(tenant_id, "fenced-vectors-read");
            Self::read_vector_index(tenant_id, &tenant_path)
        })
        .map(|index| Arc::new(std::sync::RwLock::new(index)))
    }

    /// Return total memory used by all loaded vector indices, in bytes.
    pub fn vector_memory_usage(&self) -> usize {
        let mut total = 0usize;
        for entry in self.vector_indices.iter() {
            if let Ok(guard) = entry.value().read() {
                total += guard.memory_usage();
            }
        }
        total
    }

    /// Store a vector index for a tenant, wrapping it in Arc<RwLock<_>>.
    pub fn set_vector_index(&self, tenant_id: &str, index: crate::vector::index::VectorIndex) {
        self.vector_indices.insert(
            tenant_id.to_string(),
            Arc::new(std::sync::RwLock::new(index)),
        );
    }

    /// Load a vector index from disk for a tenant if one exists.
    ///
    /// Checks for the sentinel file `{tenant_path}/vectors/id_map.json`.
    /// Skips if already loaded (e.g., by oplog recovery).
    /// Checks embedder fingerprint against current settings — skips stale vectors.
    /// Logs warning and skips on failure — tenant is BM25-only.
    pub(super) fn load_vector_index(&self, tenant_id: &str, tenant_path: &Path) {
        if self.vector_indices.contains_key(tenant_id) {
            return;
        }

        if let Some(index) = Self::read_vector_index(tenant_id, tenant_path) {
            self.set_vector_index(tenant_id, index);
        }
    }

    pub(super) fn read_vector_index(
        tenant_id: &str,
        tenant_path: &Path,
    ) -> Option<crate::vector::index::VectorIndex> {
        let vectors_dir = Self::persisted_vectors_dir(tenant_path)?;
        let current_configs = Self::configured_embedder_fingerprints(tenant_path);
        if !Self::vector_fingerprint_matches(tenant_id, &vectors_dir, &current_configs) {
            return None;
        }
        Self::load_vector_index_from_disk(tenant_id, &vectors_dir)
    }

    fn persisted_vectors_dir(tenant_path: &Path) -> Option<PathBuf> {
        let vectors_dir = tenant_path.join("vectors");
        vectors_dir
            .join("id_map.json")
            .exists()
            .then_some(vectors_dir)
    }

    /// Read embedder configurations from the tenant's `settings.json` and parse them
    /// into `(name, EmbedderConfig)` pairs. Returns an empty vec if settings are missing
    /// or contain no valid embedders.
    fn configured_embedder_fingerprints(
        tenant_path: &Path,
    ) -> Vec<(String, crate::vector::config::EmbedderConfig)> {
        let settings_path = tenant_path.join("settings.json");
        settings_path
            .exists()
            .then(|| IndexSettings::load(&settings_path).ok())
            .flatten()
            .and_then(|settings| {
                settings.embedders.as_ref().map(|embedders| {
                    embedders
                        .iter()
                        .filter_map(|(name, json)| {
                            (!json.is_null())
                                .then(|| {
                                    serde_json::from_value::<crate::vector::config::EmbedderConfig>(
                                        json.clone(),
                                    )
                                    .ok()
                                    .map(|config| (name.clone(), config))
                                })
                                .flatten()
                        })
                        .collect()
                })
            })
            .unwrap_or_default()
    }

    /// Check whether the persisted embedder fingerprint matches the current embedder
    /// configurations. Returns `false` (skip load) if no embedders are configured or
    /// the fingerprint indicates stale vectors.
    fn vector_fingerprint_matches(
        tenant_id: &str,
        vectors_dir: &Path,
        current_configs: &[(String, crate::vector::config::EmbedderConfig)],
    ) -> bool {
        if current_configs.is_empty() {
            tracing::info!(
                "[LOAD {}] no embedders configured, skipping vector index load",
                tenant_id
            );
            return false;
        }

        match crate::vector::config::EmbedderFingerprint::load(vectors_dir) {
            Ok(fingerprint) => {
                if fingerprint.matches_configs(current_configs) {
                    true
                } else {
                    tracing::warn!(
                        "[LOAD {}] embedder fingerprint mismatch — vectors are stale, skipping load (BM25 fallback)",
                        tenant_id
                    );
                    false
                }
            }
            Err(_) => true,
        }
    }

    /// Load a VectorIndex from the tenant's `vectors/` directory using cosine similarity.
    /// Logs the vector count on success or a warning on failure.
    fn load_vector_index_from_disk(
        tenant_id: &str,
        vectors_dir: &Path,
    ) -> Option<crate::vector::index::VectorIndex> {
        match crate::vector::index::VectorIndex::load(vectors_dir, usearch::ffi::MetricKind::Cos) {
            Ok(vi) => {
                let count = vi.len();
                tracing::info!(
                    "[LOAD {}] loaded vector index from disk ({} vectors)",
                    tenant_id,
                    count
                );
                Some(vi)
            }
            Err(e) => {
                tracing::warn!("[LOAD {}] failed to load vector index: {}", tenant_id, e);
                None
            }
        }
    }
}
