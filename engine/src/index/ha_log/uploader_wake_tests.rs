//! Observe the real uploader future, rather than inferring idle work from latency.
use super::*;
use crate::types::Document;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};

#[derive(Default)]
struct Observation {
    polls: AtomicUsize,
    parked: AtomicBool,
    finished: AtomicBool,
}

async fn until(condition: impl FnMut() -> bool) -> bool {
    until_since(std::time::Instant::now(), condition).await
}

async fn until_since(started: std::time::Instant, mut condition: impl FnMut() -> bool) -> bool {
    // Keep this runtime runnable: a paused Tokio clock must not auto-advance
    // to the very upload tick whose absence the event test is proving.
    let limit = started + Duration::from_secs(2);
    loop {
        let ready = condition();
        // A captured start can precede this task's next poll. Readiness must
        // not bypass an already elapsed committed-work budget.
        if std::time::Instant::now() >= limit {
            return false;
        }
        if ready {
            return true;
        }
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn elapsed_committed_work_budget_refuses_an_already_ready_condition() {
    assert!(until_since(std::time::Instant::now(), || true).await);
    let committed = std::time::Instant::now() - Duration::from_secs(3);
    assert!(!until_since(committed, || false).await);
    assert!(
        !until_since(committed, || true).await,
        "a ready predicate must not bypass its captured 2s deadline"
    );
}

async fn fixture(
    root: &Path,
    pipeline: bool,
) -> (MockServer, Arc<IndexManager>, Arc<HaLog>, Arc<IndexUpload>) {
    let server = MockServer::start().await;
    super::tests::mock_persistent_log(&server).await;
    let manager = IndexManager::new(root);
    manager.create_tenant("docs").unwrap();
    let mut config = super::tests::config(&server.uri());
    config.pipeline = pipeline;
    config.io_timeout = Duration::from_secs(2);
    config.ack_timeout = Duration::from_secs(5);
    // Independent fencing/follower checks are real protocol work. Isolate the
    // uploader's idle behavior within this configured protocol deadline.
    config.poll_interval = Duration::from_secs(60);
    manager.enable_ha_log(config).await.unwrap();
    let log = Arc::clone(manager.ha_log().unwrap());
    assert!(log.promote(&manager, "docs", 1).await.unwrap());
    write(&manager, "seed").await;
    let upload = log.index_upload("docs").unwrap();
    // Replace, never overlap, the real background worker with its observed
    // future. The seed is already remotely confirmed before joining workers.
    let workers = std::mem::take(&mut *upload.workers.lock().unwrap());
    for worker in &workers {
        worker.abort();
    }
    for worker in workers {
        let _ = worker.await;
    }
    (server, manager, log, upload)
}

async fn write(manager: &IndexManager, id: &str) {
    manager
        .add_documents_durable(
            "docs",
            vec![Document::from_json(&serde_json::json!({
                "objectID":id,"marker":"accepted"
            }))
            .unwrap()],
        )
        .await
        .unwrap();
    // Callers establish an idle or committed-work fixture after this helper.
    // No previous APPLY notification may leak into their captured observation.
    assert!(manager.wait_for_pending_tasks(Duration::from_secs(5)).await);
}

fn observe(
    manager: &Arc<IndexManager>,
    log: &Arc<HaLog>,
    upload: &Arc<IndexUpload>,
) -> (Arc<Observation>, tokio::task::JoinHandle<()>) {
    let observation = Arc::new(Observation::default());
    let seen = Arc::clone(&observation);
    let future = run_uploader(
        Arc::downgrade(manager),
        Arc::downgrade(log),
        "docs".into(),
        Arc::clone(upload),
    );
    let worker = tokio::spawn(async move {
        tokio::pin!(future);
        futures::future::poll_fn(|cx| {
            seen.polls.fetch_add(1, Ordering::AcqRel);
            seen.parked.store(false, Ordering::Release);
            let result = future.as_mut().poll(cx);
            seen.parked.store(result.is_pending(), Ordering::Release);
            result
        })
        .await;
        seen.finished.store(true, Ordering::Release);
    });
    (observation, worker)
}

async fn finish(manager: &IndexManager, worker: tokio::task::JoinHandle<()>) {
    worker.abort();
    let _ = worker.await;
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn idle_uploader_has_no_store_calls_or_wakes_for_two_seconds() {
    let _credentials = super::tests::Credentials::local();
    for pipeline in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (server, manager, log, upload) = fixture(root.path(), pipeline).await;
        let (seen, worker) = observe(&manager, &log, &upload);
        assert!(until(|| seen.parked.load(Ordering::Acquire)).await);
        let polls = seen.polls.load(Ordering::Acquire);
        let calls = server.received_requests().await.unwrap().len();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let after = seen.polls.load(Ordering::Acquire);
        let after_calls = server.received_requests().await.unwrap().len();
        let alive = !worker.is_finished();
        finish(&manager, worker).await;
        assert!(alive, "an exited uploader is not an idle uploader");
        assert_eq!(calls, after_calls, "idle uploader called the store");
        assert_eq!(polls, after, "idle uploader woke without an event");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn idle_uploader_publishes_committed_row_with_timer_clock_frozen() {
    let _credentials = super::tests::Credentials::local();
    for pipeline in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (_server, manager, log, upload) = fixture(root.path(), pipeline).await;
        let (seen, worker) = observe(&manager, &log, &upload);
        assert!(until(|| seen.parked.load(Ordering::Acquire)).await);
        let through = upload.confirmed.load(Ordering::Acquire) + 1;
        tokio::time::pause();
        let writer = Arc::clone(&manager);
        let task = tokio::spawn(async move { write(&writer, "event").await });
        // Publication is the remote confirmation frontier. The caller's
        // separate5ms confirmation poll is deliberately outside this proof.
        let without_tick = until(|| upload.confirmed.load(Ordering::Acquire) >= through).await;
        // Let main's old timer finish an unacknowledged request before cleanup
        // and the RED assertion. No accepted record is discarded by the test.
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        let cursor = upload.journal.lock().await.cursor.clone();
        let bytes = upload
            .config
            .get(&log_key("unique-docs", cursor.slot))
            .await
            .unwrap()
            .unwrap();
        let object: LogObject = serde_json::from_slice(&bytes).unwrap();
        assert!(object
            .entries
            .iter()
            .any(|row| row.payload["objectID"] == "event"));
        finish(&manager, worker).await;
        assert!(
            without_tick,
            "committed row needed the uploader's timer tick"
        );
    }
}

struct RetryCalls {
    puts: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    gets: Arc<std::sync::Mutex<Vec<std::time::Instant>>>,
}

async fn retry_store(server: &MockServer, upload: &IndexUpload) -> RetryCalls {
    let next = upload.journal.lock().await.cursor.slot + 1;
    let slot = format!("/test/{}", log_key("unique-docs", next));
    let puts = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
    let stored = Arc::new(std::sync::Mutex::new(None::<Vec<u8>>));
    let gets = Arc::new(std::sync::Mutex::new(Vec::<std::time::Instant>::new()));
    let (attempts, object) = (Arc::clone(&puts), Arc::clone(&stored));
    Mock::given(path(&slot))
        .and(wiremock::matchers::method("PUT"))
        .respond_with(move |request: &wiremock::Request| {
            assert_eq!(request.headers["if-none-match"], "*");
            let mut attempts = attempts.lock().unwrap();
            attempts.push(request.body.clone());
            if attempts.len() == 1 {
                return ResponseTemplate::new(503); // request lost before storage
            }
            let mut object = object.lock().unwrap();
            if object.is_some() {
                return ResponseTemplate::new(412);
            }
            *object = Some(request.body.clone());
            ResponseTemplate::new(200)
        })
        .with_priority(1)
        .mount(server)
        .await;
    let (reads, object) = (Arc::clone(&gets), Arc::clone(&stored));
    Mock::given(path(&slot))
        .and(wiremock::matchers::method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            let mut reads = reads.lock().unwrap();
            reads.push(std::time::Instant::now());
            if reads.len() == 1 {
                // A forbidden read leaves the PUT uncertain but is terminal to
                // the transport policy. This tests the uploader's own100ms
                // schedule, not a recoverable read inside one settlement.
                return ResponseTemplate::new(403);
            }
            object.lock().unwrap().as_ref().map_or_else(
                || ResponseTemplate::new(404),
                |bytes| ResponseTemplate::new(200).set_body_bytes(bytes.clone()),
            )
        })
        .with_priority(1)
        .mount(server)
        .await;
    RetryCalls { puts, gets }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn uncertain_upload_keeps_retry_deadline_then_returns_to_idle() {
    let _credentials = super::tests::Credentials::local();
    for pipeline in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (server, manager, log, upload) = fixture(root.path(), pipeline).await;
        let RetryCalls { puts, gets } = retry_store(&server, &upload).await;
        let (seen, worker) = observe(&manager, &log, &upload);
        let writer = Arc::clone(&manager);
        let first = tokio::spawn(async move { write(&writer, "retry").await });
        assert!(until(|| !gets.lock().unwrap().is_empty()).await);
        // A new committed row is a wake, but must not move an uncertain slot's
        // retry deadline forward or back.
        write(&manager, "during-retry").await;
        first.await.unwrap();
        let retry_delay = {
            let reads = gets.lock().unwrap();
            assert!(reads.len() >= 3);
            reads[1].duration_since(reads[0])
        };
        let attempts = puts.lock().unwrap().clone();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0], attempts[1], "retry changed journaled bytes");
        assert!(
            retry_delay >= Duration::from_millis(100),
            "new work shortened retry: {retry_delay:?}"
        );
        assert!(
            retry_delay < Duration::from_secs(2),
            "scheduled retry stalled"
        );
        assert!(until(|| seen.parked.load(Ordering::Acquire)).await);
        let polls = seen.polls.load(Ordering::Acquire);
        let calls = server.received_requests().await.unwrap().len();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let after = seen.polls.load(Ordering::Acquire);
        let after_calls = server.received_requests().await.unwrap().len();
        let alive = !worker.is_finished();
        finish(&manager, worker).await;
        assert!(alive);
        assert_eq!(calls, after_calls);
        assert_eq!(polls, after, "retry did not return to quiet idle");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn committed_notification_drains_backlog_across_log_object_boundary() {
    let _credentials = super::tests::Credentials::local();
    for pipeline in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (_server, manager, log, upload) = fixture(root.path(), pipeline).await;
        let before = upload.journal.lock().await.cursor.slot;
        let (_seen, worker) = observe(&manager, &log, &upload);
        // One commit/notification, more than one immutable object. No later
        // write can accidentally wake the uploader to finish this backlog.
        let documents = (0..3)
            .map(|n| {
                Document::from_json(&serde_json::json!({
                    "objectID":format!("backlog-{n}"),"padding":"x".repeat(3*1024*1024-1024)
                }))
                .unwrap()
            })
            .collect();
        manager
            .add_documents_durable("docs", documents)
            .await
            .unwrap();
        let after = upload.journal.lock().await.cursor.slot;
        let mut ids = BTreeSet::new();
        for slot in before + 1..=after {
            let bytes = upload
                .config
                .get(&log_key("unique-docs", slot))
                .await
                .unwrap()
                .unwrap();
            let object: LogObject = serde_json::from_slice(&bytes).unwrap();
            ids.extend(
                object
                    .entries
                    .iter()
                    .map(|row| row.payload["objectID"].as_str().unwrap().to_owned()),
            );
        }
        finish(&manager, worker).await;
        assert_eq!(after, before + 2);
        assert_eq!(ids, (0..3).map(|n| format!("backlog-{n}")).collect());
    }
}

#[tokio::test(start_paused = true)]
async fn promotion_control_wake_dispatches_before_retry_deadline() {
    for delay in [Duration::from_millis(100), Duration::from_secs(1)] {
        let config = super::tests::config("http://127.0.0.1:1");
        let upload = IndexUpload::new(
            &config,
            IndexRegistration {
                tenant_id: "docs".into(),
                identity: "unique-docs".into(),
                bucket: "test".into(),
                region: "us-east-1".into(),
                prefix: String::new(),
                snapshots: false,
            },
            uuid::Uuid::new_v4(),
        );
        let schedule = UploadSchedule::RetryAfter(delay);
        let waiting = wait_for_upload(&upload, &schedule);
        tokio::pin!(waiting);
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        let root = tempfile::tempdir().unwrap();
        // Same durable-fact-before-control-notification order as roles::promote.
        let mut journal = upload.journal.lock().await;
        journal.promotion_intent = Some(1);
        journal.save(&root.path().join(STATE_FILE)).unwrap();
        drop(journal);
        upload.wake.notify_one();
        assert!(
            matches!(
                futures::poll!(waiting.as_mut()),
                std::task::Poll::Ready(true)
            ),
            "promotion was delayed behind a retry with the timer clock frozen"
        );
    }
}

// Native preparation has its own 30s wall limit. Keep the paused runtime
// runnable until the real post-commit notification records when work exists;
// the separate 2s uploader assertion starts at that captured notification.
async fn committed_at(
    notice: &std::sync::Mutex<Option<std::time::Instant>>,
    step: &str,
    pipeline: bool,
) -> std::time::Instant {
    committed_before(
        notice,
        std::time::Instant::now() + Duration::from_secs(30),
        step,
        pipeline,
    )
    .await
}

async fn committed_before(
    notice: &std::sync::Mutex<Option<std::time::Instant>>,
    deadline: std::time::Instant,
    step: &str,
    pipeline: bool,
) -> std::time::Instant {
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "native {step} did not become visible within 30s: pipeline={pipeline}"
        );
        if let Some(started) = *notice.lock().unwrap() {
            return started;
        }
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn native_commit_preparation_deadline_names_step_and_pipeline() {
    for (step, pipeline) in [("first commit", false), ("second commit", true)] {
        let task = tokio::spawn(async move {
            committed_before(
                &std::sync::Mutex::new(None),
                std::time::Instant::now() - Duration::from_secs(1),
                step,
                pipeline,
            )
            .await
        });
        let outcome = tokio::time::timeout(Duration::from_millis(50), task).await;
        let error = outcome
            .expect("native preparation ignored its wall-clock limit")
            .expect_err("a missing committed notification must fail preparation");
        assert!(error.is_panic());
        let message = error.to_string();
        assert!(message.contains(step), "missing step: {message}");
        assert!(
            message.contains(&format!("pipeline={pipeline}")),
            "missing pipeline: {message}"
        );
        assert!(message.contains("30s"), "missing limit: {message}");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn committed_row_wake_is_observed_during_pending_retry_without_moving_deadline() {
    let _credentials = super::tests::Credentials::local();
    for pipeline in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (server, manager, log, upload) = fixture(root.path(), pipeline).await;
        let (seen, worker) = observe(&manager, &log, &upload);
        write(&manager, "retry-second-seed").await;
        let RetryCalls { puts, gets } = retry_store(&server, &upload).await;
        // Keep the real durable-delete fixture. Deletes alone still failed
        // 2/500; starting the uploader clock after native commit fixed the
        // observed initial-check timing coupling. Save wake tests remain above.
        let notice = Arc::new(std::sync::Mutex::new(None));
        let committed = Arc::clone(&notice);
        *upload.on_committed_notification.lock().unwrap() = Some(Arc::new(move || {
            *committed.lock().unwrap() = Some(std::time::Instant::now());
        }));
        tokio::time::pause();
        let setup_wall = std::time::Instant::now();
        let setup_clock = tokio::time::Instant::now();
        let first = manager
            .admit_deletions_durable_for_test("docs", vec!["seed".into()])
            .unwrap();
        let first_committed = committed_at(&notice, "first commit", pipeline).await;
        eprintln!(
            "retry timeline pipeline={pipeline}: first committed after {:?}, clock={:?}",
            first_committed.duration_since(setup_wall),
            setup_clock.elapsed()
        );
        // One-thread runtime: an unlocked journal after the failed GET means
        // upload_once returned and the observed worker parked on its retry.
        // Its 2s budget starts at the actual committed notification, even if
        // this task is not polled immediately after that notification.
        assert!(
            until_since(first_committed, || gets.lock().unwrap().len() == 1
                && upload.journal.try_lock().is_ok()
                && seen.parked.load(Ordering::Acquire))
            .await,
            "initial retry setup failed: pipeline={pipeline} wall={:?} clock={:?} task={:?} puts={} gets={} parked={} polls={} finished={} journal={:?} held={:?}",
            setup_wall.elapsed(),
            setup_clock.elapsed(),
            manager.get_task(&first.id).map(|task| { let sequence = task.ha_source_seq(); (task.status, sequence) }),
            puts.lock().unwrap().len(),
            gets.lock().unwrap().len(),
            seen.parked.load(Ordering::Acquire),
            seen.polls.load(Ordering::Acquire),
            seen.finished.load(Ordering::Acquire),
            upload.journal.try_lock().ok().map(|journal| (journal.cursor.source_seq, journal.pending.as_ref().map(|pending| pending.slot))),
            upload.held.lock().unwrap().as_ref(),
        );
        // Arm the same100ms Tokio timer as the worker. Sleep has millisecond
        // granularity; compare readiness rather than assuming exact nanoseconds.
        let baseline_retry = tokio::time::sleep(Duration::from_millis(100));
        tokio::pin!(baseline_retry);
        assert!(futures::poll!(baseline_retry.as_mut()).is_pending());
        tokio::time::advance(Duration::from_millis(50)).await;
        let polls = seen.polls.load(Ordering::Acquire);
        *notice.lock().unwrap() = None;
        let second_admitted = std::time::Instant::now();
        let second = manager
            .admit_deletions_durable_for_test("docs", vec!["retry-second-seed".into()])
            .unwrap();
        let second_committed = committed_at(&notice, "second commit", pipeline).await;
        eprintln!(
            "retry timeline pipeline={pipeline}: second committed after {:?}, clock={:?}",
            second_committed.duration_since(second_admitted),
            setup_clock.elapsed()
        );
        // Positive evidence: this row really committed and its notification
        // really polled the pending uploader, with virtual time still frozen.
        assert!(
            until_since(second_committed, || manager
                .get_task(&second.id)
                .is_ok_and(|task| task.status == crate::types::TaskStatus::Succeeded)
                && seen.polls.load(Ordering::Acquire) > polls
                && upload.journal.try_lock().is_ok()
                && seen.parked.load(Ordering::Acquire))
            .await,
            "second committed wake failed: pipeline={pipeline} since_commit={:?} clock={:?} task={:?} puts={} gets={} parked={} polls={}/{} finished={} held={:?}",
            second_committed.elapsed(), setup_clock.elapsed(),
            manager.get_task(&second.id).map(|task| { let sequence = task.ha_source_seq(); (task.status, sequence) }),
            puts.lock().unwrap().len(), gets.lock().unwrap().len(),
            seen.parked.load(Ordering::Acquire), seen.polls.load(Ordering::Acquire), polls,
            seen.finished.load(Ordering::Acquire), upload.held.lock().unwrap().as_ref(),
        );
        assert_eq!(
            gets.lock().unwrap().len(),
            1,
            "committed wake shortened retry"
        );
        assert!(upload.journal.lock().await.pending.is_some());
        let through = manager
            .get_task(&second.id)
            .unwrap()
            .ha_source_seq()
            .unwrap();
        tokio::time::advance(Duration::from_millis(49)).await;
        assert_eq!(gets.lock().unwrap().len(), 1, "retry fired before100ms");
        tokio::time::advance(Duration::from_millis(1)).await;
        baseline_retry.as_mut().await;
        let completed = until(|| upload.confirmed.load(Ordering::Acquire) >= through).await;
        let journal = upload.journal.try_lock().ok().map(|journal| {
            (
                journal.cursor.source_seq,
                journal.pending.as_ref().map(|pending| pending.slot),
            )
        });
        assert!(completed,
            "committed wake postponed100ms retry: confirmed={} through={through} gets={} journal={journal:?} held={:?}",
            upload.confirmed.load(Ordering::Acquire), gets.lock().unwrap().len(),
            upload.held.lock().unwrap().as_ref());
        tokio::time::resume();
        manager.wait_for_write_durable(&first.id).await.unwrap();
        manager.wait_for_write_durable(&second.id).await.unwrap();
        let attempts = puts.lock().unwrap().clone();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0], attempts[1]);
        let pending: LogObject = serde_json::from_slice(&attempts[0]).unwrap();
        let next = upload
            .config
            .get(&log_key("unique-docs", pending.slot + 1))
            .await
            .unwrap()
            .unwrap();
        let following: LogObject = serde_json::from_slice(&next).unwrap();
        for (object, id, seq) in [
            (&pending, "seed", through - 1),
            (&following, "retry-second-seed", through),
        ] {
            assert_eq!(object.entries.len(), 1);
            assert_eq!(object.entries[0].op_type, "delete");
            assert_eq!(object.entries[0].payload["objectID"], id);
            assert_eq!(object.entries[0].seq, seq);
            assert!(manager.get_document("docs", id).unwrap().is_none());
        }
        *upload.on_committed_notification.lock().unwrap() = None;
        finish(&manager, worker).await;
    }
}

fn admit(manager: &IndexManager, id: &str) -> crate::types::TaskInfo {
    manager
        .admit_documents_durable(
            "docs",
            vec![Document::from_json(&serde_json::json!({"objectID":id})).unwrap()],
        )
        .unwrap()
}

async fn native_sequence(manager: &IndexManager, task: &crate::types::TaskInfo) -> u64 {
    assert!(
        until(|| manager
            .get_task(&task.id)
            .is_ok_and(|task| task.status == crate::types::TaskStatus::Succeeded))
        .await
    );
    manager.get_task(&task.id).unwrap().ha_source_seq().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn wake_contract_commit_notification_follows_durable_mark_on_multiple_threads() {
    let _credentials = super::tests::Credentials::local();
    for pipeline in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (_server, manager, log, upload) = fixture(root.path(), pipeline).await;
        let checks = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&checks);
        *upload.before_upload_wait.lock().unwrap() = Some(Arc::new(move || {
            count.fetch_add(1, Ordering::AcqRel);
        }));
        let (seen, worker) = observe(&manager, &log, &upload);
        assert!(
            until(|| checks.load(Ordering::Acquire) > 0 && seen.parked.load(Ordering::Acquire))
                .await
        );
        let before = checks.load(Ordering::Acquire);
        let entered = Arc::new(AtomicBool::new(false));
        let reached = Arc::clone(&entered);
        let weak = Arc::downgrade(&upload);
        let (release, barrier) = std::sync::mpsc::sync_channel::<()>(1);
        let barrier = std::sync::Mutex::new(barrier);
        let oplog = manager.get_existing_oplog("docs").unwrap().unwrap();
        // Observe the real notification separately from the injected pulse.
        // Even an extra early permit cannot hide a misplaced real notification.
        let early = Arc::new(AtomicBool::new(false));
        let notices = Arc::new(AtomicUsize::new(0));
        let observed_early = Arc::clone(&early);
        let observed_notices = Arc::clone(&notices);
        let expected = oplog.committed_read_ceiling().unwrap() + 1;
        let frontier = Arc::downgrade(&oplog);
        *upload.on_committed_notification.lock().unwrap() = Some(Arc::new(move || {
            let committed = frontier
                .upgrade()
                .unwrap()
                .committed_read_ceiling()
                .unwrap();
            if committed < expected {
                observed_early.store(true, Ordering::Release);
            }
            observed_notices.fetch_add(1, Ordering::AcqRel);
        }));
        let guard = oplog.before_committed_mark_hook_for_test(Arc::new(move || {
            // Consume a pre-mark wake on another runtime thread. Moving the
            // real notification here must not be enough for this test.
            weak.upgrade().unwrap().committed_wake.notify_one();
            reached.store(true, Ordering::Release);
            barrier
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }));
        let task = admit(&manager, "after-mark");
        let reached = until(|| entered.load(Ordering::Acquire)).await;
        let parked_before_mark = reached
            && until(|| {
                checks.load(Ordering::Acquire) > before && seen.parked.load(Ordering::Acquire)
            })
            .await;
        release.send(()).unwrap();
        let through = native_sequence(&manager, &task).await;
        drop(guard);
        let timely = until(|| upload.confirmed.load(Ordering::Acquire) >= through).await;
        upload.wake.notify_one(); // rescue broken builds before asserting
        manager.wait_for_write_durable(&task.id).await.unwrap();
        finish(&manager, worker).await;
        assert!(
            parked_before_mark,
            "uploader did not consume the pre-mark wake"
        );
        assert!(
            notices.load(Ordering::Acquire) > 0,
            "no real commit notification observed"
        );
        assert!(
            !early.load(Ordering::Acquire),
            "real commit notification preceded the durable mark"
        );
        assert!(
            timely,
            "durable mark published without a subsequent notification"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn wake_contract_commit_between_check_and_subscription_is_retained() {
    let _credentials = super::tests::Credentials::local();
    for pipeline in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (_server, manager, log, upload) = fixture(root.path(), pipeline).await;
        let entered = Arc::new(AtomicBool::new(false));
        let reached = Arc::clone(&entered);
        let (release, barrier) = std::sync::mpsc::sync_channel::<()>(1);
        let barrier = std::sync::Mutex::new(barrier);
        *upload.before_upload_wait.lock().unwrap() = Some(Arc::new(move || {
            if !reached.swap(true, Ordering::AcqRel) {
                barrier
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
        }));
        let (_seen, worker) = observe(&manager, &log, &upload);
        let reached = until(|| entered.load(Ordering::Acquire)).await;
        let task = admit(&manager, "between-check-and-wait");
        let through = native_sequence(&manager, &task).await;
        // The real commit completed with no uploader notification subscribed.
        *upload.before_upload_wait.lock().unwrap() = None;
        release.send(()).unwrap();
        let timely = until(|| upload.confirmed.load(Ordering::Acquire) >= through).await;
        upload.wake.notify_one();
        manager.wait_for_write_durable(&task.id).await.unwrap();
        finish(&manager, worker).await;
        assert!(reached, "uploader did not reach the check/wait barrier");
        assert!(
            timely,
            "commit between check and wait lost its stored permit"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn wake_contract_restart_uploads_existing_backlog_without_a_new_write() {
    let _credentials = super::tests::Credentials::local();
    for pipeline in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (_server, manager, log, upload) = fixture(root.path(), pipeline).await;
        let config = upload.config.clone();
        let task = admit(&manager, "on-disk-backlog");
        let through = native_sequence(&manager, &task).await;
        assert!(upload.confirmed.load(Ordering::Acquire) < through);
        manager.graceful_shutdown().await;
        drop((manager, log, upload));
        let restarted = IndexManager::new(root.path());
        restarted.enable_ha_log(config).await.unwrap();
        let log = Arc::clone(restarted.ha_log().unwrap());
        let upload = log.index_upload("docs").unwrap();
        // No admission here: only the pre-existing disk rows can wake it.
        let timely = until(|| upload.confirmed.load(Ordering::Acquire) >= through).await;
        upload.wake.notify_one();
        assert!(until(|| upload.confirmed.load(Ordering::Acquire) >= through).await);
        let cursor = upload.journal.lock().await.cursor.clone();
        let bytes = upload
            .config
            .get(&log_key("unique-docs", cursor.slot))
            .await
            .unwrap()
            .unwrap();
        let object: LogObject = serde_json::from_slice(&bytes).unwrap();
        assert!(object
            .entries
            .iter()
            .any(|row| row.payload["objectID"] == "on-disk-backlog"));
        restarted.graceful_shutdown().await;
        assert!(timely, "same-folder startup backlog waited for the60s poll");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn wake_contract_retirement_ends_idle_wait_immediately() {
    let _credentials = super::tests::Credentials::local();
    for pipeline in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (_server, manager, log, upload) = fixture(root.path(), pipeline).await;
        let (seen, worker) = observe(&manager, &log, &upload);
        assert!(until(|| seen.parked.load(Ordering::Acquire)).await);
        log.track_index_worker(
            &HaIndexContext {
                upload: Arc::clone(&upload),
            },
            worker,
        );
        let owner = Arc::clone(&log);
        let data = Arc::clone(&manager);
        let retirement =
            tokio::spawn(async move { owner.retire_index(&data, "docs", "unique-docs", ()).await });
        let timely = until(|| seen.finished.load(Ordering::Acquire)).await;
        upload.wake.notify_one();
        let outcome = tokio::time::timeout(Duration::from_secs(5), retirement)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, RemovalOutcome::Removed));
        manager.graceful_shutdown().await;
        assert!(timely, "retirement waited for the idle protocol poll");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn wake_contract_hold_ends_idle_wait_immediately() {
    let _credentials = super::tests::Credentials::local();
    for pipeline in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (_server, manager, log, upload) = fixture(root.path(), pipeline).await;
        let (seen, worker) = observe(&manager, &log, &upload);
        assert!(until(|| seen.parked.load(Ordering::Acquire)).await);
        upload.set_hold("test generation held".into());
        let timely = until(|| seen.finished.load(Ordering::Acquire)).await;
        upload.wake.notify_one();
        finish(&manager, worker).await;
        assert!(timely, "held generation waited for the idle protocol poll");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn wake_contract_idle_uses_the_same_cursor_as_object_creation() {
    let _credentials = super::tests::Credentials::local();
    for pipeline in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (_server, manager, _log, upload) = fixture(root.path(), pipeline).await;
        let confirmed = upload.confirmed.swap(0, Ordering::AcqRel);
        let mut poll_at = tokio::time::Instant::now() + Duration::from_secs(60);
        let schedule =
            advance_writer(&manager, &upload.config, "docs", &upload, &mut poll_at).await;
        upload.confirmed.store(confirmed, Ordering::Release);
        manager.graceful_shutdown().await;
        assert!(
            matches!(schedule, Some(UploadSchedule::At(_))),
            "readiness disagreed with object creation and would busy-spin"
        );
    }
}
