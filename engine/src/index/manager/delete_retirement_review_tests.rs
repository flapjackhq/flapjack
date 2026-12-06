//! Deletion drains actual work before retiring the live directory.
use super::*;
use tantivy::directory::{
    error::{DeleteError, LockError, OpenReadError, OpenWriteError},
    Directory, DirectoryLock, FileHandle, Lock, MmapDirectory, WatchCallback, WatchHandle,
    WritePtr,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_review_waits_for_in_flight_commit_before_rename() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let name = "delete-active-commit";
    manager.create_tenant(name).unwrap();
    let (entered, entering) = mpsc::channel();
    let (resume, resuming) = mpsc::channel();
    let resuming = std::sync::Mutex::new(resuming);
    let _hook = crate::index::write_queue::set_before_tantivy_commit_hook_for_test(
        name,
        Arc::new(move |_| {
            entered.send(()).unwrap();
            resuming
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(20))
                .unwrap();
        }),
    );
    let task = manager
        .add_documents(name, vec![write_queue_test_document("last", "accepted")])
        .unwrap();
    entering.recv_timeout(Duration::from_secs(10)).unwrap();
    let m = Arc::clone(&manager);
    let mut delete = tokio::spawn(async move { m.delete_tenant(&name.to_owned()).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut delete)
            .await
            .is_err()
    );
    assert!(root.path().join(name).is_dir());
    assert!(
        !crate::index::write_queue::writer_lifecycle_test_events(name)
            .iter()
            .any(|event| event.phase == "manager_delete_publication")
    );
    resume.send(()).unwrap();
    delete.await.unwrap().unwrap();
    assert_eq!(
        manager.get_task(&task.id).unwrap().status,
        TaskStatus::Succeeded
    );
    assert_quiescence_before_publication(name, "manager_delete_publication");
    assert!(!root.path().join(name).exists());
    manager.graceful_shutdown().await;
}

/// Delegate to real disk, pausing only a real Tantivy merge thread's first
/// output file. No production merge-policy or shutdown behavior is replaced.
#[derive(Clone)]
struct HeldMergeDirectory {
    inner: MmapDirectory,
    entered: mpsc::Sender<()>,
    resume: Arc<std::sync::Mutex<mpsc::Receiver<()>>>,
    held: Arc<AtomicBool>,
}

impl std::fmt::Debug for HeldMergeDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("HeldMergeDirectory")
            .field(&self.inner)
            .finish()
    }
}

impl Directory for HeldMergeDirectory {
    fn get_file_handle(
        &self,
        path: &Path,
    ) -> std::result::Result<Arc<dyn FileHandle>, OpenReadError> {
        self.inner.get_file_handle(path)
    }
    fn delete(&self, path: &Path) -> std::result::Result<(), DeleteError> {
        self.inner.delete(path)
    }
    fn exists(&self, path: &Path) -> std::result::Result<bool, OpenReadError> {
        self.inner.exists(path)
    }
    fn open_write(&self, path: &Path) -> std::result::Result<WritePtr, OpenWriteError> {
        if std::thread::current()
            .name()
            .is_some_and(|name| name.starts_with("merge_thread_"))
            && !self.held.swap(true, AtomicOrdering::SeqCst)
        {
            self.entered.send(()).unwrap();
            self.resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
        }
        self.inner.open_write(path)
    }
    fn atomic_read(&self, path: &Path) -> std::result::Result<Vec<u8>, OpenReadError> {
        self.inner.atomic_read(path)
    }
    fn atomic_write(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        self.inner.atomic_write(path, data)
    }
    fn sync_directory(&self) -> std::io::Result<()> {
        self.inner.sync_directory()
    }
    fn acquire_lock(&self, lock: &Lock) -> std::result::Result<DirectoryLock, LockError> {
        self.inner.acquire_lock(lock)
    }
    fn watch(&self, callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        self.inner.watch(callback)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_review_waits_for_running_merge_before_rename() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let name = "delete-active-merge";
    manager.create_tenant(name).unwrap();
    let path = root.path().join(name);
    let (entered, entering) = mpsc::channel();
    let (resume, resuming) = mpsc::channel();
    let directory = HeldMergeDirectory {
        inner: MmapDirectory::open(&path).unwrap(),
        entered,
        resume: Arc::new(std::sync::Mutex::new(resuming)),
        held: Arc::new(AtomicBool::new(false)),
    };
    let mut index = Index::open(&path).unwrap();
    index.inner = tantivy::Index::open(directory).unwrap();
    Index::register_tokenizers(&index.inner, true, &[], "", &[], None);
    index.reader = index
        .inner
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()
        .unwrap();
    manager.cache_loaded_index(name, Arc::new(index));
    // Eight committed equal-sized segments trigger the production merge policy.
    for n in 0..8 {
        manager
            .add_documents_sync(
                name,
                vec![write_queue_test_document(&n.to_string(), "merge")],
            )
            .await
            .unwrap();
    }
    entering
        .recv_timeout(Duration::from_secs(10))
        .expect("a real merge must be writing its output");
    let m = Arc::clone(&manager);
    let mut delete = tokio::spawn(async move { m.delete_tenant(&name.to_owned()).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut delete)
            .await
            .is_err()
    );
    assert!(path.is_dir());
    assert!(
        !crate::index::write_queue::writer_lifecycle_test_events(name)
            .iter()
            .any(|event| event.phase == "manager_delete_publication")
    );
    resume.send(()).unwrap();
    delete.await.unwrap().unwrap();
    assert_quiescence_before_publication(name, "manager_delete_publication");
    assert!(!path.exists());
    manager.graceful_shutdown().await;
}

fn analytics_at(data_dir: PathBuf) -> AnalyticsConfig {
    AnalyticsConfig {
        enabled: true,
        data_dir,
        flush_interval_secs: 60,
        flush_size: 100,
        retention_days: 90,
    }
}

fn search_for(index: &str, query_id: &str) -> SearchEvent {
    SearchEvent {
        timestamp_ms: chrono::Utc::now().timestamp_millis(),
        query: "query".to_string(),
        query_id: Some(query_id.to_string()),
        index_name: index.to_string(),
        nb_hits: 1,
        processing_time_ms: 1,
        user_token: Some("user-1".to_string()),
        user_ip: None,
        filters: None,
        facets: None,
        analytics_tags: None,
        page: 0,
        hits_per_page: 20,
        has_results: true,
        country: None,
        region: None,
        experiment_id: None,
        variant_id: None,
        assignment_method: None,
    }
}

/// Seed one persisted analytics file the deletion must erase.
fn seed_old_analytics(config: &AnalyticsConfig, index: &str) {
    let searches = config
        .target_artifact_paths(index)
        .index_root
        .join("searches");
    std::fs::create_dir_all(&searches).unwrap();
    std::fs::write(searches.join("old-generation.parquet"), b"old").unwrap();
}

fn contains_file_named(dir: &Path, name: &str) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let path = entry.path();
            path.file_name().is_some_and(|file| file == name)
                || (path.is_dir() && contains_file_named(&path, name))
        })
    })
}

/// True once the background eraser has removed the retired index folder and
/// the old analytics file, wherever either was parked.
async fn old_generation_erased(data_dir: &Path, scan_root: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let retired_empty = std::fs::read_dir(data_dir.join(".retired_indexes"))
            .map_or(true, |mut entries| entries.next().is_none());
        if retired_empty && !contains_file_named(scan_root, "old-generation.parquet") {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_review_copy_or_move_onto_deleted_name_records_search_events() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let collector = AnalyticsCollector::new(analytics_at(root.path().join("analytics")));
    manager.set_analytics_collector(Arc::clone(&collector));
    for name in ["products", "copy-source", "move-source"] {
        manager.create_tenant(name).unwrap();
    }
    let products = "products".to_owned();

    manager.delete_tenant_for_request(&products).await.unwrap();
    manager
        .copy_index("copy-source", "products", None)
        .await
        .unwrap();
    collector.record_search(search_for("products", "after-copy"));
    let recorded_after_copy = collector.lookup_query_id("after-copy").is_some();

    manager.delete_tenant_for_request(&products).await.unwrap();
    manager.move_index("move-source", "products").await.unwrap();
    collector.record_search(search_for("products", "after-move"));
    let recorded_after_move = collector.lookup_query_id("after-move").is_some();

    assert_eq!(
        (recorded_after_copy, recorded_after_move),
        (true, true),
        "(copy, move) onto a deleted name must record its search events"
    );
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_review_failures_after_rename_neither_fail_delete_nor_block_recreate() {
    let mut outcomes = Vec::new();
    for (step, what) in [(1, "rename fsync"), (2, "analytics memory purge")] {
        let root = TempDir::new().unwrap();
        let manager = IndexManager::new(root.path());
        let config = analytics_at(root.path().join("analytics"));
        manager.set_analytics_collector(AnalyticsCollector::new(config.clone()));
        manager.create_tenant("products").unwrap();
        seed_old_analytics(&config, "products");
        manager.fail_after_post_retirement_step_for_test(step);

        let deleted = manager
            .delete_tenant_for_request(&"products".to_owned())
            .await;
        let recreated = manager.create_tenant("products");
        let erased = old_generation_erased(root.path(), root.path()).await;

        manager.graceful_shutdown().await;
        // (delete answered success, name re-created, old generation erased)
        outcomes.push((what, (deleted.is_ok(), recreated.is_ok(), erased)));
    }
    assert_eq!(
        outcomes,
        [
            ("rename fsync", (true, true, true)),
            ("analytics memory purge", (true, true, true)),
        ]
    );
}

/// `FLAPJACK_ANALYTICS_DIR` may sit on another filesystem than the data
/// directory. A test cannot mount one, so renames that cross the analytics
/// directory boundary fail with the kernel's cross-device error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_review_analytics_dir_on_another_filesystem_deletes_cleanly() {
    let root = TempDir::new().unwrap();
    let data = root.path().join("indexes");
    std::fs::create_dir_all(&data).unwrap();
    let manager = IndexManager::new(&data);
    let config = analytics_at(root.path().join("analytics"));
    let collector = AnalyticsCollector::new(config.clone());
    collector.place_on_separate_filesystem_for_test();
    manager.set_analytics_collector(collector);
    manager.create_tenant("products").unwrap();
    seed_old_analytics(&config, "products");

    manager
        .delete_tenant_for_request(&"products".to_owned())
        .await
        .expect("delete with a separately mounted analytics directory");

    assert!(!data.join("products").exists());
    assert!(!config.target_artifact_paths("products").index_root.exists());
    assert!(old_generation_erased(&data, root.path()).await);
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_review_recreated_name_analytics_proceed_while_old_tree_erases() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let config = analytics_at(root.path().join("analytics"));
    let collector = AnalyticsCollector::new(config.clone());
    manager.set_analytics_collector(Arc::clone(&collector));
    manager.create_tenant("products").unwrap();
    seed_old_analytics(&config, "products");
    let (entered, entering) = mpsc::channel();
    let (release, releasing) = mpsc::channel::<()>();
    let releasing = std::sync::Mutex::new(releasing);
    collector.set_erase_hook_for_test(Arc::new(move || {
        let _ = entered.send(());
        let _ = releasing
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(20));
    }));

    manager
        .delete_tenant_for_request(&"products".to_owned())
        .await
        .unwrap();
    entering
        .recv_timeout(Duration::from_secs(10))
        .expect("the eraser must reach the old analytics tree");
    manager.create_tenant("products").unwrap();
    collector.record_search(search_for("products", "new-generation"));
    let flushing = Arc::clone(&collector);
    let write = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || flushing.flush_searches()),
    )
    .await;
    let read = tokio::time::timeout(
        Duration::from_secs(5),
        crate::analytics::AnalyticsQueryEngine::new(config.clone())
            .query_searches("products", "SELECT COUNT(*) AS count FROM searches"),
    )
    .await;
    release.send(()).unwrap();

    assert!(
        write.is_ok(),
        "the new index's analytics write waited for the old tree's erase"
    );
    let rows = read
        .expect("the new index's analytics read waited for the old tree's erase")
        .unwrap();
    assert_eq!(rows[0]["count"], serde_json::json!(1));
    assert!(old_generation_erased(root.path(), root.path()).await);
    manager.graceful_shutdown().await;
}

fn purge_pending(root: &Path, name: &str) -> bool {
    publication::analytics_purge_is_pending(
        root,
        &publication::PublicationTarget::new(name).unwrap(),
    )
    .unwrap()
}

/// A marker that could not be cleared stays on disk. The delete still answers
/// success; creating the name is refused until a DELETE retry (which answers
/// the missing-index 404) or a restart finishes the purge.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_review_marker_clear_failure_blocks_create_until_delete_retry() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let config = analytics_at(root.path().join("analytics"));
    manager.set_analytics_collector(AnalyticsCollector::new(config.clone()));
    manager.create_tenant("products").unwrap();
    seed_old_analytics(&config, "products");
    manager.fail_after_post_retirement_step_for_test(3);
    let products = "products".to_owned();

    manager.delete_tenant_for_request(&products).await.unwrap();
    assert!(purge_pending(root.path(), "products"));
    let blocked = manager.create_tenant("products").unwrap_err();
    assert!(
        blocked
            .to_string()
            .contains("blocked by pending analytics deletion"),
        "{blocked}"
    );
    let retry = manager.delete_tenant_for_request(&products).await;
    assert!(
        matches!(retry, Err(FlapjackError::TenantNotFound(_))),
        "{retry:?}"
    );
    assert!(!purge_pending(root.path(), "products"));
    manager.create_tenant("products").unwrap();
    assert!(old_generation_erased(root.path(), root.path()).await);
    manager.graceful_shutdown().await;
}

/// If the staged analytics cannot leave the per-name quarantine, the marker
/// stays so the name's own purge path erases it, under the name's lock; the
/// background eraser never touches the per-name path. Here the process
/// stops before any retry, with an erase that would also have failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_review_quarantine_retirement_failure_is_finished_at_restart() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let config = analytics_at(root.path().join("analytics"));
    let collector = AnalyticsCollector::new(config.clone());
    manager.set_analytics_collector(Arc::clone(&collector));
    manager.create_tenant("products").unwrap();
    seed_old_analytics(&config, "products");
    manager.fail_after_post_retirement_step_for_test(4);
    collector.fail_next_quarantine_remove_for_test();
    let products = "products".to_owned();

    let deleted = manager.delete_tenant_for_request(&products).await;
    let marker_kept = purge_pending(root.path(), "products");
    // Let the background eraser finish before the process stops.
    let _ = old_generation_erased(root.path(), &root.path().join(".retired_indexes")).await;
    manager.graceful_shutdown().await;
    drop(manager);

    let restored = IndexManager::new(root.path());
    restored.set_analytics_collector(AnalyticsCollector::new(config.clone()));
    restored.repair_publications_before_serve().unwrap();
    let quarantine_left = config.index_deletion_quarantine_path("products").exists();
    let marker_left = purge_pending(root.path(), "products");
    restored.create_tenant("products").unwrap();
    seed_old_analytics(&config, "products");
    let deleted_again = restored.delete_tenant_for_request(&products).await;

    // (delete answered, marker kept, per-name quarantine left after restart,
    //  marker left after restart, re-created name deleted)
    assert_eq!(
        (
            deleted.is_ok(),
            marker_kept,
            quarantine_left,
            marker_left,
            deleted_again.as_ref().map_err(ToString::to_string).err(),
        ),
        (true, true, false, false, None)
    );
    restored.graceful_shutdown().await;
}
