//! Events accepted while an index is replaced, moved or deleted: those of an
//! index that exists are stored once, and nothing keeps room for a name that
//! is gone.
use super::*;
use flapjack::index::manager::publication::PublicationFaultPoint;
use flapjack::index::manager::{MoveTestAction, MoveTestStep};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(20);

/// The HTTP move: an accepted pending task, run to its terminal record.
async fn pending_move(manager: &Arc<flapjack::IndexManager>, source: &str, destination: &str) {
    let accepted = manager
        .accept_pending_move(source, destination, true, None, None)
        .unwrap();
    let job = accepted.job.expect("first request runs the move");
    manager
        .move_index_for_task(
            source,
            destination,
            true,
            accepted.task_id,
            Some(job.signal),
        )
        .await
        .unwrap();
}

/// The move as a joined peer applies it. It hands over the source's stored analytics.
async fn replicated_move(manager: &Arc<flapjack::IndexManager>, source: &str, destination: &str) {
    manager.move_index(source, destination).await.unwrap();
}

/// Run `$run` and hold it between its two renames of "docs" while `$during` runs.
macro_rules! in_the_gap {
    ($node:expr, $run:expr, $during:expr) => {{
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let gate = std::sync::Mutex::new((held_tx, release_rx));
        $node.manager.set_move_test_hook(
            MoveTestStep::Publication(PublicationFaultPoint::AfterTargetBackup),
            MoveTestAction::Run(Arc::new(move || {
                let gate = gate.lock().unwrap();
                gate.0.send(()).unwrap();
                let _ = gate.1.recv_timeout(WAIT);
            })),
        );
        let manager = Arc::clone(&$node.manager);
        let moving = tokio::spawn(async move { $run(&manager, "source", "docs").await });
        tokio::task::spawn_blocking(move || held_rx.recv_timeout(WAIT))
            .await
            .unwrap()
            .expect("the move reached the gap between its renames");
        assert!(!$node.tmp.path().join("docs").exists());
        tokio::time::timeout(WAIT / 2, $during)
            .await
            .expect("an event request waited for the renames");
        release_tx.send(()).unwrap();
        tokio::time::timeout(WAIT, moving).await.unwrap().unwrap();
    }};
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn events_posted_while_a_move_replaces_their_index_are_stored_once() {
    let node = Node::new(&["source", "docs"]);
    in_the_gap!(node, pending_move, async {
        node.accept(&[event("docs", "flushed in the gap", "sku")])
            .await;
        node.collector.flush_insights();
        node.accept(&[event("docs", "buffered in the gap", "sku")])
            .await;
    });
    assert_eq!(
        node.stored("docs").await,
        ["buffered in the gap", "flushed in the gap"]
    );
    assert_eq!(node.dropped(), 0);
    node.assert_all_room_returned();

    let node = Node::new(&["source", "docs"]);
    in_the_gap!(
        node,
        replicated_move,
        node.accept(&[event("docs", "buffered in the gap", "sku")])
    );
    assert_eq!(node.stored("docs").await, ["buffered in the gap"]);
    assert_eq!(node.dropped(), 0);
    node.assert_all_room_returned();
}

/// Events that wait for an index when it is moved away are dropped at the next
/// flush and give their room back. Those of a batch whose file was written
/// before its flush failed went where the move sent the stored ones.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn moved_source_leaves_no_waiting_events_behind() {
    for (replicated, kept) in [(false, vec!["own"]), (true, vec!["stored", "written"])] {
        let node = Node::new(&["source", "docs"]);
        node.accept(&[
            event("source", "stored", "sku"),
            event("docs", "own", "sku"),
        ])
        .await;
        assert_eq!(node.stored("source").await, ["stored"]);
        node.accept(&[event("source", "written", "sku")]).await;
        node.collector
            .set_insight_write_hook_for_test(Some(Arc::new(|written| {
                if written {
                    Err("simulated failure after the write".to_owned())
                } else {
                    Ok(())
                }
            })));
        node.collector.flush_insights();
        node.collector.set_insight_write_hook_for_test(None);
        node.accept(&[event("source", "waiting", "sku")]).await;
        assert_eq!(node.collector.pending_insight_events(), 2);

        if replicated {
            replicated_move(&node.manager, "source", "docs").await;
        } else {
            pending_move(&node.manager, "source", "docs").await;
        }
        node.accept(&[event("source", "late", "sku")]).await;
        node.collector.flush_insights();
        assert_eq!(node.collector.pending_insight_events(), 0);
        assert_eq!(node.dropped(), 3);
        assert_eq!(node.stored("docs").await, kept, "replicated: {replicated}");
        assert!(!node.analytics_exist("source"));
        node.assert_all_room_returned();

        node.manager.create_tenant("source").unwrap();
        node.accept(&[event("source", "new", "sku"), event("docs", "next", "sku")])
            .await;
        assert_eq!(node.stored("source").await, ["new"]);
        assert!(node.stored("docs").await.contains(&"next".to_owned()));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deletion_between_reservation_and_record_wins() {
    let node = Node::new(&["docs", "other"]);
    let events = json!([event("docs", "late", "sku"), event("other", "kept", "sku")]);
    let parsed: Vec<InsightEvent> = serde_json::from_value(events.clone()).unwrap();
    // The request takes this lock after it reserved its room.
    let owner = event_idempotency_lock(
        "app-delete",
        &event_idempotency_scope(&parsed),
        "deletion-between",
    )
    .lock()
    .await;
    let request = Request::builder()
        .method(Method::POST)
        .uri("/1/events")
        .header("content-type", "application/json")
        .header("x-algolia-application-id", "app-delete")
        .header(IDEMPOTENCY_HEADER, "deletion-between")
        .body(Body::from(json!({ "events": events }).to_string()))
        .unwrap();
    let posted = tokio::spawn(node.app.clone().oneshot(request));
    tokio::time::timeout(WAIT, async {
        while node.collector.pending_insight_events() != 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the request reserved its room");
    node.manager
        .delete_tenant(&"docs".to_string())
        .await
        .unwrap();
    drop(owner);
    let response = tokio::time::timeout(WAIT, posted)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(node.stored("other").await, ["kept"]);
    assert!(node.stored("docs").await.is_empty());
    assert!(!node.analytics_exist("docs"));
    assert_eq!(node.dropped(), 1);
    node.assert_all_room_returned();
}

/// Creating an index takes its load lock and then the event lock; an event
/// must never wait for the first while it holds the second.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creating_an_index_and_posting_its_events_do_not_block_each_other() {
    let node = Node::new(&[]);
    for n in 0..25 {
        let name = format!("docs-{n}");
        let created = Arc::new(AtomicBool::new(false));
        let creating = {
            let (manager, name) = (Arc::clone(&node.manager), name.clone());
            let created = Arc::clone(&created);
            tokio::task::spawn_blocking(move || {
                manager.create_tenant(&name).unwrap();
                created.store(true, Ordering::SeqCst);
            })
        };
        tokio::time::timeout(WAIT, async {
            while !created.load(Ordering::SeqCst) {
                node.accept(&[event(&name, "during", "sku")]).await;
            }
            creating.await.unwrap();
        })
        .await
        .expect("creation and events wait for each other");
        node.accept(&[event(&name, "after", "sku")]).await;
        assert!(node.stored(&name).await.contains(&"after".to_owned()));
    }
}
