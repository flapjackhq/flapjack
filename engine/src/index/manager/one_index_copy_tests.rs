//! One open `Index` per index name. The write queue commits through an index
//! and reloads only that index's reader, so reads must be served from the same
//! one: a second open copy never sees a commit made after it was opened.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::mpsc;
use std::time::Duration;

fn record(id: &str) -> Document {
    Document::from_json(&serde_json::json!({"objectID": id, "title": format!("record {id}")}))
        .unwrap()
}

/// What a client sees after its task reads published: getObject and a search.
fn assert_visible(manager: &IndexManager, tenant: &str, id: &str) {
    assert!(
        manager.get_document(tenant, id).unwrap().is_some(),
        "getObject must return published record {id}"
    );
    let hits = manager.search(tenant, id, None, None, 10).unwrap();
    assert!(
        hits.documents.iter().any(|hit| hit.document.id == id),
        "search must return published record {id}"
    );
}

/// The invariant itself: the index reads are served from is the write queue's.
fn one_open_copy(manager: &IndexManager, tenant: &str) -> bool {
    let cached = manager
        .loaded
        .get(tenant)
        .map(|index| Arc::clone(index.value()))
        .expect("the index must be cached");
    let queued = manager
        .write_queues
        .get(tenant)
        .map(|queue| Arc::clone(&queue.index))
        .expect("the index must have a write queue");
    Arc::ptr_eq(&cached, &queued)
}

fn assert_one_open_copy(manager: &IndexManager, tenant: &str) {
    assert!(
        one_open_copy(manager, tenant),
        "reads and the write queue must share one open index"
    );
}

async fn wait_published(manager: &IndexManager, task_id: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match manager.get_task(task_id).unwrap().status {
            TaskStatus::Succeeded => return,
            TaskStatus::Failed(message) => panic!("task {task_id} failed: {message}"),
            TaskStatus::Enqueued | TaskStatus::Processing => {}
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "task {task_id} never published"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// A write's reopen and a read's reopen overlap after the cached index was
/// cleared: the read pauses after opening its copy, before publishing it, while
/// the write asks for the index. Afterwards every published write is readable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_and_read_reopening_together_after_eviction_share_one_index() {
    let root = tempfile::TempDir::new().unwrap();
    let manager = Arc::new(IndexManager::new(root.path()));
    let tenant = "one_copy_reopen_race";
    manager.create_tenant(tenant).unwrap();
    manager
        .add_documents_sync(tenant, vec![record("seed")])
        .await
        .unwrap();
    // As a scoped copy does to its source: drain the queue, clear the cache.
    drop(manager.quiesce_tenant(&tenant.to_string()).await.unwrap());
    assert!(!manager.loaded.contains_key(tenant));
    assert!(!manager.write_queues.contains_key(tenant));

    let (paused_tx, paused_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = std::sync::Mutex::new(release_rx);
    let calls = AtomicUsize::new(0);
    let hook = IndexManager::set_load_write_queue_checkpoint_hook_for_test(move |loaded| {
        if loaded == tenant && calls.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
            paused_tx.send(()).unwrap();
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }
    });

    let runtime = tokio::runtime::Handle::current();
    let reader = {
        let manager = Arc::clone(&manager);
        let runtime = runtime.clone();
        std::thread::spawn(move || {
            let _entered = runtime.enter();
            manager.get_document(tenant, "seed").unwrap()
        })
    };
    paused_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the read must pause after opening its index");

    let writer = {
        let manager = Arc::clone(&manager);
        std::thread::spawn(move || {
            let _entered = runtime.enter();
            manager.create_tenant_with_cause(tenant, CreateCause::WriteTarget)
        })
    };
    // The write either finishes its own reopen now, or waits for the read's
    // reopen on the per-index load lock (the read holds one clone of it, the
    // registry another; a waiting write holds a third).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let write_reopen_settled = || {
        writer.is_finished()
            || manager
                .tenant_load_locks
                .get(tenant)
                .is_some_and(|lock| Arc::strong_count(lock.value()) > 2)
    };
    while !write_reopen_settled() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the write's reopen neither finished nor waited for the read's"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    release_tx.send(()).unwrap();
    assert!(reader.join().unwrap().is_some());
    writer.join().unwrap().unwrap();
    drop(hook);
    assert_one_open_copy(&manager, tenant);

    manager
        .add_documents_sync(tenant, vec![record("after")])
        .await
        .unwrap();
    assert_visible(&manager, tenant, "after");
    for i in 0..20 {
        let id = format!("more{i}");
        manager
            .add_documents_sync(tenant, vec![record(&id)])
            .await
            .unwrap();
        assert_visible(&manager, tenant, &id);
    }
    manager.graceful_shutdown().await;
}

/// A write that read the cached index before a quiesce and is admitted after
/// it starts the new write queue on that index. The next read must serve the
/// queue's index, not open a second copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_admitted_after_eviction_shares_its_index_with_the_next_read() {
    let root = tempfile::TempDir::new().unwrap();
    let manager = Arc::new(IndexManager::new(root.path()));
    let tenant = "one_copy_admission_race";
    manager.create_tenant(tenant).unwrap();
    manager
        .add_documents_sync(tenant, vec![record("seed")])
        .await
        .unwrap();

    let (captured_tx, captured_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = std::sync::Mutex::new(release_rx);
    let calls = AtomicUsize::new(0);
    let hook =
        IndexManager::set_write_admission_checkpoint_hook_for_test(move |admitted, checkpoint| {
            if admitted == tenant
                && checkpoint == WriteAdmissionCheckpoint::Captured
                && calls.fetch_add(1, AtomicOrdering::SeqCst) == 0
            {
                captured_tx.send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
        });
    let writer = {
        let manager = Arc::clone(&manager);
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let _entered = runtime.enter();
            manager.add_documents(tenant, vec![record("late")])
        })
    };
    captured_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the write must pause after resolving its index");
    drop(manager.quiesce_tenant(&tenant.to_string()).await.unwrap());
    assert!(!manager.loaded.contains_key(tenant));
    release_tx.send(()).unwrap();
    let task = writer.join().unwrap().unwrap();
    drop(hook);
    wait_published(&manager, &task.id).await;
    assert_visible(&manager, tenant, "late");
    assert_one_open_copy(&manager, tenant);

    manager
        .add_documents_sync(tenant, vec![record("next")])
        .await
        .unwrap();
    assert_visible(&manager, tenant, "next");
    manager.graceful_shutdown().await;
}

/// The product-level race: a scoped settings copy clears its source's cached
/// index, then one write and one search reopen the source at the same moment.
/// Each write's record must be readable once its task reads published.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scoped_settings_copy_then_concurrent_write_and_search_keep_writes_readable() {
    const ITERATIONS: usize = 200;
    let root = tempfile::TempDir::new().unwrap();
    let manager = Arc::new(IndexManager::new(root.path()));
    let source = "copy_race_source";
    manager.create_tenant(source).unwrap();
    manager
        .add_documents_sync(source, vec![record("seed")])
        .await
        .unwrap();

    let mut missing = Vec::new();
    let mut split = Vec::new();
    for i in 0..ITERATIONS {
        // A destination without meta.json takes the copy path that quiesces
        // the source, as in the observed failure.
        let destination = format!("copy_race_destination_{i}");
        manager
            .copy_index_from_request(source, &destination, Some(&["settings".to_string()]), None)
            .await
            .unwrap();
        assert!(!manager.loaded.contains_key(source));

        let start = Arc::new(std::sync::Barrier::new(2));
        let id = format!("probe{i}");
        let write = {
            let manager = Arc::clone(&manager);
            let start = Arc::clone(&start);
            let id = id.clone();
            tokio::task::spawn_blocking(move || {
                start.wait();
                manager.create_tenant_with_cause(source, CreateCause::WriteTarget)?;
                manager.add_documents(source, vec![record(&id)])
            })
        };
        let search = {
            let manager = Arc::clone(&manager);
            tokio::task::spawn_blocking(move || {
                start.wait();
                manager.search(source, "", None, None, 1)
            })
        };
        let task = write.await.unwrap().unwrap();
        search.await.unwrap().unwrap();
        wait_published(&manager, &task.id).await;
        if manager.get_document(source, &id).unwrap().is_none() {
            missing.push(i);
        }
        if !one_open_copy(&manager, source) {
            split.push(i);
        }
    }
    assert!(
        missing.is_empty() && split.is_empty(),
        "published records missing from getObject in iterations {missing:?}; \
         reads and the write queue held different index copies in iterations {split:?}"
    );
    manager.graceful_shutdown().await;
}

/// Pause once at a named `cache_load_checkpoint` of this manager; returns the
/// hook guard, a receiver that fires when paused, and the release sender.
fn pause_once_at(
    manager: &IndexManager,
    tenant: &'static str,
    point: &'static str,
) -> (impl Drop, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (paused_tx, paused_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = std::sync::Mutex::new(release_rx);
    let fired = std::sync::atomic::AtomicBool::new(false);
    let hook = manager.set_configuration_load_hook_for_test(Arc::new(move |name, kind| {
        if name == tenant && kind == point && !fired.swap(true, AtomicOrdering::SeqCst) {
            paused_tx.send(()).unwrap();
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }
    }));
    (hook, paused_rx, release_tx)
}

/// A read cold-loads a brand-new index while its creator is between writing
/// the tree and publishing it. The creator must not publish a second copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_cold_loading_a_new_index_during_its_creation_shares_one_index() {
    let root = tempfile::TempDir::new().unwrap();
    let manager = Arc::new(IndexManager::new(root.path()));
    let tenant = "one_copy_new_index";
    let (hook, paused, release) = pause_once_at(&manager, tenant, "new-tree");
    let creator = {
        let manager = Arc::clone(&manager);
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let _entered = runtime.enter();
            manager.create_tenant_with_cause(tenant, CreateCause::WriteTarget)
        })
    };
    paused
        .recv_timeout(Duration::from_secs(5))
        .expect("the creator must pause after writing the new tree");
    // The tree is complete on disk: a concurrent first write loads it, and
    // waits for the creator's load lock.
    let write = {
        let manager = Arc::clone(&manager);
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let _entered = runtime.enter();
            manager.add_documents(tenant, vec![record("first")])
        })
    };
    finished_or_waiting_on_load_lock(&manager, tenant, &write).await;
    release.send(()).unwrap();
    creator.join().unwrap().unwrap();
    let task = write.join().unwrap().unwrap();
    wait_published(&manager, &task.id).await;
    drop(hook);
    assert_visible(&manager, tenant, "first");
    manager
        .add_documents_sync(tenant, vec![record("second")])
        .await
        .unwrap();
    assert_visible(&manager, tenant, "second");
    assert_one_open_copy(&manager, tenant);
    manager.graceful_shutdown().await;
}

/// Concurrent first writes and reads to brand-new indexes: every write whose
/// task reads published is readable at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_writes_and_reads_to_new_indexes_keep_writes_readable() {
    const INDEXES: usize = 50;
    const WRITERS: usize = 2;
    const READERS: usize = 2;
    let root = tempfile::TempDir::new().unwrap();
    let manager = Arc::new(IndexManager::new(root.path()));
    let mut missing = Vec::new();
    let mut refused = 0;
    for i in 0..INDEXES {
        let tenant: &'static str = Box::leak(format!("one_copy_fresh_{i}").into_boxed_str());
        let start = Arc::new(std::sync::Barrier::new(WRITERS + READERS));
        let mut writes = Vec::new();
        for w in 0..WRITERS {
            let manager = Arc::clone(&manager);
            let start = Arc::clone(&start);
            writes.push(tokio::task::spawn_blocking(move || {
                start.wait();
                let id = format!("w{w}");
                manager.create_tenant_with_cause(tenant, CreateCause::WriteTarget)?;
                manager
                    .add_documents(tenant, vec![record(&id)])
                    .map(|task| (id, task))
            }));
        }
        let mut reads = Vec::new();
        for _ in 0..READERS {
            let manager = Arc::clone(&manager);
            let start = Arc::clone(&start);
            reads.push(tokio::task::spawn_blocking(move || {
                start.wait();
                // Read as soon as the folder exists, racing the creator.
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while std::time::Instant::now() < deadline {
                    match manager.get_document(tenant, "w0") {
                        Err(FlapjackError::TenantNotFound(_)) => std::hint::spin_loop(),
                        _ => return,
                    }
                }
            }));
        }
        for read in reads {
            read.await.unwrap();
        }
        let mut refused_here = 0;
        for write in writes {
            match write.await.unwrap() {
                Ok((id, task)) => {
                    wait_published(&manager, &task.id).await;
                    if manager.get_document(tenant, &id).unwrap().is_none() {
                        missing.push(format!("{tenant}/{id}"));
                    }
                }
                // A second creator can see the folder before the first has
                // written meta.json, or lose the race to create it. It is told
                // to retry (503, Retry-After 1); nothing else is a clean refusal.
                Err(FlapjackError::IndexPaused(_)) => refused_here += 1,
                Err(other) => panic!("{tenant}: write refused with {other:?}, not IndexPaused"),
            }
        }
        // Only a second creator is refused: the first creator always lands.
        assert!(
            refused_here < WRITERS,
            "{tenant}: all {WRITERS} writes refused"
        );
        refused += refused_here;
    }
    println!(
        "new-index race: {refused} of {} writes refused",
        INDEXES * WRITERS
    );
    assert!(
        missing.is_empty(),
        "published records missing from getObject: {missing:?}"
    );
    manager.graceful_shutdown().await;
}

/// A write resolves its index, the index is deleted and created again, then
/// the write is admitted. It must fail cleanly or land in the new index.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_spanning_delete_and_recreate_fails_cleanly_or_lands_in_the_new_index() {
    let root = tempfile::TempDir::new().unwrap();
    let manager = Arc::new(IndexManager::new(root.path()));
    let tenant = "one_copy_recreated";
    manager.create_tenant(tenant).unwrap();
    manager
        .add_documents_sync(tenant, vec![record("seed")])
        .await
        .unwrap();
    let (hook, paused, release) = pause_once_at(&manager, tenant, "write-resolved");
    let writer = {
        let manager = Arc::clone(&manager);
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let _entered = runtime.enter();
            manager.add_documents(tenant, vec![record("late")])
        })
    };
    paused
        .recv_timeout(Duration::from_secs(5))
        .expect("the write must pause after resolving its index");
    manager.delete_tenant(&tenant.to_string()).await.unwrap();
    manager.create_tenant(tenant).unwrap();
    release.send(()).unwrap();
    match writer.join().unwrap() {
        Ok(task) => {
            wait_published(&manager, &task.id).await;
            assert_visible(&manager, tenant, "late");
        }
        Err(error) => assert!(
            matches!(
                error,
                FlapjackError::IndexPaused(_) | FlapjackError::TenantNotFound(_)
            ),
            "a write spanning delete and re-create must fail cleanly, got {error:?}"
        ),
    }
    drop(hook);
    assert!(manager.get_document(tenant, "seed").unwrap().is_none());
    manager
        .add_documents_sync(tenant, vec![record("next")])
        .await
        .unwrap();
    assert_visible(&manager, tenant, "next");
    assert_one_open_copy(&manager, tenant);
    manager.graceful_shutdown().await;
}

/// A write resolves the destination's index, a COPY or MOVE replaces the
/// destination, then the write is admitted. Reads see it, tokenized with the
/// replacement's settings, and nothing serves the pre-replacement copy.
async fn write_spanning_replacement(replace: &'static str) {
    let root = tempfile::TempDir::new().unwrap();
    let manager = Arc::new(IndexManager::new(root.path()));
    let (source, destination) = ("one_copy_swap_source", "one_copy_swap_destination");
    manager.create_tenant(source).unwrap();
    manager.create_tenant(destination).unwrap();
    // The replacement indexes '#' and '+' as characters; the old copy does not.
    IndexSettings {
        separators_to_index: "#+".to_string(),
        ..IndexSettings::default()
    }
    .save(root.path().join(source).join("settings.json"))
    .unwrap();
    manager.invalidate_settings_cache(source);
    manager.unload(&source.to_string()).unwrap();
    let plain = Document::from_json(&serde_json::json!({"objectID":"plain","title":"C"})).unwrap();
    manager
        .add_documents_sync(source, vec![plain])
        .await
        .unwrap();
    manager
        .add_documents_sync(destination, vec![record("old")])
        .await
        .unwrap();
    let stale = manager.get_or_load(destination).unwrap();

    let (hook, paused, release) = pause_once_at(&manager, destination, "write-resolved");
    let writer = {
        let manager = Arc::clone(&manager);
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let _entered = runtime.enter();
            let late =
                Document::from_json(&serde_json::json!({"objectID":"late","title":"C#"})).unwrap();
            manager.add_documents(destination, vec![late])
        })
    };
    paused
        .recv_timeout(Duration::from_secs(5))
        .expect("the write must pause after resolving its index");
    match replace {
        "copy" => {
            manager.copy_index(source, destination, None).await.unwrap();
        }
        "move" => {
            manager.move_index(source, destination).await.unwrap();
        }
        _ => unreachable!(),
    }
    release.send(()).unwrap();
    let task = writer
        .join()
        .unwrap()
        .expect("a write admitted after the replacement lands in the destination");
    drop(hook);
    wait_published(&manager, &task.id).await;
    assert!(manager.get_document(destination, "late").unwrap().is_some());
    let hits = manager
        .search_with_options(
            destination,
            "C#",
            &SearchOptions {
                limit: 10,
                query_type: Some("prefixNone"),
                ..SearchOptions::default()
            },
        )
        .unwrap();
    let ids: Vec<&str> = hits
        .documents
        .iter()
        .map(|hit| hit.document.id.as_str())
        .collect();
    assert!(
        ids.contains(&"late") && !ids.contains(&"plain"),
        "the write must be indexed with the replacement's separators, got {ids:?}"
    );
    assert_one_open_copy(&manager, destination);
    let cached = manager.get_or_load(destination).unwrap();
    assert!(
        !Arc::ptr_eq(&cached, &stale),
        "the pre-replacement copy must not be served"
    );
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_spanning_a_copy_replacement_uses_the_replaced_destination() {
    write_spanning_replacement("copy").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_spanning_a_move_replacement_uses_the_replaced_destination() {
    write_spanning_replacement("move").await;
}

/// A worker that exited (as after a failed commit) keeps refusing writes until
/// restart recovery, and a load never adopts its index: reads get a fresh copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn load_after_its_worker_exited_opens_a_fresh_copy_and_writes_stay_refused() {
    let root = tempfile::TempDir::new().unwrap();
    let manager = Arc::new(IndexManager::new(root.path()));
    let tenant = "one_copy_dead_worker";
    manager.create_tenant(tenant).unwrap();
    manager
        .add_documents_sync(tenant, vec![record("seed")])
        .await
        .unwrap();
    let dead = manager
        .write_queues
        .get(tenant)
        .map(|queue| Arc::clone(&queue.index))
        .unwrap();
    assert!(manager.abort_tenant_write_task_for_test(tenant));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !manager
        .write_queues
        .get(tenant)
        .is_some_and(|queue| queue.sender.is_closed())
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "worker never exited"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    manager.unload_tenant(tenant);
    assert_visible(&manager, tenant, "seed");
    assert!(!Arc::ptr_eq(&manager.get_or_load(tenant).unwrap(), &dead));
    assert!(matches!(
        manager.add_documents(tenant, vec![record("refused")]),
        Err(FlapjackError::QueueFull)
    ));
    assert!(manager.get_document(tenant, "refused").unwrap().is_none());
}

/// Start a create on another thread with the runtime entered.
fn spawn_create(
    manager: &Arc<IndexManager>,
    tenant: &'static str,
) -> std::thread::JoinHandle<Result<()>> {
    let manager = Arc::clone(manager);
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        let _entered = runtime.enter();
        manager.create_tenant_with_cause(tenant, CreateCause::WriteTarget)
    })
}

/// Wait until `create` has finished or holds a clone of the index's load lock
/// beyond the registry's and the paused creator's: it is then queued on it.
async fn finished_or_waiting_on_load_lock<T>(
    manager: &IndexManager,
    tenant: &str,
    caller: &std::thread::JoinHandle<T>,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let settled = || {
        caller.is_finished()
            || manager
                .tenant_load_locks
                .get(tenant)
                .is_some_and(|lock| Arc::strong_count(lock.value()) > 2)
    };
    while !settled() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the second caller neither finished nor waited"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// After both creates: one index, readable writes, one open copy.
async fn assert_created_and_working(manager: &IndexManager, tenant: &str) {
    manager
        .add_documents_sync(tenant, vec![record("first")])
        .await
        .unwrap();
    assert_visible(manager, tenant, "first");
    assert_one_open_copy(manager, tenant);
}

/// Creator 1 has made the new index's folder and not yet the index in it.
/// Creator 2 sees the folder: it waits for creator 1 instead of answering 5xx.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_creator_waits_for_a_creator_still_building_the_new_index() {
    let root = tempfile::TempDir::new().unwrap();
    let manager = Arc::new(IndexManager::new(root.path()));
    let tenant = "heal_building";
    let (hook, paused, release) = pause_once_at(&manager, tenant, "new-folder");
    let first = spawn_create(&manager, tenant);
    paused
        .recv_timeout(Duration::from_secs(5))
        .expect("creator 1 must pause after making the folder");
    assert!(root.path().join(tenant).is_dir());
    let second = spawn_create(&manager, tenant);
    finished_or_waiting_on_load_lock(&manager, tenant, &second).await;
    release.send(()).unwrap();
    first.join().unwrap().unwrap();
    second
        .join()
        .unwrap()
        .expect("a create racing the first creator must succeed, not 5xx");
    drop(hook);
    assert_created_and_working(&manager, tenant).await;
    manager.graceful_shutdown().await;
}

/// Creator 1 has found no folder and is about to build the index; creator 2
/// builds it first. Creator 1 then succeeds on the index creator 2 built.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn creator_that_lost_the_race_to_build_a_new_index_succeeds() {
    let root = tempfile::TempDir::new().unwrap();
    let manager = Arc::new(IndexManager::new(root.path()));
    let tenant = "heal_lost_race";
    let (hook, paused, release) = pause_once_at(&manager, tenant, "path-checked");
    let first = spawn_create(&manager, tenant);
    paused
        .recv_timeout(Duration::from_secs(5))
        .expect("creator 1 must pause after its path check");
    spawn_create(&manager, tenant).join().unwrap().unwrap();
    release.send(()).unwrap();
    first
        .join()
        .unwrap()
        .expect("the creator that lost the race must succeed, not 5xx");
    drop(hook);
    assert_created_and_working(&manager, tenant).await;
    manager.graceful_shutdown().await;
}

/// A creator failed after making the folder and before the index: nothing
/// else is in it. The next create builds the index there, and it survives a
/// restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn folder_abandoned_by_a_failed_creator_heals_on_the_next_create() {
    let root = tempfile::TempDir::new().unwrap();
    let tenant = "heal_abandoned";
    std::fs::create_dir_all(root.path().join(tenant)).unwrap();
    let manager = IndexManager::new(root.path());
    manager
        .create_tenant_with_cause(tenant, CreateCause::WriteTarget)
        .expect("an abandoned folder must heal");
    manager
        .add_documents_sync(tenant, vec![record("kept")])
        .await
        .unwrap();
    assert_visible(&manager, tenant, "kept");
    manager.graceful_shutdown().await;
    drop(manager);

    let reopened = IndexManager::new(root.path());
    assert_visible(&reopened, tenant, "kept");
    reopened.graceful_shutdown().await;
}

/// A folder without meta.json that holds someone's state (here a virtual
/// replica's settings.json) is not abandoned: a create is told to retry and
/// nothing is built into it.
#[tokio::test]
async fn folder_holding_state_without_an_index_is_not_rebuilt_by_a_create() {
    let root = tempfile::TempDir::new().unwrap();
    let tenant = "heal_virtual_replica";
    let folder = root.path().join(tenant);
    std::fs::create_dir_all(&folder).unwrap();
    IndexSettings {
        primary: Some("heal_primary".to_string()),
        ..IndexSettings::default()
    }
    .save(folder.join("settings.json"))
    .unwrap();
    let manager = IndexManager::new(root.path());
    let error = manager
        .create_tenant_with_cause(tenant, CreateCause::WriteTarget)
        .unwrap_err();
    assert!(
        matches!(error, FlapjackError::IndexPaused(_)),
        "got {error:?}"
    );
    assert!(!folder.join("meta.json").exists());
}

/// What a failed `Index::create` leaves (an atomic-write temporary and
/// Tantivy's lock file) is abandoned: the next create heals the folder.
#[tokio::test]
async fn folder_holding_only_tantivy_residue_heals_on_the_next_create() {
    let root = tempfile::TempDir::new().unwrap();
    let tenant = "heal_residue";
    let folder = root.path().join(tenant);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(".tmpA1b2C3"), b"partial").unwrap();
    std::fs::write(folder.join(".tantivy-meta.lock"), b"").unwrap();
    let manager = IndexManager::new(root.path());
    manager
        .create_tenant_with_cause(tenant, CreateCause::WriteTarget)
        .expect("a folder holding only Tantivy residue must heal");
    assert!(folder.join("meta.json").exists());
    manager.graceful_shutdown().await;
}

/// A folder holding a directory (here HA replace staging, `replace/`) is
/// someone's state, even with no file in it: nothing is built there.
#[tokio::test]
async fn folder_holding_a_directory_is_not_rebuilt_by_a_create() {
    let root = tempfile::TempDir::new().unwrap();
    let tenant = "heal_replace_staging";
    let folder = root.path().join(tenant);
    std::fs::create_dir_all(folder.join("replace")).unwrap();
    let manager = IndexManager::new(root.path());
    let error = manager
        .create_tenant_with_cause(tenant, CreateCause::WriteTarget)
        .unwrap_err();
    assert!(
        matches!(error, FlapjackError::IndexPaused(_)),
        "got {error:?}"
    );
    assert!(!folder.join("meta.json").exists());
}

/// A folder claimed for a later writer is not abandoned while the claim is
/// held. Once released, the name is free and a create builds it.
#[tokio::test]
async fn claimed_folder_is_not_rebuilt_until_its_claim_is_released() {
    let root = tempfile::TempDir::new().unwrap();
    let tenant = "heal_claimed";
    let folder = root.path().join(tenant);
    let manager = IndexManager::new(root.path());
    assert!(manager.claim_index_folder(tenant).unwrap());
    assert!(
        !manager.claim_index_folder(tenant).unwrap(),
        "a held name cannot be claimed twice"
    );
    let error = manager
        .create_tenant_with_cause(tenant, CreateCause::WriteTarget)
        .unwrap_err();
    assert!(
        matches!(error, FlapjackError::IndexPaused(_)),
        "got {error:?}"
    );
    assert!(!folder.join("meta.json").exists());
    manager.release_index_folder_claim(tenant);
    assert!(!folder.exists(), "a released claim leaves no folder");
    manager
        .create_tenant_with_cause(tenant, CreateCause::WriteTarget)
        .unwrap();
    assert!(folder.join("meta.json").exists());
    manager.graceful_shutdown().await;
}

/// The load lock is per index name: a create still building one new index
/// does not hold up a create of another.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn creates_of_different_new_indexes_do_not_wait_for_each_other() {
    let root = tempfile::TempDir::new().unwrap();
    let manager = Arc::new(IndexManager::new(root.path()));
    let (hook, paused, release) = pause_once_at(&manager, "heal_held", "new-folder");
    let held = spawn_create(&manager, "heal_held");
    paused
        .recv_timeout(Duration::from_secs(5))
        .expect("the first create must pause while building");
    let other = spawn_create(&manager, "heal_other");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !other.is_finished() {
        assert!(
            std::time::Instant::now() < deadline,
            "a create of another index waited for the held one"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    other.join().unwrap().unwrap();
    release.send(()).unwrap();
    held.join().unwrap().unwrap();
    drop(hook);
    manager.graceful_shutdown().await;
}
