//! A MOVE replaces the destination's folder with two renames, and between them
//! the folder is absent. The settings, rule and synonym reads served over HTTP
//! read files by path: held in that gap, each must wait for the second rename
//! or answer one tree whole, never default settings, a 404 or nothing found.
use super::move_read_tests::{served, state_at};
use super::*;

/// The settings (`hitsPerPage` tells the trees apart; the default is 20), one
/// rule and one synonym, in each index's folder.
fn configure(state: &Arc<AppState>, index: &str, hits_per_page: u32) {
    let folder = state.manager.base_path.join(index);
    std::fs::write(
        folder.join("settings.json"),
        json!({ "hitsPerPage": hits_per_page }).to_string(),
    )
    .unwrap();
    std::fs::write(
        folder.join("rules.json"),
        r#"[{"objectID":"rule","consequence":{}}]"#,
    )
    .unwrap();
    std::fs::write(
        folder.join("synonyms.json"),
        r#"[{"objectID":"synonym","type":"synonym","synonyms":["oak","tree"]}]"#,
    )
    .unwrap();
    state.manager.unload(&index.to_owned()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn reads_held_between_move_renames_answer_a_whole_tree() {
    let tmp = TempDir::new().unwrap();
    let state = state_at(&tmp);
    populated(&state, "source", &["new"]).await;
    populated(&state, "destination", &["old"]).await;
    configure(&state, "source", 11);
    configure(&state, "destination", 22);
    let app = served(tmp.path(), state.clone());

    // Hold the publication after its first rename (live folder to backup),
    // before the second brings the staged tree into the live name.
    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Mutex::new((held_tx, release_rx));
    state.manager.set_move_test_hook(
        MoveTestStep::Publication(PublicationFaultPoint::AfterTargetBackup),
        MoveTestAction::Run(Arc::new(move || {
            let gate = gate.lock().unwrap();
            gate.0.send(()).unwrap();
            let _ = gate.1.recv_timeout(Duration::from_secs(30));
        })),
    );
    let moving = {
        let state = state.clone();
        tokio::spawn(async move { state.manager.move_index("source", "destination").await })
    };
    tokio::task::spawn_blocking(move || held_rx.recv_timeout(Duration::from_secs(10)))
        .await
        .unwrap()
        .expect("the move reached the gap between its renames");
    assert!(
        !tmp.path().join("destination").exists(),
        "the reads must start while the destination folder is absent"
    );

    let reads = [
        ("GET", "/1/indexes/destination/settings", None),
        ("GET", "/1/indexes/destination/rules/rule", None),
        (
            "POST",
            "/1/indexes/destination/rules/search",
            Some(json!({})),
        ),
        ("GET", "/1/indexes/destination/synonyms/synonym", None),
        (
            "POST",
            "/1/indexes/destination/synonyms/search",
            Some(json!({})),
        ),
    ];
    let pending: Vec<_> = reads
        .into_iter()
        .map(|(method, uri, body)| {
            let app = app.clone();
            (
                uri,
                tokio::spawn(async move { send(&app, method, uri, body).await }),
            )
        })
        .collect();
    // Reads that do not wait for the second rename answer well within this.
    tokio::time::sleep(Duration::from_millis(500)).await;
    release_tx.send(()).unwrap();

    let mut wrong = Vec::new();
    for (uri, read) in pending {
        let (status, body) = timeout(Duration::from_secs(10), read)
            .await
            .expect("the read finishes once the renames end")
            .unwrap();
        let whole = status == StatusCode::OK
            && if uri.ends_with("/settings") {
                [11, 22].contains(&body["hitsPerPage"].as_u64().unwrap_or(0))
            } else if uri.ends_with("/search") {
                body["nbHits"] == 1
            } else {
                body["objectID"].is_string()
            };
        if !whole {
            wrong.push(format!("{uri}: {status} {body}"));
        }
    }
    moving.await.unwrap().unwrap();
    assert!(wrong.is_empty(), "{wrong:#?}");
    let (_, settings) = send(&app, "GET", "/1/indexes/destination/settings", None).await;
    assert_eq!(settings["hitsPerPage"], 11, "the move published the source");
    state.manager.drain_all_write_queues().await.unwrap();
}

/// Reads that wait out the renames must not park the runtime's async workers:
/// with a MOVE held between its renames and more such reads than workers, a
/// request to another index still answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reads_waiting_out_renames_leave_workers_free_for_other_indexes() {
    const WORKERS: usize = 4;
    let tmp = TempDir::new().unwrap();
    let state = state_at(&tmp);
    populated(&state, "source", &["new"]).await;
    populated(&state, "destination", &["old"]).await;
    populated(&state, "other", &["other"]).await;
    configure(&state, "source", 11);
    configure(&state, "destination", 22);
    configure(&state, "other", 33);
    let app = served(tmp.path(), state.clone());

    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Mutex::new((held_tx, release_rx));
    state.manager.set_move_test_hook(
        MoveTestStep::Publication(PublicationFaultPoint::AfterTargetBackup),
        MoveTestAction::Run(Arc::new(move || {
            let gate = gate.lock().unwrap();
            gate.0.send(()).unwrap();
            let _ = gate.1.recv_timeout(Duration::from_secs(30));
        })),
    );
    let moving = {
        let state = state.clone();
        tokio::spawn(async move { state.manager.move_index("source", "destination").await })
    };
    // Blocking waits run on the test thread, which is not a runtime worker.
    held_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the move reached the gap between its renames");

    let reads = [
        ("GET", "/1/indexes/destination/settings", None),
        ("GET", "/1/indexes/destination/rules/rule", None),
        (
            "POST",
            "/1/indexes/destination/rules/search",
            Some(json!({})),
        ),
        ("GET", "/1/indexes/destination/synonyms/synonym", None),
        (
            "POST",
            "/1/indexes/destination/synonyms/search",
            Some(json!({})),
        ),
    ];
    assert_eq!(reads.len(), WORKERS + 1);
    let waiting: Vec<_> = reads
        .into_iter()
        .map(|(method, uri, body)| {
            let app = app.clone();
            tokio::spawn(async move { send(&app, method, uri, body).await })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(300));
    let other = {
        let app = app.clone();
        tokio::spawn(async move { send(&app, "GET", "/1/indexes/other/settings", None).await })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline && !other.is_finished() {
        std::thread::sleep(Duration::from_millis(5));
    }
    let answered = other.is_finished();
    release_tx.send(()).unwrap();

    let (status, body) = other.await.unwrap();
    for read in waiting {
        read.await.unwrap();
    }
    moving.await.unwrap().unwrap();
    assert!(
        answered,
        "a request to another index waited behind reads parked on the destination's renames"
    );
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["hitsPerPage"], 33);
    state.manager.drain_all_write_queues().await.unwrap();
}

/// A task committed for the destination while a MOVE holds it between its
/// renames must not read the folder's absence as a deleted index: the
/// destination keeps its task list, so its older finished tasks stay readable.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task_committed_in_the_rename_gap_keeps_the_destination_task_list() {
    let tmp = TempDir::new().unwrap();
    let state = state_at(&tmp);
    populated(&state, "source", &["new"]).await;
    populated(&state, "destination", &["old"]).await;
    // More finished tasks than a retirement hands over, oldest first.
    let oldest = state.manager.make_noop_task("destination").unwrap();
    for _ in 0..150 {
        state.manager.make_noop_task("destination").unwrap();
    }

    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Mutex::new((held_tx, release_rx));
    state.manager.set_move_test_hook(
        MoveTestStep::Publication(PublicationFaultPoint::AfterTargetBackup),
        MoveTestAction::Run(Arc::new(move || {
            let gate = gate.lock().unwrap();
            gate.0.send(()).unwrap();
            let _ = gate.1.recv_timeout(Duration::from_secs(30));
        })),
    );
    let moving = {
        let state = state.clone();
        tokio::spawn(async move { state.manager.move_index("source", "destination").await })
    };
    tokio::task::spawn_blocking(move || held_rx.recv_timeout(Duration::from_secs(10)))
        .await
        .unwrap()
        .expect("the move reached the gap between its renames");
    assert!(!tmp.path().join("destination").exists());

    // A no-op task for the destination inside the gap. Reading the absence
    // as final, it returns at once; waiting out the renames, it returns
    // after the release below.
    let mut committed = {
        let state = state.clone();
        tokio::task::spawn_blocking(move || state.manager.make_noop_task("destination"))
    };
    let early = tokio::time::timeout(Duration::from_secs(2), &mut committed).await;
    release_tx.send(()).unwrap();
    moving.await.unwrap().unwrap();
    match early {
        Ok(result) => result.unwrap().unwrap(),
        Err(_) => committed.await.unwrap().unwrap(),
    };
    assert!(
        state.manager.get_task(&oldest.id).is_ok(),
        "a task committed in the MOVE's rename gap retired the destination's task list"
    );
    state.manager.drain_all_write_queues().await.unwrap();
}
