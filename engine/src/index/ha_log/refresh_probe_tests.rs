//! A refresh owns its takeover until APPLY and the promotion plan finish.
use super::*;

pub(super) async fn settled_running_copy(fixture: &Image) -> (Arc<IndexManager>, Arc<IndexUpload>) {
    let (manager, upload) = running_copy(fixture).await;
    let gate = upload.apply_gate.lock().await;
    assert!(!upload_once(&manager, &fixture.cfg, "docs", &upload)
        .await
        .unwrap());
    drop(gate);
    assert_eq!(upload.confirmed.load(Ordering::Acquire), 6);
    (manager, upload)
}
pub(super) async fn begin_refresh(fixture: &Image, upload: &IndexUpload) {
    let _gate = upload.apply_gate.lock().await;
    let mut journal = upload.journal.lock().await;
    assert_eq!(journal.role, Role::Writer);
    journal.promotion_intent = Some(2);
    journal
        .save(&fixture.root.path().join("docs").join(STATE_FILE))
        .unwrap();
    upload.writable.store(false, Ordering::Release);
}
pub(super) async fn fail_apply_once(
    fixture: &Image,
    manager: &Arc<IndexManager>,
    upload: &IndexUpload,
) -> Vec<u8> {
    let slot = upload.journal.lock().await.cursor.slot + 1;
    let wire = Arc::new(std::sync::Mutex::new(None::<Vec<u8>>));
    let reply = wire.clone();
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = reads.clone();
    Mock::given(method("GET"))
        .and(path(format!("/test/{}", log_key("unique-docs", slot))))
        .respond_with(move |_: &wiremock::Request| {
            // Planning sees an empty slot; the first APPLY read alone fails.
            if seen.fetch_add(1, Ordering::AcqRel) < 2 {
                ResponseTemplate::new(404)
            } else {
                ResponseTemplate::new(200)
                    .set_body_bytes(reply.lock().unwrap().as_ref().unwrap().clone())
            }
        })
        .with_priority(2) // Leave priority 1 for a later, persistent APPLY fault.
        .mount(&fixture.server)
        .await;
    begin_refresh(fixture, upload).await;
    let error = promotion::drive(manager, &fixture.cfg, "docs", upload)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("checked promotion object is missing"),
        "{error}"
    );
    assert_eq!(reads.load(Ordering::Acquire), 2);
    let journal = upload.journal.lock().await;
    assert!(journal
        .promotion_plan
        .as_ref()
        .unwrap()
        .claimed_slot()
        .is_some());
    let bytes = journal.pending_wire.as_ref().unwrap().as_bytes().to_vec();
    *wire.lock().unwrap() = Some(bytes.clone());
    bytes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn refresh_own_claim_after_observer_capture_is_not_fenced() {
    let _credentials = tests::Credentials::local();
    let fixture = image(false, false, false).await;
    let (manager, upload) = settled_running_copy(&fixture).await;
    let arrived = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *upload.before_probe_read.lock().unwrap() = Some((arrived.clone(), release.clone()));
    let data = manager.clone();
    let observed = upload.clone();
    let cfg = fixture.cfg.clone();
    let observer = tokio::spawn(async move {
        fencing::observe_running_writer(&data, &cfg, "docs", &observed, true).await
    });
    tokio::time::timeout(Duration::from_secs(5), arrived.notified())
        .await
        .unwrap();
    fail_apply_once(&fixture, &manager, &upload).await;
    release.notify_one();
    observer.await.unwrap().unwrap();
    assert!(
        !upload.superseded.load(Ordering::Acquire),
        "observer fenced our own refresh claim"
    );
    assert!(upload.held.lock().unwrap().is_none());
    let mut poll_at = tokio::time::Instant::now() + Duration::from_secs(60);
    assert_eq!(
        advance_promotion(&manager, &fixture.cfg, "docs", &upload, &mut poll_at).await,
        Some(Duration::ZERO)
    );
    assert!(
        poll_at <= tokio::time::Instant::now(),
        "refresh delayed the next writer check"
    );
    let journal = upload.journal.lock().await;
    assert!(journal.promotion_intent.is_none() && journal.promotion_plan.is_none());
    assert!(upload.writable.load(Ordering::Acquire));
    drop(journal);
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn refresh_pending_claim_is_not_settled_by_observer() {
    let _credentials = tests::Credentials::local();
    let fixture = image(false, false, false).await;
    let (manager, upload) = settled_running_copy(&fixture).await;
    fail_apply_once(&fixture, &manager, &upload).await;
    fencing::observe_running_writer(&manager, &fixture.cfg, "docs", &upload, true)
        .await
        .unwrap();
    let journal = upload.journal.lock().await;
    assert_eq!(
        journal.promotion_intent,
        Some(2),
        "observer stole refresh settlement from its driver"
    );
    journal
        .promotion_plan
        .as_ref()
        .unwrap()
        .validate(&journal, "docs")
        .unwrap();
    assert!(!upload.writable.load(Ordering::Acquire));
    drop(journal);
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn own_takeover_never_counts_as_a_foreign_fence() {
    let _credentials = tests::Credentials::local();
    let fixture = image(false, false, false).await;
    let (manager, upload) = settled_running_copy(&fixture).await;
    let bytes = fail_apply_once(&fixture, &manager, &upload).await;
    let journal = upload.journal.lock().await.clone();
    assert!(
        !fencing::fence_takeover(&manager, "docs", &upload, &journal, &bytes).unwrap(),
        "own writer id was treated as foreign"
    );
    assert!(upload.held.lock().unwrap().is_none());
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn refresh_fences_foreign_takeovers_before_and_during_claim() {
    let _credentials = tests::Credentials::local();
    for before_claim in [true, false] {
        let fixture = image(false, false, false).await;
        let (manager, upload) = settled_running_copy(&fixture).await;
        let journal = upload.journal.lock().await.clone();
        let mut foreign = LogObject::new(
            "docs",
            "unique-docs",
            &journal.cursor,
            vec![],
            "foreign-refresh-writer",
            3,
        )
        .unwrap();
        foreign.record_type = "takeover".into();
        let bytes = serde_json::to_vec(&foreign).unwrap();
        let key = log_key("unique-docs", foreign.slot);
        let collision = Arc::new(std::sync::atomic::AtomicBool::new(false));
        if before_claim {
            fixture.cfg.create(&key, &bytes).await.unwrap();
        } else {
            let occupied = collision.clone();
            Mock::given(path(format!("/test/{key}")))
                .respond_with(move |r: &wiremock::Request| {
                    if r.method.as_str() == "PUT" {
                        occupied.store(true, Ordering::Release);
                        ResponseTemplate::new(412)
                    } else if occupied.load(Ordering::Acquire) {
                        ResponseTemplate::new(200).set_body_bytes(bytes.clone())
                    } else {
                        ResponseTemplate::new(404)
                    }
                })
                .with_priority(1)
                .mount(&fixture.server)
                .await;
        }
        begin_refresh(&fixture, &upload).await;
        assert!(!promotion::drive(&manager, &fixture.cfg, "docs", &upload)
            .await
            .unwrap());
        assert!(
            upload.superseded.load(Ordering::Acquire),
            "foreign refresh takeover escaped: before_claim={before_claim}"
        );
        assert!(manager.ha_log().unwrap().admit("docs").is_err());
        if !before_claim {
            assert!(collision.load(Ordering::Acquire));
        }
        manager.graceful_shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn post_promotion_probe_does_not_block_first_save() {
    let _credentials = tests::Credentials::local();
    let mut fixture = image(false, false, false).await;
    fixture.cfg.ack_timeout = Duration::from_secs(2);
    fixture.cfg.snapshot_timeout = Duration::from_secs(1_800);
    fixture.cfg.io_timeout = Duration::from_secs(1_800); // Keep the held GET from expiring and masking a blocked uploader.
    fixture.cfg.pool = Arc::new(std::sync::OnceLock::new());
    let manager = IndexManager::new(fixture.root.path());
    manager.enable_ha_log(fixture.cfg.clone()).await.unwrap();
    let log = manager.ha_log().unwrap().clone();
    let upload = log.index_upload("docs").unwrap();
    // Keep the existing uploader, including its real promotion-to-wait transition.
    let post_key = {
        let _gate = upload.apply_gate.lock().await;
        assert!(!upload_once(&manager, &fixture.cfg, "docs", &upload)
            .await
            .unwrap());
        log_key("unique-docs", upload.journal.lock().await.cursor.slot + 2)
    };
    let held = probe_store_barrier::HeldGet::new(&fixture.cfg, post_key);
    assert!(log.promote(&manager, "docs", 2).await.unwrap());
    tokio::time::timeout(Duration::from_secs(5), held.entered())
        .await
        .unwrap();
    std::fs::remove_file(fixture.root.path().join("hold-background-uploader")).unwrap();
    let save = manager
        .add_documents_durable(
            "docs",
            vec![
                crate::types::Document::from_json(&json!({"objectID":"first-after-refresh"}))
                    .unwrap(),
            ],
        )
        .await;
    assert!(
        save.is_ok(),
        "post-promotion check blocked the first save: {save:?}"
    );
    held.assert_unanswered();
    held.release();
    assert_eq!(upload.confirmed.load(Ordering::Acquire), 7);
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn refresh_pending_claim_remains_restartable_after_observation() {
    let _credentials = tests::Credentials::local();
    let fixture = image(false, false, false).await;
    let (manager, upload) = settled_running_copy(&fixture).await;
    fail_apply_once(&fixture, &manager, &upload).await;
    fencing::observe_running_writer(&manager, &fixture.cfg, "docs", &upload, true)
        .await
        .unwrap();
    manager.graceful_shutdown().await;
    drop(upload);
    drop(manager);
    // Reopen the persisted journal through the real startup validator and driver.
    let reopened = IndexManager::new(fixture.root.path());
    reopened.enable_ha_log(fixture.cfg.clone()).await.unwrap();
    let resumed = reopened.ha_log().unwrap().index_upload("docs").unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            assert!(
                resumed.held.lock().unwrap().is_none(),
                "refresh journal refused after restart"
            );
            if resumed.writable.load(Ordering::Acquire) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("restart did not finish the preserved refresh plan");
    let journal = resumed.journal.lock().await;
    assert!(journal.promotion_intent.is_none() && journal.promotion_plan.is_none());
    assert_eq!(journal.leadership.promotion_number, 2);
    assert_eq!(journal.cursor.source_seq, 6);
    drop(journal);
    assert_eq!(reopened.tenant_doc_count("docs"), Some(6));
    reopened.graceful_shutdown().await;
}
