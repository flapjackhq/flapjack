use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Mutex,
};
use std::time::Duration;

use super::config_test_hooks::{HookGuard, HOOKS};

async fn configuration_copy_fixture() -> (tempfile::TempDir, Arc<IndexManager>) {
    let root = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    for (name, version, page) in [("source", "new", 37), ("destination", "old", 7)] {
        manager.create_tenant(name).unwrap();
        manager
            .add_documents_sync(
                name,
                vec![Document::from_json(
                    &serde_json::json!({"objectID":"kept","title":"accepted record"}),
                )
                .unwrap()],
            )
            .await
            .unwrap();
        let path = root.path().join(name);
        std::fs::write(
            path.join("settings.json"),
            format!(r#"{{"hitsPerPage":{page}}}"#),
        )
        .unwrap();
        std::fs::write(
            path.join("rules.json"),
            serde_json::json!([
                {"objectID":version,"consequence":{}}
            ])
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            path.join("synonyms.json"),
            serde_json::json!([
                {"objectID":version,"type":"synonym","synonyms":["oak","tree"]}
            ])
            .to_string(),
        )
        .unwrap();
        manager.invalidate_settings_cache(name);
        manager.invalidate_rules_cache(name);
        manager.invalidate_synonyms_cache(name);
    }
    (root, manager)
}

fn copied_resource_is_new(manager: &IndexManager, kind: &str) -> bool {
    match kind {
        "settings" => manager.get_settings("destination").unwrap().hits_per_page == 37,
        "rules" => manager
            .get_rules("destination")
            .unwrap()
            .get("new")
            .is_some(),
        "synonyms" => manager
            .get_synonyms("destination")
            .unwrap()
            .get("new")
            .is_some(),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn scoped_copy_preserves_unselected_resources_and_clears_selected_absence() {
    let (root, manager) = configuration_copy_fixture().await;
    let index = manager.get_or_load("destination").unwrap();
    let rules = manager.get_rules("destination").unwrap();
    let synonyms = manager.get_synonyms("destination").unwrap();
    let paths = ["rules.json", "synonyms.json"];
    let before =
        paths.map(|name| std::fs::read(root.path().join("destination").join(name)).unwrap());
    let task = manager
        .copy_index_from_request("source", "destination", Some(&["settings".into()]), None)
        .await
        .unwrap();
    assert!(matches!(task.status, TaskStatus::Succeeded));
    for (name, bytes) in paths.iter().zip(before) {
        assert_eq!(
            std::fs::read(root.path().join("destination").join(name)).unwrap(),
            bytes
        );
    }
    assert!(Arc::ptr_eq(
        &index,
        &manager.get_or_load("destination").unwrap()
    ));
    assert!(Arc::ptr_eq(
        &rules,
        &manager.get_rules("destination").unwrap()
    ));
    assert!(Arc::ptr_eq(
        &synonyms,
        &manager.get_synonyms("destination").unwrap()
    ));
    for name in paths {
        std::fs::remove_file(root.path().join("source").join(name)).unwrap();
    }
    let task = manager
        .copy_index_from_request(
            "source",
            "destination",
            Some(&["settings".into(), "rules".into(), "synonyms".into()]),
            None,
        )
        .await
        .unwrap();
    assert!(matches!(task.status, TaskStatus::Succeeded));
    for name in paths {
        assert!(!root.path().join("destination").join(name).exists());
    }
    // As on main, an absent file reads as no store.
    assert!(manager.get_rules("destination").is_none());
    assert!(manager.get_synonyms("destination").is_none());
    assert!(manager
        .get_document("destination", "kept")
        .unwrap()
        .is_some());
    assert!(Arc::ptr_eq(
        &index,
        &manager.get_or_load("destination").unwrap()
    ));
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_copy_keeps_searches_and_writes_live_between_resources() {
    let (root, manager) = configuration_copy_fixture().await;
    let (reached_tx, reached_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    HOOKS.get_or_init(Default::default).lock().unwrap().insert(
        root.path().to_owned(),
        Arc::new(move |tenant, point| {
            if tenant == "destination" && point == "settings.json" {
                reached_tx.send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
        }),
    );
    let _hook = HookGuard(root.path().to_owned());
    let copying = Arc::clone(&manager);
    let copy = tokio::spawn(async move {
        copying
            .copy_index_from_request(
                "source",
                "destination",
                Some(&["settings".into(), "rules".into(), "synonyms".into()]),
                None,
            )
            .await
    });
    reached_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let searching = Arc::clone(&manager);
    let search = tokio::time::timeout(
        Duration::from_millis(500),
        tokio::task::spawn_blocking(move || searching.search("destination", "", None, None, 10)),
    )
    .await;
    let record = || {
        vec![Document::from_json(
            &serde_json::json!({"objectID":"concurrent","title":"new record"}),
        )
        .unwrap()]
    };
    // The copy holds main's admission fence for its few renames: a write
    // arriving then gets main's retryable refusal at once instead of waiting.
    let during = tokio::time::timeout(
        Duration::from_millis(500),
        manager.add_documents_sync("destination", record()),
    )
    .await;
    release_tx.send(()).unwrap();
    let task = copy.await.unwrap().unwrap();
    assert!(matches!(task.status, TaskStatus::Succeeded));
    assert_eq!(search.unwrap().unwrap().unwrap().total, 1);
    assert!(
        matches!(during, Ok(Err(FlapjackError::IndexPaused(_)))),
        "{during:?}"
    );
    // The synchronous write returns only after its task is published.
    manager
        .add_documents_sync("destination", record())
        .await
        .unwrap();
    assert!(manager
        .get_document("destination", "concurrent")
        .unwrap()
        .is_some());
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_copy_stops_keep_whole_files_load_and_repeat_to_source() {
    use futures::FutureExt;
    let names = ["settings.json", "rules.json", "synonyms.json"];
    for (stop, count) in [("settings.json", 1), ("rules.json", 2)] {
        let (root, manager) = configuration_copy_fixture().await;
        let read_files = |index: &str| {
            names.map(|name| std::fs::read(root.path().join(index).join(name)).unwrap())
        };
        let old = read_files("destination");
        let new = read_files("source");
        HOOKS.get_or_init(Default::default).lock().unwrap().insert(
            root.path().to_owned(),
            Arc::new(move |tenant, point| {
                if tenant == "destination" && point == stop {
                    panic!("stop after {point}");
                }
            }),
        );
        let hook = HookGuard(root.path().to_owned());
        // Deliberately shuffled: file publication has one fixed order.
        let scopes = vec!["synonyms".into(), "settings".into(), "rules".into()];
        // Publication now runs in this caller; the injected stop unwinds it
        // directly instead of becoming a detached worker's JoinError.
        assert!(
            std::panic::AssertUnwindSafe(manager.copy_index_from_request(
                "source",
                "destination",
                Some(&scopes),
                None
            ))
            .catch_unwind()
            .await
            .is_err()
        );
        drop(hook);
        manager.graceful_shutdown().await;
        drop(manager);
        let mixed = read_files("destination");
        for (position, bytes) in mixed.iter().enumerate() {
            assert_eq!(
                bytes,
                if position < count {
                    &new[position]
                } else {
                    &old[position]
                }
            );
            serde_json::from_slice::<serde_json::Value>(bytes).unwrap();
        }
        let restarted = IndexManager::new(root.path());
        restarted.repair_publications_before_serve().unwrap();
        assert!(restarted
            .get_document("destination", "kept")
            .unwrap()
            .is_some());
        assert_eq!(
            restarted
                .search("destination", "", None, None, 10)
                .unwrap()
                .total,
            1
        );
        restarted.get_settings("destination").unwrap();
        restarted.get_rules("destination").unwrap();
        restarted.get_synonyms("destination").unwrap();
        let task = restarted
            .copy_index_from_request("source", "destination", Some(&scopes), None)
            .await
            .unwrap();
        assert!(matches!(task.status, TaskStatus::Succeeded));
        assert_eq!(read_files("destination"), new);
        for kind in ["settings", "rules", "synonyms"] {
            assert!(copied_resource_is_new(&restarted, kind));
        }
        restarted.graceful_shutdown().await;
    }
}

async fn cold_load_finishes_after_move(kind: &'static str) {
    let root = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("source").unwrap();
    manager
        .add_documents_sync(
            "source",
            vec![
                Document::from_json(&serde_json::json!({"objectID":"kept","title":"accepted"}))
                    .unwrap(),
            ],
        )
        .await
        .unwrap();
    let path = root.path().join("source");
    std::fs::write(path.join("settings.json"), r#"{"hitsPerPage":7}"#).unwrap();
    #[cfg(feature = "s3-snapshots")]
    {
        use crate::index::ha_log::metadata::Plan;
        Plan::prepare(&path, "save_rules", &serde_json::json!({"clearExisting":true,"rules":[{"objectID":"old","consequence":{}}]})).unwrap().apply(&manager, "source").unwrap();
        Plan::prepare(&path, "save_synonyms", &serde_json::json!({"replace":true,"synonyms":[{"objectID":"old","type":"synonym","synonyms":["oak","tree"]}]})).unwrap().apply(&manager, "source").unwrap();
    }
    let armed = Arc::new(AtomicBool::new(false));
    let fired = Arc::new(AtomicBool::new(false));
    let (reached_tx, reached_rx) = mpsc::channel();
    let reached_rx = Mutex::new(reached_rx);
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let hook_armed = Arc::clone(&armed);
    let hook_fired = Arc::clone(&fired);
    let hook_release = release_tx.clone();
    HOOKS.get_or_init(Default::default).lock().unwrap().insert(
        root.path().to_owned(),
        Arc::new(move |tenant, loaded_kind| {
            // An index load holds the source's load lock, which the move's
            // source retirement waits for: release the load there, after
            // publication and before the source leaves the namespace.
            if tenant == "source"
                && kind == "index"
                && loaded_kind == "move-source-before-load-lock"
            {
                hook_release.send(()).unwrap();
            }
            if tenant == "source"
                && loaded_kind == kind
                && hook_armed.load(Ordering::SeqCst)
                && !hook_fired.swap(true, Ordering::SeqCst)
            {
                reached_tx.send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .expect("move must release paused reader");
            }
        }),
    );
    let _load_hook = HookGuard(root.path().to_owned());
    let reader_handle = Arc::new(Mutex::new(None));
    let hook_reader_handle = Arc::clone(&reader_handle);
    let reader_manager = Arc::clone(&manager);
    let runtime = tokio::runtime::Handle::current();
    let owned_root = root.path().to_owned();
    let _move_hook =
        IndexManager::set_replacement_reopen_proof_hook_for_test(move |manager, target, _| {
            if manager.base_path != owned_root || target != "destination" {
                return;
            }
            armed.store(true, Ordering::SeqCst);
            let reader = Arc::clone(&reader_manager);
            let runtime = runtime.clone();
            *hook_reader_handle.lock().unwrap() = Some(std::thread::spawn(move || {
                let _entered = runtime.enter();
                match kind {
                    "index" => {
                        reader.get_or_load("source").unwrap();
                    }
                    "settings" => {
                        assert_eq!(reader.get_settings("source").unwrap().hits_per_page, 7);
                    }
                    "rules" => {
                        assert!(reader.get_rules("source").is_some());
                    }
                    "synonyms" => {
                        assert!(reader.get_synonyms("source").is_some());
                    }
                    _ => unreachable!(),
                }
            }));
            reached_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(2))
                .expect("cold reader must pause before cache publication");
        });
    let moved = manager.move_index("source", "destination").await;
    release_tx.send(()).unwrap();
    reader_handle
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .join()
        .unwrap();
    moved.unwrap();
    assert!(fired.load(Ordering::SeqCst));
    assert_eq!(
        manager
            .search("destination", "", None, None, 10)
            .unwrap()
            .total,
        1,
        "accepted record must reach destination"
    );
    assert!(!path.exists());
    assert!(
        matches!(
            manager.get_or_load("source"),
            Err(FlapjackError::TenantNotFound(_))
        ),
        "late reader must not revive the removed source"
    );
    assert!(!manager.write_queues.contains_key("source"));
    manager.create_tenant("source").unwrap();
    assert_eq!(
        manager.get_settings("source").unwrap().hits_per_page,
        IndexSettings::default().hits_per_page
    );
    assert!(manager.get_rules("source").is_none());
    assert!(manager.get_synonyms("source").is_none());
    manager.graceful_shutdown().await;
}

#[tokio::test]
#[serial_test::serial(replacement_reopen_proof_hook)]
async fn cold_index_load_finishing_after_move_cannot_revive_source() {
    cold_load_finishes_after_move("index").await;
}
#[tokio::test]
#[serial_test::serial(replacement_reopen_proof_hook)]
async fn cold_settings_load_finishing_after_move_cannot_revive_source() {
    cold_load_finishes_after_move("settings").await;
}
#[cfg(feature = "s3-snapshots")]
#[tokio::test]
#[serial_test::serial(replacement_reopen_proof_hook)]
async fn cold_rules_load_finishing_after_move_cannot_revive_source() {
    cold_load_finishes_after_move("rules").await;
}
#[cfg(feature = "s3-snapshots")]
#[tokio::test]
#[serial_test::serial(replacement_reopen_proof_hook)]
async fn cold_synonyms_load_finishing_after_move_cannot_revive_source() {
    cold_load_finishes_after_move("synonyms").await;
}

#[cfg(feature = "s3-snapshots")]
async fn ordinary_pending_wait_during_lifecycle(moved: bool) {
    use std::future::{poll_fn, Future};
    use std::task::Poll;
    let root = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(root.path());
    let tenant = if moved {
        "pending-move"
    } else {
        "pending-delete"
    };
    manager.create_tenant(tenant).unwrap();
    let (commit_tx, commit_rx) = mpsc::channel();
    let (commit_release_tx, commit_release_rx) = mpsc::channel();
    let commit_release_rx = Mutex::new(commit_release_rx);
    let _commit = crate::index::write_queue::set_before_tantivy_commit_hook_for_test(
        tenant,
        Arc::new(move |_| {
            commit_tx.send(()).unwrap();
            commit_release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }),
    );
    let task = manager
        .add_documents(
            tenant,
            vec![
                Document::from_json(&serde_json::json!({"objectID":"kept","title":"accepted"}))
                    .unwrap(),
            ],
        )
        .unwrap();
    commit_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let (pending_tx, pending_rx) = mpsc::channel();
    let (poll_release_tx, poll_release_rx) = mpsc::channel();
    let poll_release_rx = Mutex::new(poll_release_rx);
    let (cleared_tx, cleared_rx) = mpsc::channel();
    let (lifecycle_release_tx, lifecycle_release_rx) = mpsc::channel();
    let lifecycle_release_rx = Mutex::new(lifecycle_release_rx);
    let pending_once = AtomicBool::new(false);
    let cleared_once = AtomicBool::new(false);
    HOOKS.get_or_init(Default::default).lock().unwrap().insert(
        root.path().to_owned(),
        Arc::new(move |name, phase| {
            if name != tenant {
                return;
            }
            if phase == "pending-write" && !pending_once.swap(true, Ordering::SeqCst) {
                pending_tx.send(()).unwrap();
                poll_release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
            if phase == "runtime-cleared" && !cleared_once.swap(true, Ordering::SeqCst) {
                cleared_tx.send(()).unwrap();
                lifecycle_release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
        }),
    );
    let _hook = HookGuard(root.path().to_owned());
    let (polled_tx, polled_rx) = mpsc::channel();
    let waiter_manager = Arc::clone(&manager);
    let runtime = tokio::runtime::Handle::current();
    let waiter = std::thread::spawn(move || {
        runtime.block_on(async move {
            let waiting = waiter_manager.wait_for_write_durable(&task.id);
            tokio::pin!(waiting);
            let first = poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx))).await;
            polled_tx.send(format!("{first:?}")).unwrap();
            match first {
                Poll::Pending => waiting.await,
                Poll::Ready(result) => result,
            }
        })
    });
    pending_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    commit_release_tx.send(()).unwrap();
    let lifecycle_manager = Arc::clone(&manager);
    let operation = tokio::spawn(async move {
        if moved {
            lifecycle_manager
                .move_index(tenant, "destination")
                .await
                .map(|_| ())
        } else {
            lifecycle_manager.delete_tenant(&tenant.to_owned()).await
        }
    });
    cleared_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(manager.get_oplog(tenant).is_none());
    let stream = root.path().join(tenant).join("oplog");
    let saved = stream.with_extension("saved");
    // The delete case proves a disk lookup error cannot change a waiting
    // ordinary write's answer; the move case catches a resurrected cached handle.
    if !moved {
        std::fs::rename(&stream, &saved).unwrap();
        std::fs::write(&stream, b"not a directory").unwrap();
    }
    poll_release_tx.send(()).unwrap();
    let first_poll = polled_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let cache_reopened = manager.get_oplog(tenant).is_some();
    if !moved {
        std::fs::remove_file(&stream).unwrap();
        std::fs::rename(&saved, &stream).unwrap();
    }
    lifecycle_release_tx.send(()).unwrap();
    operation.await.unwrap().unwrap();
    let answer = waiter.join().unwrap();
    let cached_after = manager.get_oplog(tenant).is_some();
    let source_exists = root.path().join(tenant).exists();
    if moved {
        assert!(manager
            .get_document("destination", "kept")
            .unwrap()
            .is_some());
    }
    manager.graceful_shutdown().await;
    assert_eq!(
        first_poll, "Pending",
        "a disk lookup changed the first pending poll"
    );
    assert!(
        answer.is_ok(),
        "a committed ordinary write changed answer: {answer:?}"
    );
    assert!(
        !cache_reopened && !cached_after,
        "the waiter reopened a retired oplog"
    );
    assert!(!source_exists, "the waiter recreated the removed source");
}

#[cfg(feature = "s3-snapshots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review3_ordinary_pending_wait_during_delete_opens_nothing() {
    ordinary_pending_wait_during_lifecycle(false).await;
}

#[cfg(feature = "s3-snapshots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review3_ordinary_pending_wait_during_move_opens_nothing() {
    ordinary_pending_wait_during_lifecycle(true).await;
}

/// A source file the configuration-only path cannot parse or validate takes
/// main's path, so the copy answers and writes exactly what main does.
#[tokio::test]
async fn scoped_copy_of_a_source_file_it_cannot_load_answers_as_main() {
    let cases = [
        ("rules.json", &b"not json"[..]),
        // Without vector search the disk loader accepts any embedder configuration.
        #[cfg(feature = "vector-search")]
        (
            "settings.json",
            &br#"{"embedders":{"default":{"source":"userProvided","dimensions":0}}}"#[..],
        ),
    ];
    let names = ["settings.json", "rules.json", "synonyms.json"];
    let scopes: Vec<String> = vec!["settings".into(), "rules".into(), "synonyms".into()];
    for (file, bytes) in cases {
        let mut outcomes = Vec::new();
        for from_request in [true, false] {
            let (root, manager) = configuration_copy_fixture().await;
            std::fs::write(root.path().join("source").join(file), bytes).unwrap();
            let copied = if from_request {
                manager
                    .copy_index_from_request("source", "destination", Some(&scopes), None)
                    .await
            } else {
                manager
                    .copy_index("source", "destination", Some(&scopes))
                    .await
            };
            let files =
                names.map(|name| std::fs::read(root.path().join("destination").join(name)).ok());
            manager.graceful_shutdown().await;
            outcomes.push((copied.is_ok(), files));
        }
        assert_eq!(
            outcomes[0], outcomes[1],
            "{file}: the copy did not answer as main"
        );
    }
}

// Both callers intentionally stop inside synchronous publication. Leave a
// runtime worker available for the observation timer while they are paused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scoped_copies_serialize_all_selected_resources_on_one_destination() {
    let (root, manager) = configuration_copy_fixture().await;
    manager.create_tenant("second").unwrap();
    for (name, bytes) in [
        ("settings.json", serde_json::json!({"hitsPerPage":53})),
        (
            "rules.json",
            serde_json::json!([{"objectID":"second","consequence":{}}]),
        ),
        (
            "synonyms.json",
            serde_json::json!([{"objectID":"second","type":"synonym","synonyms":["pine","tree"]}]),
        ),
    ] {
        std::fs::write(root.path().join("second").join(name), bytes.to_string()).unwrap();
    }
    let (reached_tx, reached_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let once = AtomicBool::new(true);
    HOOKS.get_or_init(Default::default).lock().unwrap().insert(
        root.path().to_owned(),
        Arc::new(move |tenant, phase| {
            if tenant == "destination"
                && phase == "settings.json"
                && once.swap(false, Ordering::SeqCst)
            {
                reached_tx.send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
        }),
    );
    let _hook = HookGuard(root.path().to_owned());
    let first_manager = Arc::clone(&manager);
    let first = tokio::spawn(async move {
        first_manager
            .copy_index_from_request(
                "source",
                "destination",
                Some(&["settings".into(), "rules".into(), "synonyms".into()]),
                None,
            )
            .await
    });
    reached_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let second_manager = Arc::clone(&manager);
    let mut second = tokio::spawn(async move {
        second_manager
            .copy_index_from_request(
                "second",
                "destination",
                Some(&["settings".into(), "rules".into(), "synonyms".into()]),
                None,
            )
            .await
    });
    let early = tokio::time::timeout(Duration::from_secs(1), &mut second)
        .await
        .ok();
    release_tx.send(()).unwrap();
    let first = first.await.unwrap().unwrap();
    let second = match early {
        Some(result) => result,
        None => second.await,
    }
    .unwrap()
    .unwrap();
    assert!(matches!(first.status, TaskStatus::Succeeded));
    assert!(matches!(second.status, TaskStatus::Succeeded));
    let names = ["settings.json", "rules.json", "synonyms.json"];
    let files =
        |index: &str| names.map(|name| std::fs::read(root.path().join(index).join(name)).unwrap());
    let result = files("destination");
    let source = files("source");
    let second = files("second");
    manager.graceful_shutdown().await;
    assert!(
        result == source || result == second,
        "concurrent copies left resources from different sources"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_scope_keeps_the_legacy_wait_for_destination_publication() {
    let (_root, manager) = configuration_copy_fixture().await;
    let held = manager
        .quiesce_tenant(&"destination".to_owned())
        .await
        .unwrap();
    let copying = Arc::clone(&manager);
    let mut copy = tokio::spawn(async move {
        copying
            .copy_index_from_request("source", "destination", Some(&[]), None)
            .await
    });
    let early = tokio::time::timeout(Duration::from_millis(200), &mut copy)
        .await
        .ok();
    let waited = early.is_none();
    drop(held);
    let result = match early {
        Some(result) => result,
        None => copy.await,
    };
    manager.graceful_shutdown().await;
    assert!(
        waited,
        "empty scope bypassed the legacy publication wait: {result:?}"
    );
    assert!(matches!(
        result.unwrap().unwrap().status,
        TaskStatus::Succeeded
    ));
}

/// A settings task holds a shared admission guard from reading the current
/// settings until it persists its merge (its facet rebuild runs in between).
/// A scoped copy arriving meanwhile must not answer and then be overwritten.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_copy_during_a_settings_task_ends_in_one_of_the_two_orders() {
    let (root, manager) = configuration_copy_fixture().await;
    let epoch = manager.observe_index_epoch("destination").unwrap();
    let task_guard = manager.guard_index_epoch("destination", epoch).unwrap();
    let mut merged = manager
        .get_settings("destination")
        .unwrap()
        .as_ref()
        .clone();
    merged.attributes_for_faceting = vec!["title".into()];
    let copying = Arc::clone(&manager);
    let mut copy = tokio::spawn(async move {
        copying
            .copy_index_from_request("source", "destination", Some(&["settings".into()]), None)
            .await
    });
    let early = tokio::time::timeout(Duration::from_millis(300), &mut copy)
        .await
        .ok();
    merged
        .save(root.path().join("destination/settings.json"))
        .unwrap();
    manager.invalidate_settings_cache("destination");
    drop(task_guard);
    let task = match early {
        Some(result) => result,
        None => copy.await,
    }
    .unwrap()
    .unwrap();
    let after = IndexSettings::load(root.path().join("destination/settings.json")).unwrap();
    manager.graceful_shutdown().await;
    assert!(matches!(task.status, TaskStatus::Succeeded));
    // Task then copy leaves the source's 37; copy then task would have merged
    // the facet onto 37. The task's merge of the old 7 is neither order.
    assert_eq!(
        after.hits_per_page, 37,
        "a settings task undid a copy that had already answered"
    );
}

/// The copy's source files are read one by one. Whatever changes the source
/// meanwhile, the destination must equal the source before or after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scoped_copy_reads_its_source_as_one_state() {
    let names = ["settings.json", "rules.json", "synonyms.json"];
    for interferer in ["rule save on the source", "copy onto the source"] {
        let (root, manager) = configuration_copy_fixture().await;
        manager.create_tenant("third").unwrap();
        for (name, bytes) in [
            ("settings.json", serde_json::json!({"hitsPerPage":53})),
            (
                "rules.json",
                serde_json::json!([{"objectID":"third","consequence":{}}]),
            ),
            (
                "synonyms.json",
                serde_json::json!([{"objectID":"third","type":"synonym","synonyms":["fir","tree"]}]),
            ),
        ] {
            std::fs::write(root.path().join("third").join(name), bytes.to_string()).unwrap();
        }
        let files = |index: &str| {
            names.map(|name| std::fs::read(root.path().join(index).join(name)).unwrap())
        };
        let before = files("source");
        let (reached_tx, reached_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let once = AtomicBool::new(true);
        HOOKS.get_or_init(Default::default).lock().unwrap().insert(
            root.path().to_owned(),
            Arc::new(move |tenant, phase| {
                if tenant == "source"
                    && phase == "settings.json-read"
                    && once.swap(false, Ordering::SeqCst)
                {
                    reached_tx.send(()).unwrap();
                    release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10))
                        .unwrap();
                }
            }),
        );
        let _hook = HookGuard(root.path().to_owned());
        let scopes: Vec<String> = vec!["settings".into(), "rules".into(), "synonyms".into()];
        let copying = Arc::clone(&manager);
        let copy_scopes = scopes.clone();
        let copy = tokio::spawn(async move {
            copying
                .copy_index_from_request("source", "destination", Some(&copy_scopes), None)
                .await
                .map(|task| task.status)
        });
        reached_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let interfering = Arc::clone(&manager);
        let interfere_root = root.path().to_owned();
        let mut interference = tokio::spawn(async move {
            if interferer == "copy onto the source" {
                return interfering
                    .copy_index_from_request("third", "source", Some(&scopes), None)
                    .await
                    .map(|task| task.status);
            }
            // A rule save replaces only the rules file, then evicts its cache.
            crate::index::atomic_write_file(
                &interfere_root.join("source/rules.json"),
                serde_json::json!([{"objectID":"saved","consequence":{}}])
                    .to_string()
                    .as_bytes(),
            )?;
            interfering.invalidate_rules_cache("source");
            Ok(TaskStatus::Succeeded)
        });
        let early = tokio::time::timeout(Duration::from_secs(1), &mut interference)
            .await
            .ok();
        release_tx.send(()).unwrap();
        let copied = copy.await.unwrap().unwrap();
        let interfered = match early {
            Some(result) => result,
            None => interference.await,
        }
        .unwrap()
        .unwrap();
        let after = files("source");
        let result = files("destination");
        manager.graceful_shutdown().await;
        assert!(matches!(copied, TaskStatus::Succeeded));
        assert!(matches!(interfered, TaskStatus::Succeeded));
        assert!(
            result == before || result == after,
            "{interferer}: the destination equals no state of the source"
        );
    }
}

/// Clearing a tenant's runtime must not hand a second load lock to the next
/// publisher while a configuration setter still holds the first one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unload_keeps_the_load_lock_a_configuration_setter_holds() {
    let (_root, manager) = configuration_copy_fixture().await;
    let (inside_tx, inside_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let setting = Arc::clone(&manager);
    let setter = std::thread::spawn(move || {
        setting.with_configuration_load_lock("destination", || {
            inside_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            Ok(())
        })
    });
    inside_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let held = manager
        .tenant_load_locks
        .get("destination")
        .map(|entry| Arc::clone(&entry))
        .unwrap();
    manager.unload(&"destination".to_owned()).unwrap();
    release_tx.send(()).unwrap();
    setter.join().unwrap().unwrap();
    let kept = manager
        .tenant_load_locks
        .get("destination")
        .is_some_and(|entry| Arc::ptr_eq(&entry, &held));
    manager.graceful_shutdown().await;
    assert!(kept, "unload dropped the load lock a setter still held");
}

#[tokio::test]
async fn configuration_setter_on_a_name_without_folder_leaves_no_lock() {
    let root = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let ran = manager
        .with_configuration_load_lock("missing", || Ok(true))
        .unwrap();
    assert!(ran);
    assert!(!manager.tenant_load_locks.contains_key("missing"));
    assert!(!root.path().join("missing").exists());
}

#[tokio::test]
async fn delete_or_move_of_an_unheld_name_leaves_no_load_lock() {
    let (_root, manager) = configuration_copy_fixture().await;
    for name in ["source", "destination"] {
        manager
            .with_configuration_load_lock(name, || Ok(()))
            .unwrap();
        assert!(manager.tenant_load_locks.contains_key(name));
    }
    manager
        .delete_tenant(&"destination".to_owned())
        .await
        .unwrap();
    manager.move_index("source", "moved").await.unwrap();
    let left: Vec<&str> = ["source", "destination"]
        .into_iter()
        .filter(|name| manager.tenant_load_locks.contains_key(*name))
        .collect();
    manager.graceful_shutdown().await;
    assert!(left.is_empty(), "load locks left behind: {left:?}");
}

/// A panic under the load lock poisons it. The next quiesce of the name, here
/// main's copy, drops the poisoned lock, as it did before scoped copies.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quiesce_after_a_panic_under_the_load_lock_lets_the_next_scoped_copy_succeed() {
    let (_root, manager) = configuration_copy_fixture().await;
    let panicking = Arc::clone(&manager);
    let panicked = std::thread::spawn(move || {
        panicking.with_configuration_load_lock("destination", || -> Result<()> {
            panic!("setter failed while holding the load lock")
        })
    })
    .join();
    assert!(panicked.is_err());
    manager
        .copy_index("source", "destination", Some(&["rules".into()]))
        .await
        .unwrap();
    let scoped = manager
        .copy_index_from_request(
            "source",
            "destination",
            Some(&["settings".into(), "synonyms".into()]),
            None,
        )
        .await
        .map(|task| task.status);
    let copied = copied_resource_is_new(&manager, "settings");
    manager.graceful_shutdown().await;
    assert!(matches!(scoped, Ok(TaskStatus::Succeeded)), "{scoped:?}");
    assert!(copied);
}

/// A cold settings load already reading the destination keeps the copy on
/// main's path, which waits for it. Otherwise the loader would cache the
/// settings the copy has just replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_copy_waits_for_a_cold_settings_load_of_the_destination() {
    let (root, manager) = configuration_copy_fixture().await;
    let (reached_tx, reached_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let once = AtomicBool::new(true);
    HOOKS.get_or_init(Default::default).lock().unwrap().insert(
        root.path().to_owned(),
        Arc::new(move |tenant, point| {
            if tenant == "destination" && point == "settings" && once.swap(false, Ordering::SeqCst)
            {
                reached_tx.send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
        }),
    );
    let _hook = HookGuard(root.path().to_owned());
    let loading = Arc::clone(&manager);
    let loader =
        std::thread::spawn(move || loading.get_settings("destination").map(|s| s.hits_per_page));
    reached_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let copying = Arc::clone(&manager);
    let mut copy = tokio::spawn(async move {
        copying
            .copy_index_from_request("source", "destination", Some(&["settings".into()]), None)
            .await
    });
    let early = tokio::time::timeout(Duration::from_millis(500), &mut copy)
        .await
        .ok();
    let finished_early = early.is_some();
    release_tx.send(()).unwrap();
    let loaded = loader.join().unwrap();
    let task = match early {
        Some(result) => result,
        None => copy.await,
    }
    .unwrap()
    .unwrap();
    let cached = manager.get_settings("destination").unwrap().hits_per_page;
    manager.graceful_shutdown().await;
    assert!(!finished_early, "the copy did not wait for the cold load");
    assert_eq!(loaded, Some(7));
    assert!(matches!(task.status, TaskStatus::Succeeded));
    assert_eq!(cached, 37, "the cache kept the settings the copy replaced");
}

fn finalization_fixture_document(id: &str) -> Document {
    Document::from_json(&serde_json::json!({"objectID": id, "title": "finalization fixture"}))
        .unwrap()
}

/// A request that finds an active batch finalization must be told to retry
/// shortly (the transient-unavailable 503 shape), not handed a server error.
fn assert_retryable_unavailable(error: FlapjackError, context: &str) {
    assert_eq!(
        error.status_code(),
        http::StatusCode::SERVICE_UNAVAILABLE,
        "{context}: {error}"
    );
    assert_eq!(
        error.retry_after(),
        Some(Duration::from_secs(1)),
        "{context}: {error}"
    );
    #[cfg(feature = "axum-support")]
    {
        let response = axum::response::IntoResponse::into_response(error);
        assert_eq!(response.status(), http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response
                .headers()
                .get(http::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
            Some("1"),
            "{context}: response must carry Retry-After: 1"
        );
    }
}

#[tokio::test]
async fn cold_load_during_active_finalization_is_retryable_until_it_ends() {
    let root = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    let tenant = "finalizing_cold_load";
    manager.create_tenant(tenant).unwrap();
    manager
        .add_documents_sync(tenant, vec![finalization_fixture_document("first")])
        .await
        .unwrap();
    // Cold tenant (no cached index, write queue or oplog) whose oplog is then
    // in the middle of a batch finalization.
    manager.unload(&tenant.to_owned()).unwrap();
    let oplog = manager.get_or_create_oplog_result(tenant).unwrap();
    let mut finalization = oplog.acquire_finalization().await.unwrap();

    let query = manager.search(tenant, "", None, None, 10).unwrap_err();
    assert_retryable_unavailable(query, "cold-load query");
    let write = manager
        .add_documents(tenant, vec![finalization_fixture_document("second")])
        .unwrap_err();
    assert_retryable_unavailable(write, "cold-load write");
    assert!(
        manager.loaded.get(tenant).is_none(),
        "a refused load must not publish the tenant"
    );

    finalization.mark_safe();
    drop(finalization);

    assert_eq!(manager.search(tenant, "", None, None, 10).unwrap().total, 1);
    manager
        .add_documents_sync(tenant, vec![finalization_fixture_document("second")])
        .await
        .unwrap();
    assert_eq!(manager.search(tenant, "", None, None, 10).unwrap().total, 2);
    manager.graceful_shutdown().await;
}

#[tokio::test]
async fn stopped_task_compensation_waits_out_active_finalization_without_mutation() {
    let root = tempfile::TempDir::new().unwrap();
    let tenant = "finalizing_compensation";
    let manager = IndexManager::new_with_node_id(root.path(), "local-node");
    manager.create_tenant(tenant).unwrap();
    let oplog = manager.get_or_create_oplog_result(tenant).unwrap();
    let mut appended = oplog.acquire_finalization().await.unwrap();
    oplog
        .append_operations_for_task(
            "task_finalizing_compensation_one",
            vec![crate::index::oplog::OpLogOperation::local(
                "upsert",
                serde_json::json!({"body": {"_id": "one"}}),
            )],
        )
        .unwrap();
    appended.mark_safe();
    drop(appended);
    let mut active = oplog.acquire_finalization().await.unwrap();

    let refused =
        manager.compensate_stopped_uncommitted_task(tenant, "task_finalizing_compensation_one");

    assert!(
        refused.is_err(),
        "compensation must not run beside an active finalization"
    );
    assert_eq!(
        oplog.read_since(0).unwrap().len(),
        1,
        "a refused compensation must leave the uncommitted row in place"
    );
    active.mark_safe();
    drop(active);
    manager
        .compensate_stopped_uncommitted_task(tenant, "task_finalizing_compensation_one")
        .unwrap();
    assert!(oplog.read_since(0).unwrap().is_empty());
    let mut ordinary = oplog.acquire_finalization().await.unwrap();
    ordinary.mark_safe();
}
