//! HNSW vector index with persistent storage. Wraps the usearch library to provide string document ID mapping, add/remove/search operations, and disk persistence.
use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use usearch::ffi::{IndexOptions, MetricKind, ScalarKind};
use usearch::Index;

use super::{VectorError, VectorSearchResult};

const SAVE_TEMP_PREFIX: &str = ".tmp-index-usearch-";

/// Bidirectional mapping between string document IDs and usearch u64 keys.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct IdMap {
    doc_to_key: HashMap<String, u64>,
    key_to_doc: HashMap<u64, String>,
    next_key: u64,
}

impl IdMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a doc_id, returning its u64 key. Reuses existing key if already present.
    pub fn insert(&mut self, doc_id: &str) -> u64 {
        if let Some(&existing) = self.doc_to_key.get(doc_id) {
            return existing;
        }
        let key = self.next_key;
        self.next_key += 1;
        self.doc_to_key.insert(doc_id.to_owned(), key);
        self.key_to_doc.insert(key, doc_id.to_owned());
        key
    }

    pub fn get_key(&self, doc_id: &str) -> Option<u64> {
        self.doc_to_key.get(doc_id).copied()
    }

    pub fn get_doc(&self, key: u64) -> Option<&str> {
        self.key_to_doc.get(&key).map(|s| s.as_str())
    }

    pub fn remove_by_doc(&mut self, doc_id: &str) -> Option<u64> {
        let key = self.doc_to_key.remove(doc_id)?;
        self.key_to_doc.remove(&key);
        Some(key)
    }

    pub fn remove_by_key(&mut self, key: u64) -> Option<String> {
        let doc_id = self.key_to_doc.remove(&key)?;
        self.doc_to_key.remove(&doc_id);
        Some(doc_id)
    }

    pub fn len(&self) -> usize {
        self.doc_to_key.len()
    }

    pub fn is_empty(&self) -> bool {
        self.doc_to_key.is_empty()
    }
}

/// HNSW vector index wrapping usearch with string doc ID mapping.
pub struct VectorIndex {
    inner: Index,
    id_map: IdMap,
    dimensions: usize,
}

impl VectorIndex {
    /// Create a new HNSW vector index with the specified dimensions and distance metric.
    ///
    /// # Arguments
    ///
    /// * `dimensions` - Number of dimensions for vectors in this index
    /// * `metric` - Distance metric (e.g., cosine, L2, etc.)
    ///
    /// # Returns
    ///
    /// A new empty VectorIndex, or an error if index creation fails.
    pub fn new(dimensions: usize, metric: MetricKind) -> Result<Self, VectorError> {
        let options = IndexOptions {
            dimensions,
            metric,
            quantization: ScalarKind::F32,
            connectivity: 0,
            expansion_add: 0,
            expansion_search: 0,
            multi: false,
        };
        let inner = Index::new(&options).map_err(|e| VectorError::HnswError(e.to_string()))?;
        Ok(Self {
            inner,
            id_map: IdMap::new(),
            dimensions,
        })
    }

    /// Add or replace a vector under the given document ID.
    ///
    /// If the document already exists, the old vector is removed and re-added under the same internal key. Otherwise, a new ID mapping is created.
    ///
    /// # Arguments
    ///
    /// * `doc_id` - Unique string identifier for the document
    /// * `vector` - Vector slice; must match the index's configured dimensions
    ///
    /// # Returns
    ///
    /// Ok(()) on success, or an error if dimensions mismatch or HNSW operation fails.
    pub fn add(&mut self, doc_id: &str, vector: &[f32]) -> Result<(), VectorError> {
        if vector.len() != self.dimensions {
            return Err(VectorError::DimensionMismatch {
                expected: self.dimensions,
                got: vector.len(),
            });
        }

        if let Some(key) = self.id_map.get_key(doc_id) {
            // Replace: remove old vector, re-add with same key
            let _ = self
                .inner
                .remove(key)
                .map_err(|e| VectorError::HnswError(e.to_string()))?;
            self.inner
                .add(key, vector)
                .map_err(|e| VectorError::HnswError(e.to_string()))?;
        } else {
            let key = self.id_map.insert(doc_id);
            self.inner
                .reserve(self.id_map.len())
                .map_err(|e| VectorError::HnswError(e.to_string()))?;
            self.inner
                .add(key, vector)
                .map_err(|e| VectorError::HnswError(e.to_string()))?;
        }
        Ok(())
    }

    pub fn remove(&mut self, doc_id: &str) -> Result<(), VectorError> {
        let key = self
            .id_map
            .get_key(doc_id)
            .ok_or_else(|| VectorError::DocumentNotFound {
                doc_id: doc_id.to_owned(),
            })?;
        let _ = self
            .inner
            .remove(key)
            .map_err(|e| VectorError::HnswError(e.to_string()))?;
        self.id_map.remove_by_doc(doc_id);
        Ok(())
    }

    /// Search for k nearest neighbor vectors to the given query vector.
    ///
    /// Returns an empty vector if the index is empty.
    ///
    /// # Arguments
    ///
    /// * `query` - Query vector; must match the index's configured dimensions
    /// * `k` - Maximum number of results to return
    ///
    /// # Returns
    ///
    /// A vector of VectorSearchResult sorted by distance, or an error if dimensions mismatch or search fails.
    pub fn search(&self, query: &[f32], k: usize) -> Result<Vec<VectorSearchResult>, VectorError> {
        if query.len() != self.dimensions {
            return Err(VectorError::DimensionMismatch {
                expected: self.dimensions,
                got: query.len(),
            });
        }
        if self.id_map.is_empty() {
            return Ok(Vec::new());
        }
        let matches = self
            .inner
            .search(query, k)
            .map_err(|e| VectorError::HnswError(e.to_string()))?;
        let mut results = Vec::with_capacity(matches.keys.len());
        for (key, distance) in matches.keys.iter().zip(matches.distances.iter()) {
            if let Some(doc_id) = self.id_map.get_doc(*key) {
                results.push(VectorSearchResult {
                    doc_id: doc_id.to_owned(),
                    distance: *distance,
                });
            }
        }
        Ok(results)
    }

    /// Retrieve the vector associated with a document ID.
    ///
    /// # Arguments
    ///
    /// * `doc_id` - Unique string identifier for the document
    ///
    /// # Returns
    ///
    /// Ok(Some(vec)) if the document exists, Ok(None) if not found, or an error if retrieval fails.
    pub fn get(&self, doc_id: &str) -> Result<Option<Vec<f32>>, VectorError> {
        let Some(key) = self.id_map.get_key(doc_id) else {
            return Ok(None);
        };

        let mut vector = vec![0.0f32; self.dimensions];
        let matches = self
            .inner
            .get(key, &mut vector)
            .map_err(|e| VectorError::HnswError(e.to_string()))?;

        if matches == 0 {
            return Ok(None);
        }

        Ok(Some(vector))
    }

    pub fn len(&self) -> usize {
        self.id_map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.id_map.is_empty()
    }

    pub fn dimensions(&self) -> usize {
        self.dimensions
    }

    pub fn memory_usage(&self) -> usize {
        self.inner.memory_usage()
    }

    /// Persist the index and ID mappings to a directory on disk.
    ///
    /// Creates the directory if it does not exist. Writes the HNSW index to `index.usearch` and metadata to `id_map.json`.
    ///
    /// # Arguments
    ///
    /// * `dir` - Directory path where index files will be written
    ///
    /// # Returns
    ///
    /// Ok(()) on success, or an error if I/O or serialization fails.
    pub fn save(&self, dir: &Path) -> Result<(), VectorError> {
        std::fs::create_dir_all(dir)?;

        // Native usearch saves by pathname. Publish a new inode so readers and
        // snapshot hard links never observe a truncated or subsequently changed file.
        let temporary = tempfile::Builder::new()
            .prefix(SAVE_TEMP_PREFIX)
            .tempfile_in(dir)?;
        let temporary_path = temporary
            .path()
            .to_str()
            .ok_or_else(|| VectorError::InvalidPath(temporary.path().display().to_string()))?;
        self.inner
            .save(temporary_path)
            .map_err(|e| VectorError::HnswError(e.to_string()))?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(dir.join("index.usearch"))
            .map_err(|e| e.error)?;
        // Publish the ID map before the directory sync. Its atomic write
        // syncs this directory for both replacements; an earlier sync refusal
        // would leave new native keys paired with the previous ID map.
        let meta = PersistenceMeta {
            id_map: &self.id_map,
            dimensions: self.dimensions,
        };
        let meta_json = serde_json::to_string_pretty(&meta)
            .map_err(|e| VectorError::SerializationError(e.to_string()))?;
        crate::index::atomic_write_file(&dir.join("id_map.json"), meta_json.as_bytes())?;

        Ok(())
    }

    /// Startup only, before any save can own a temporary in this directory.
    pub(crate) fn cleanup_abandoned_saves(dir: &Path) -> std::io::Result<()> {
        match std::fs::symlink_metadata(dir) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let owned = name
                .to_str()
                .and_then(|name| name.strip_prefix(SAVE_TEMP_PREFIX))
                .is_some_and(|suffix| {
                    suffix.len() == 6 && suffix.bytes().all(|c| c.is_ascii_alphanumeric())
                });
            if owned && entry.file_type()?.is_file() {
                std::fs::remove_file(entry.path())?;
            }
        }
        crate::index::utils::sync_directory(dir)
    }

    /// Load a previously saved vector index from disk.
    ///
    /// Reads the HNSW data and ID mappings, handling empty indices gracefully.
    ///
    /// # Arguments
    ///
    /// * `dir` - Directory path containing `index.usearch` and `id_map.json`
    /// * `metric` - Distance metric to use (must match the original index for correct results)
    ///
    /// # Returns
    ///
    /// A loaded VectorIndex, or an error if files are missing or corrupted.
    pub fn load(dir: &Path, metric: MetricKind) -> Result<Self, VectorError> {
        let meta_path = dir.join("id_map.json");
        let meta_json = std::fs::read_to_string(&meta_path)?;
        let meta: OwnedPersistenceMeta = serde_json::from_str(&meta_json)
            .map_err(|e| VectorError::SerializationError(e.to_string()))?;

        let options = IndexOptions {
            dimensions: meta.dimensions,
            metric,
            quantization: ScalarKind::F32,
            connectivity: 0,
            expansion_add: 0,
            expansion_search: 0,
            multi: false,
        };
        let inner = Index::new(&options).map_err(|e| VectorError::HnswError(e.to_string()))?;
        inner
            .reserve(meta.id_map.len())
            .map_err(|e| VectorError::HnswError(e.to_string()))?;

        let index_path = dir.join("index.usearch");
        let index_path_str = index_path
            .to_str()
            .ok_or_else(|| VectorError::InvalidPath(format!("{}", index_path.display())))?;

        // Only load HNSW data if the index file has content (empty index saves a 0-byte file or may not exist)
        if index_path.exists() && std::fs::metadata(&index_path)?.len() > 0 {
            inner
                .load(index_path_str)
                .map_err(|e| VectorError::HnswError(e.to_string()))?;
        }

        Ok(Self {
            inner,
            id_map: meta.id_map,
            dimensions: meta.dimensions,
        })
    }
}

/// Serialization helper for save — borrows IdMap.
#[derive(Serialize)]
struct PersistenceMeta<'a> {
    id_map: &'a IdMap,
    dimensions: usize,
}

/// Deserialization helper for load — owns IdMap.
#[derive(Deserialize)]
struct OwnedPersistenceMeta {
    id_map: IdMap,
    dimensions: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── IdMap tests (2.3) ──

    #[test]
    fn test_insert_and_lookup() {
        let mut map = IdMap::new();
        let key = map.insert("doc1");
        assert_eq!(map.get_key("doc1"), Some(key));
        assert_eq!(map.get_doc(key), Some("doc1"));
        assert_eq!(map.len(), 1);
    }

    /// Verify removal of documents via both `remove_by_doc` and `remove_by_key` paths, ensuring bidirectional cleanup.
    #[test]
    fn test_remove() {
        let mut map = IdMap::new();
        let key = map.insert("doc1");
        let removed = map.remove_by_doc("doc1");
        assert_eq!(removed, Some(key));
        assert_eq!(map.get_key("doc1"), None);
        assert_eq!(map.get_doc(key), None);
        assert!(map.is_empty());

        // remove_by_key path
        let mut map2 = IdMap::new();
        let key2 = map2.insert("doc2");
        let removed_doc = map2.remove_by_key(key2);
        assert_eq!(removed_doc.as_deref(), Some("doc2"));
        assert!(map2.is_empty());
    }

    #[test]
    fn test_next_key_monotonic() {
        let mut map = IdMap::new();
        let k1 = map.insert("a");
        let k2 = map.insert("b");
        let k3 = map.insert("c");
        assert!(k1 < k2);
        assert!(k2 < k3);
    }

    #[test]
    fn test_roundtrip_serde() {
        let mut map = IdMap::new();
        map.insert("alpha");
        map.insert("beta");

        let json = serde_json::to_string(&map).unwrap();
        let restored: IdMap = serde_json::from_str(&json).unwrap();

        assert_eq!(restored.get_key("alpha"), map.get_key("alpha"));
        assert_eq!(restored.get_key("beta"), map.get_key("beta"));
        assert_eq!(restored.len(), 2);
    }

    #[test]
    fn test_get_or_reuse_key() {
        let mut map = IdMap::new();
        let k1 = map.insert("doc1");
        // Inserting the same doc_id should return the existing key
        let k2 = map.insert("doc1");
        assert_eq!(k1, k2);
        assert_eq!(map.len(), 1);
    }

    // ── VectorIndex tests (2.6) ──

    fn cos_metric() -> MetricKind {
        MetricKind::Cos
    }

    #[test]
    fn test_directory_sync_refusal_keeps_vector_save_retryable() {
        let root = tempfile::tempdir().unwrap();
        let mut vectors = VectorIndex::new(2, cos_metric()).unwrap();
        vectors.add("stored", &[1., 0.]).unwrap();
        vectors.save(root.path()).unwrap();
        vectors.add("tail", &[0., 1.]).unwrap();
        let fault = crate::index::fail_next_directory_sync_for_test(root.path());
        assert!(vectors.save(root.path()).is_err());
        assert!(fault.was_triggered());
        drop(fault);
        let mut retry = VectorIndex::load(root.path(), cos_metric()).unwrap();
        retry.add("tail", &[0.5, 0.5]).unwrap();
        assert_eq!(retry.get("stored").unwrap(), Some(vec![1., 0.]));
        assert_eq!(retry.get("tail").unwrap(), Some(vec![0.5, 0.5]));
        assert_eq!(retry.len(), 2);
        retry.save(root.path()).unwrap();
        let reopened = VectorIndex::load(root.path(), cos_metric()).unwrap();
        assert_eq!(reopened.get("stored").unwrap(), Some(vec![1., 0.]));
        assert_eq!(reopened.get("tail").unwrap(), Some(vec![0.5, 0.5]));
        assert_eq!(reopened.len(), 2);
    }

    #[test]
    fn test_new_creates_empty_index() {
        let idx = VectorIndex::new(3, cos_metric()).unwrap();
        assert!(idx.is_empty());
        assert_eq!(idx.len(), 0);
        assert_eq!(idx.dimensions(), 3);
    }

    #[test]
    fn test_add_and_search() {
        let mut idx = VectorIndex::new(3, cos_metric()).unwrap();
        idx.add("doc1", &[1.0, 0.0, 0.0]).unwrap();
        idx.add("doc2", &[0.0, 1.0, 0.0]).unwrap();
        assert_eq!(idx.len(), 2);

        let results = idx.search(&[1.0, 0.0, 0.0], 1).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].doc_id, "doc1");
    }

    #[test]
    fn test_get_existing_and_missing_vector() {
        let mut idx = VectorIndex::new(3, cos_metric()).unwrap();
        idx.add("doc1", &[1.0, 0.0, 0.0]).unwrap();

        let found = idx.get("doc1").unwrap().unwrap();
        assert_eq!(found, vec![1.0, 0.0, 0.0]);

        assert!(idx.get("missing").unwrap().is_none());
    }

    /// Verify that adding a vector under an existing doc ID replaces the old vector while reusing its internal key.
    #[test]
    fn test_add_duplicate_doc_replaces() {
        let mut idx = VectorIndex::new(3, cos_metric()).unwrap();
        let key1 = {
            idx.add("doc1", &[1.0, 0.0, 0.0]).unwrap();
            idx.id_map.get_key("doc1").unwrap()
        };
        // Replace with different vector, key should be reused
        idx.add("doc1", &[0.0, 1.0, 0.0]).unwrap();
        let key2 = idx.id_map.get_key("doc1").unwrap();
        assert_eq!(key1, key2, "key should be reused on replace");
        assert_eq!(idx.len(), 1);

        // Search should find updated vector
        let results = idx.search(&[0.0, 1.0, 0.0], 1).unwrap();
        assert_eq!(results[0].doc_id, "doc1");
    }

    #[test]
    fn test_remove_doc() {
        let mut idx = VectorIndex::new(3, cos_metric()).unwrap();
        idx.add("doc1", &[1.0, 0.0, 0.0]).unwrap();
        idx.remove("doc1").unwrap();
        assert!(idx.is_empty());
    }

    #[test]
    fn test_remove_nonexistent_returns_error() {
        let mut idx = VectorIndex::new(3, cos_metric()).unwrap();
        let err = idx.remove("ghost").unwrap_err();
        match err {
            VectorError::DocumentNotFound { doc_id } => assert_eq!(doc_id, "ghost"),
            other => panic!("expected DocumentNotFound, got: {other}"),
        }
    }

    #[test]
    fn test_search_empty_index() {
        let idx = VectorIndex::new(3, cos_metric()).unwrap();
        let results = idx.search(&[1.0, 0.0, 0.0], 5).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn test_dimension_mismatch_on_add() {
        let mut idx = VectorIndex::new(3, cos_metric()).unwrap();
        let err = idx.add("doc1", &[1.0, 0.0]).unwrap_err();
        match err {
            VectorError::DimensionMismatch { expected, got } => {
                assert_eq!(expected, 3);
                assert_eq!(got, 2);
            }
            other => panic!("expected DimensionMismatch, got: {other}"),
        }
    }

    #[test]
    fn test_dimension_mismatch_on_search() {
        let idx = VectorIndex::new(3, cos_metric()).unwrap();
        let err = idx.search(&[1.0], 1).unwrap_err();
        match err {
            VectorError::DimensionMismatch { expected, got } => {
                assert_eq!(expected, 3);
                assert_eq!(got, 1);
            }
            other => panic!("expected DimensionMismatch, got: {other}"),
        }
    }

    // ── Persistence tests (2.16) ──

    /// Verify that saved indices load correctly with preserved document count, dimensions, and search results.
    #[test]
    fn test_save_and_load_roundtrip() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("vec_idx");

        let mut idx = VectorIndex::new(3, cos_metric()).unwrap();
        idx.add("doc1", &[1.0, 0.0, 0.0]).unwrap();
        idx.add("doc2", &[0.0, 1.0, 0.0]).unwrap();
        idx.save(&dir).unwrap();

        let loaded = VectorIndex::load(&dir, cos_metric()).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.dimensions(), 3);

        let results = loaded.search(&[1.0, 0.0, 0.0], 1).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].doc_id, "doc1");
    }

    #[test]
    fn saved_vectors_remain_whole_for_concurrent_and_pinned_readers() {
        use std::sync::{Arc, Barrier};
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("index/vectors");
        let pinned = tmp.path().join("pinned");
        std::fs::create_dir(&pinned).unwrap();
        let mut index = VectorIndex::new(3, cos_metric()).unwrap();
        index.add("doc", &[1.0, 0.0, 0.0]).unwrap();
        index.save(&dir).unwrap();
        for name in ["index.usearch", "id_map.json"] {
            std::fs::hard_link(dir.join(name), pinned.join(name)).unwrap();
        }
        let barrier = Arc::new(Barrier::new(2));
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut observed = Vec::new();
                for _ in 0..64 {
                    barrier.wait();
                    observed.push(
                        VectorIndex::load(&dir, cos_metric()).and_then(|loaded| loaded.get("doc")),
                    );
                    barrier.wait();
                }
                observed
            });
            let mut pinned_vectors = Vec::new();
            for i in 0..64 {
                let vector = if i % 2 == 0 {
                    [0.0, 1.0, 0.0]
                } else {
                    [1.0, 0.0, 0.0]
                };
                index.add("doc", &vector).unwrap();
                barrier.wait();
                index.save(&dir).unwrap();
                barrier.wait();
                pinned_vectors.push(
                    VectorIndex::load(&pinned, cos_metric())
                        .unwrap()
                        .get("doc")
                        .unwrap(),
                );
            }
            for vector in reader.join().unwrap() {
                let vector = vector.unwrap().unwrap();
                assert!(vector == [1.0, 0.0, 0.0] || vector == [0.0, 1.0, 0.0]);
            }
            for vector in pinned_vectors {
                assert_eq!(
                    vector,
                    Some(vec![1.0, 0.0, 0.0]),
                    "a saved inode must never be overwritten"
                );
            }
        });
    }

    #[test]
    fn abandoned_vector_save_is_excluded_from_staging_and_cleaned_at_startup() {
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tmp.path().join("index");
        let dir = tenant.join("vectors");
        let mut index = VectorIndex::new(3, cos_metric()).unwrap();
        index.add("doc", &[1.0, 0.0, 0.0]).unwrap();
        index.save(&dir).unwrap();
        let leftover = dir.join(".tmp-index-usearch-Ab12Cd");
        std::fs::write(&leftover, b"incomplete").unwrap();
        let unrelated = dir.join(".tmp-index-usearch-not-owned");
        std::fs::write(&unrelated, b"keep").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&unrelated, dir.join(".tmp-index-usearch-Ef34Gh")).unwrap();
        let stage = crate::index::snapshot::stage_ha_snapshot(&tenant).unwrap();
        assert!(!stage
            .path()
            .join("vectors/.tmp-index-usearch-Ab12Cd")
            .exists());
        assert!(leftover.exists(), "staging does not own live temporaries");
        crate::index::snapshot::cleanup_ha_work_files(tmp.path()).unwrap();
        assert!(!leftover.exists());
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep");
        #[cfg(unix)]
        assert!(dir.join(".tmp-index-usearch-Ef34Gh").is_symlink());
        assert_eq!(
            VectorIndex::load(&dir, cos_metric())
                .unwrap()
                .get("doc")
                .unwrap(),
            Some(vec![1.0, 0.0, 0.0])
        );
    }

    #[test]
    fn test_load_nonexistent_path_returns_error() {
        let result = VectorIndex::load(Path::new("/nonexistent/path"), cos_metric());
        assert!(result.is_err());
    }

    #[test]
    fn test_save_load_empty_index() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("empty_idx");

        let idx = VectorIndex::new(4, cos_metric()).unwrap();
        idx.save(&dir).unwrap();

        let loaded = VectorIndex::load(&dir, cos_metric()).unwrap();
        assert!(loaded.is_empty());
        assert_eq!(loaded.dimensions(), 4);
    }
}
