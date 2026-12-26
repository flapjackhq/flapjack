//! Foreign-only observation must survive a stalled own renewal APPLY.
use super::refresh_probe_tests::{begin_refresh, fail_apply_once, settled_running_copy};
use super::*;

async fn get_count(fixture: &Image, key: &str) -> usize {
    let expected = format!("/test/{key}");
    fixture
        .server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == "GET" && r.url.path() == expected.as_str())
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn renewal_observer_reads_foreign_successor_before_own_apply_releases() {
    let _credentials = tests::Credentials::local();
    let mut fixture = image(false, false, false).await;
    fixture.cfg.io_timeout = Duration::from_secs(1_800); // The event, not an I/O timeout, releases APPLY.
    fixture.cfg.pool = Arc::new(std::sync::OnceLock::new());
    let (manager, upload) = settled_running_copy(&fixture).await;
    let own = fail_apply_once(&fixture, &manager, &upload).await;
    let before = upload.journal.lock().await.clone();
    let own_key = log_key("unique-docs", before.pending.as_ref().unwrap().slot);
    Mock::given(method("GET"))
        .and(path(format!("/test/{own_key}")))
        .respond_with(ResponseTemplate::new(404))
        .with_priority(1)
        .mount(&fixture.server)
        .await;
    let own_read = probe_store_barrier::HeldGet::new(&fixture.cfg, own_key);
    let data = manager.clone();
    let renewing = upload.clone();
    let cfg = fixture.cfg.clone();
    let apply = tokio::spawn(async move { promotion::drive(&data, &cfg, "docs", &renewing).await });
    tokio::time::timeout(Duration::from_secs(5), own_read.entered())
        .await
        .unwrap();
    let mut remote = LogObject::decode_stored_after(&own, "docs", "unique-docs", &before.cursor)
        .unwrap()
        .1;
    let foreign = store(
        &fixture.cfg,
        &mut remote,
        "takeover",
        "foreign-renewal-writer",
        3,
        vec![],
    )
    .await;
    let read = Arc::new(tokio::sync::Notify::new());
    let seen = read.clone();
    let bytes = serde_json::to_vec(&foreign).unwrap();
    Mock::given(method("GET"))
        .and(path(format!(
            "/test/{}",
            log_key("unique-docs", foreign.slot)
        )))
        .respond_with(move |_: &wiremock::Request| {
            seen.notify_one();
            ResponseTemplate::new(200).set_body_bytes(bytes.clone())
        })
        .with_priority(1)
        .mount(&fixture.server)
        .await;
    let log = manager.ha_log().unwrap().clone();
    let context = HaIndexContext {
        upload: upload.clone(),
    };
    log.track_index_worker(
        &context,
        tokio::spawn(fencing::run_observer(
            Arc::downgrade(&manager),
            Arc::downgrade(&log),
            context.clone(),
        )),
    );
    // No uploader or manual request wakes the observer during this held APPLY.
    tokio::time::timeout(Duration::from_secs(5), read.notified())
        .await
        .expect("renewal never inspected the readable foreign successor");
    own_read.assert_unanswered();
    assert!(!apply.is_finished());
    assert_eq!(
        serde_json::to_vec(&*upload.journal.lock().await).unwrap(),
        serde_json::to_vec(&before).unwrap()
    );
    own_read.release();
    assert!(apply.await.unwrap().is_err());
    tokio::time::timeout(Duration::from_secs(5), async {
        while !upload.superseded.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("foreign renewal successor did not fence after APPLY released");
    assert_eq!(
        serde_json::to_vec(&*upload.journal.lock().await).unwrap(),
        serde_json::to_vec(&before).unwrap()
    );
    assert_eq!(upload.confirmed.load(Ordering::Acquire), 6);
    assert!(manager.search("docs", "", None, None, 10).is_err());
    assert!(manager.search("docs-view", "", None, None, 10).is_err());
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn renewal_scan_preserves_plan_and_end_and_ignores_unproved_takeovers() {
    let _credentials = tests::Credentials::local();
    for kind in ["missing", "own", "wrong-parent", "old-epoch"] {
        let fixture = image(false, false, false).await;
        let (manager, upload) = settled_running_copy(&fixture).await;
        let own = fail_apply_once(&fixture, &manager, &upload).await;
        let before = upload.journal.lock().await.clone();
        let mut base = LogObject::decode_stored_after(&own, "docs", "unique-docs", &before.cursor)
            .unwrap()
            .1;
        let key = log_key("unique-docs", base.slot + 1);
        if kind != "missing" {
            if kind == "wrong-parent" {
                base.hash = "f".repeat(64);
            }
            let writer = if kind == "own" {
                before.own_writer_id.as_str()
            } else {
                "foreign-renewal-writer"
            };
            let number = if kind == "old-epoch" { 1 } else { 3 };
            let mut object =
                LogObject::new("docs", "unique-docs", &base, vec![], writer, number).unwrap();
            object.record_type = "takeover".into();
            fixture
                .cfg
                .create(&key, &serde_json::to_vec(&object).unwrap())
                .await
                .unwrap();
        }
        upload.confirm_applied_end(std::time::Instant::now(), 37);
        let reads = get_count(&fixture, &key).await;
        fencing::observe_running_writer(&manager, &fixture.cfg, "docs", &upload, true)
            .await
            .unwrap();
        assert_eq!(
            get_count(&fixture, &key).await,
            reads + 1,
            "renewal skipped the stored claim successor: {kind}"
        );
        assert_eq!(
            serde_json::to_vec(&*upload.journal.lock().await).unwrap(),
            serde_json::to_vec(&before).unwrap()
        );
        assert_eq!(
            upload.end_confirmed_at_ms(),
            Some(37),
            "renewal published End: {kind}"
        );
        assert!(
            upload.held.lock().unwrap().is_none(),
            "renewal held on unproved takeover: {kind}"
        );
        assert_eq!(upload.confirmed.load(Ordering::Acquire), 6);
        manager.graceful_shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn renewal_fences_foreign_takeover_at_current_cursor_without_settlement() {
    let _credentials = tests::Credentials::local();
    let fixture = image(false, false, false).await;
    let (manager, upload) = settled_running_copy(&fixture).await;
    begin_refresh(&fixture, &upload).await;
    let before = upload.journal.lock().await.clone();
    let mut cursor = before.cursor.clone();
    store(
        &fixture.cfg,
        &mut cursor,
        "takeover",
        "foreign-renewal-writer",
        3,
        vec![],
    )
    .await;
    fencing::observe_running_writer(&manager, &fixture.cfg, "docs", &upload, true)
        .await
        .unwrap();
    assert!(
        upload.superseded.load(Ordering::Acquire),
        "renewal ignored a foreign takeover at the current cursor"
    );
    assert_eq!(
        serde_json::to_vec(&*upload.journal.lock().await).unwrap(),
        serde_json::to_vec(&before).unwrap()
    );
    assert_eq!(upload.confirmed.load(Ordering::Acquire), 6);
    manager.graceful_shutdown().await;
}
