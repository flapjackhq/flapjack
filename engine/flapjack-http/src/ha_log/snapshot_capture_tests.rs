//! The deletion deadline applies when retirement starts during the actual hold.
use super::*;
use crate::test_helpers::{EnvVarRestoreGuard, TestStateBuilder, ENV_MUTEX};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wiremock::{Mock, MockServer, ResponseTemplate};

pub(crate) async fn store() -> MockServer {
    let server = MockServer::start().await;
    let objects = Arc::new(std::sync::Mutex::new(BTreeMap::<String, Vec<u8>>::new()));
    Mock::given(wiremock::matchers::any()).respond_with(move |request: &wiremock::Request| {
        let query: BTreeMap<_, _> = request.url.query_pairs().into_owned().collect();
        let key = request.url.path().trim_start_matches("/capture-delete/").to_owned();
        let mut objects = objects.lock().unwrap();
        if request.method.as_str() == "GET" && query.contains_key("list-type") {
            let prefix = query.get("prefix").map(String::as_str).unwrap_or("");
            let after = query.get("start-after").map(String::as_str).unwrap_or("");
            let contents: String = objects.iter().filter(|(key, _)| key.starts_with(prefix) && key.as_str() > after)
                .map(|(key, body)| format!("<Contents><Key>{key}</Key><Size>{}</Size><LastModified>2026-12-03T00:00:00Z</LastModified></Contents>", body.len())).collect();
            return ResponseTemplate::new(200).set_body_string(format!("<ListBucketResult><Name>capture-delete</Name><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"));
        }
        match request.method.as_str() {
            "PUT" => {
                if objects.contains_key(&key) { return ResponseTemplate::new(412); }
                objects.insert(key, request.body.clone());
                ResponseTemplate::new(200)
            }
            "GET" => objects.get(&key).map(|bytes| ResponseTemplate::new(200).set_body_bytes(bytes.clone())).unwrap_or_else(|| ResponseTemplate::new(404)),
            _ => ResponseTemplate::new(405),
        }
    }).mount(&server).await;
    server
}

struct ReleaseArchive(PathBuf);
impl Drop for ReleaseArchive {
    fn drop(&mut self) {
        let _ = std::fs::write(self.0.with_extension("release"), "release");
    }
}

struct ReleaseCapture(Option<std::sync::mpsc::Sender<()>>);
impl ReleaseCapture {
    fn release(&mut self) {
        if let Some(send) = self.0.take() {
            let _ = send.send(());
        }
    }
}
impl Drop for ReleaseCapture {
    fn drop(&mut self) {
        self.release();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn retirement_requested_during_confirmed_capture_finishes_before_compression() {
    let _env = ENV_MUTEX.lock().unwrap();
    let server = store().await;
    let root = tempfile::tempdir().unwrap();
    let archive_gate = root.path().join("archive-held");
    let _release_archive = ReleaseArchive(archive_gate.clone());
    let _ha = EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1");
    let _bucket = EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "capture-delete");
    let _region = EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1");
    let _endpoint = EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", &server.uri());
    let _access = EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test");
    let _secret = EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test");
    let _token = EnvVarRestoreGuard::set("AWS_SESSION_TOKEN", "local-test");
    let _identities = EnvVarRestoreGuard::set(
        "FLAPJACK_HA_INDEX_IDENTITIES",
        r#"{"docs":"capture-delete"}"#,
    );
    let _prefix = EnvVarRestoreGuard::set("FLAPJACK_HA_S3_PREFIX", "capture-delete-proof");
    let _archive = EnvVarRestoreGuard::set(
        "FLAPJACK_HA_TEST_SNAPSHOT_ARCHIVE_GATE",
        archive_gate.to_str().unwrap(),
    );
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("docs").unwrap();
    let mut config = HaLogConfig::from_env().unwrap().unwrap();
    config.prepare_registrations(root.path()).unwrap();
    state.manager.enable_ha_log(config).await.unwrap();
    let manager = Arc::clone(&state.manager);
    let log = Arc::clone(manager.ha_log().unwrap());
    assert!(log.promote(&manager, "docs", 1).await.unwrap());
    manager
        .add_documents_durable(
            "docs",
            vec![flapjack::Document::from_json(&serde_json::json!({"objectID":"seed"})).unwrap()],
        )
        .await
        .unwrap();
    let context = log.index_context("docs").unwrap();
    assert_eq!(log.status("docs").await.unwrap()["source_seq"], 1);
    assert_eq!(
        manager.get_oplog("docs").unwrap().committed_seq().unwrap(),
        Some(1)
    );
    let (entered, reached) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let mut release_capture = ReleaseCapture(Some(release));
    let released = std::sync::Mutex::new(released);
    let _hook = flapjack::index::snapshot::set_ha_copy_hook_for_test(
        root.path().join("docs"),
        Arc::new(move || {
            entered.send(()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }),
    );
    let snapshot = {
        let manager = Arc::clone(&manager);
        tokio::spawn(async move { snapshot_to_s3(&manager, "docs").await })
    };
    tokio::task::spawn_blocking(move || reached.recv_timeout(Duration::from_secs(3)))
        .await
        .unwrap()
        .unwrap();
    let started = Instant::now();
    let mut retirement = {
        let manager = Arc::clone(&manager);
        let log = Arc::clone(&log);
        tokio::spawn(async move {
            log.retire_index(&manager, "docs", "capture-delete", ())
                .await
        })
    };
    while context.check_not_retired().is_ok() {
        assert!(started.elapsed() < Duration::from_secs(2));
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    release_capture.release();
    let completed = tokio::time::timeout(
        Duration::from_secs(3).saturating_sub(started.elapsed()),
        &mut retirement,
    )
    .await;
    let before_compression_finished = completed.is_ok();
    let archive_waiting = archive_gate.with_extension("reached").exists();
    let snapshot_puts = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| {
            request.method.as_str() == "PUT" && request.url.path().ends_with(".tar.gz")
        })
        .count();
    eprintln!("confirmed capture retirement: elapsed_ms={:.2}, completed={}, archive_waiting={}, snapshot_puts={}", started.elapsed().as_secs_f64()*1000.0, before_compression_finished, archive_waiting, snapshot_puts);
    assert_eq!(snapshot_puts, 0, "proof must end before any archive upload");
    // Always unblock/join the owned archive and retirement, including the red path.
    std::fs::write(archive_gate.with_extension("release"), "release").unwrap();
    if !before_compression_finished {
        retirement.await.unwrap().unwrap();
    }
    snapshot.await.unwrap().unwrap_err();
    assert!(!root.path().join("docs").exists());
    manager.graceful_shutdown().await;
    if !before_compression_finished {
        assert!(archive_waiting, "deadline miss was outside compression");
    }
    assert!(
        before_compression_finished,
        "retirement requested during hold exceeded3s while compression was held before upload"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn review_timeout_settle_keeps_one_second_retry_pacing() {
    use crate::test_helpers::{EnvVarRestoreGuard, TestStateBuilder, ENV_MUTEX};
    use axum::{
        extract::{Path, State},
        http::StatusCode,
    };
    use flapjack::index::manager::replacement_overlay_test_support::before_http_commit;
    use std::time::Duration;
    let _env = ENV_MUTEX.lock().unwrap();
    let store = store().await;
    let root = tempfile::tempdir().unwrap();
    let _vars = [
        EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_PIPELINE", "1"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "capture-delete"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", &store.uri()),
        EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test"),
        EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test"),
        EnvVarRestoreGuard::set("AWS_SESSION_TOKEN", "local-test"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_S3_PREFIX", "settle-retry-pacing"),
        EnvVarRestoreGuard::set(
            "FLAPJACK_HA_INDEX_IDENTITIES",
            r#"{"docs":"settle-retry-docs"}"#,
        ),
    ];
    let state = TestStateBuilder::new(&root).build_shared();
    state.manager.create_tenant("docs").unwrap();
    let mut cfg = HaLogConfig::from_env().unwrap().unwrap();
    cfg.ack_timeout = Duration::from_millis(250);
    cfg.prepare_registrations(root.path()).unwrap();
    state.manager.enable_ha_log(cfg).await.unwrap();
    assert!(state
        .manager
        .ha_log()
        .unwrap()
        .promote(&state.manager, "docs", 1)
        .await
        .unwrap());
    let (entered, observed) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    struct Release(Option<std::sync::mpsc::Sender<()>>);
    impl Drop for Release {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }
    let release = Release(Some(release));
    let released = std::sync::Mutex::new(released);
    let hook = before_http_commit(
        "docs",
        Arc::new(move |_| {
            entered.send(()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }),
    );
    state
        .manager
        .admit_ha_document_actions(
            "docs",
            vec![flapjack::index::write_queue::WriteAction::Upsert(
                flapjack::Document::from_json(&serde_json::json!({"objectID":"held"})).unwrap(),
            )],
        )
        .await
        .unwrap();
    tokio::task::spawn_blocking(move || observed.recv_timeout(Duration::from_secs(5)).unwrap())
        .await
        .unwrap();
    let response = settle(State(state.clone()), Path("docs".to_owned()))
        .await
        .unwrap_or_else(axum::response::IntoResponse::into_response);
    let status = response.status();
    let retry = response.headers().get("retry-after").cloned();
    drop(hook);
    drop(release);
    state.manager.graceful_shutdown().await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(retry.as_ref().and_then(|h| h.to_str().ok()), Some("1"));
}
