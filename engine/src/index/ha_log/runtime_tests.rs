//! A cold native load must not delay another activation's ready storage I/O.
use super::*;
use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, Mutex as StdMutex};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[derive(Default)]
struct ColdLoad {
    entered: AtomicBool,
    expired: AtomicBool,
    released: StdMutex<bool>,
    changed: Condvar,
}

impl ColdLoad {
    fn wait(&self) {
        let released = self.released.lock().unwrap();
        self.entered.store(true, Ordering::SeqCst);
        self.changed.notify_all();
        let (_released, timed) = self
            .changed
            .wait_timeout_while(released, Duration::from_secs(3), |released| !*released)
            .unwrap();
        self.expired.fetch_or(timed.timed_out(), Ordering::SeqCst);
    }

    fn wait_for_entry(&self) {
        let (_released, timed) = self
            .changed
            .wait_timeout_while(
                self.released.lock().unwrap(),
                Duration::from_secs(3),
                |_| !self.entered.load(Ordering::SeqCst),
            )
            .unwrap();
        self.expired.fetch_or(timed.timed_out(), Ordering::SeqCst);
    }

    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.changed.notify_all();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn startup_polls_sibling_list_while_another_index_load_is_blocked() {
    sibling_list_progresses_while_load_blocks().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial_test::serial]
async fn startup_polls_sibling_list_on_one_runtime_worker() {
    sibling_list_progresses_while_load_blocks().await;
    for cancel in [false, true] {
        startup_releases_pending_driver(cancel).await;
    }
}

async fn sibling_list_progresses_while_load_blocks() {
    let _credentials = super::super::tests::Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(root.path());
    for tenant in ["a", "b"] {
        manager.create_tenant(tenant).unwrap();
    }
    manager.loaded.clear();
    let load = Arc::new(ColdLoad::default());
    let _hook = manager.set_configuration_load_hook_for_test({
        let load = Arc::clone(&load);
        Arc::new(move |tenant, kind| {
            if tenant == "b" && kind == "index-before-load-lock" {
                load.wait();
            }
        })
    });
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with({
            let load = Arc::clone(&load);
            move |request: &wiremock::Request| {
                let query: BTreeMap<_, _> = request.url.query_pairs().into_owned().collect();
                if query.contains_key("list-type") {
                    if query.get("prefix").is_some_and(|prefix| prefix == "log/a/") {
                        // Issuing the log LIST proves a consumed the preceding
                        // snapshot LIST response while b's native load waited.
                        load.release();
                    }
                    ResponseTemplate::new(200).set_body_string(
                        "<ListBucketResult><Name>test</Name><IsTruncated>false</IsTruncated></ListBucketResult>",
                    )
                } else {
                    if request.url.path().starts_with("/test/log/a/") {
                        // Keep a's response pending until b really holds its
                        // native-load gate, even if the tasks start out of order.
                        load.wait_for_entry();
                    }
                    ResponseTemplate::new(404)
                }
            }
        })
        .mount(&server)
        .await;
    let mut config = super::super::tests::config(&server.uri());
    config.identities = BTreeMap::from([("a".into(), "a".into()), ("b".into(), "b".into())]);
    config.io_timeout = Duration::from_secs(2);
    let result = manager.enable_ha_log(config).await;
    load.release();
    manager.graceful_shutdown().await;
    if let Some(log) = manager.ha_log() {
        for (_, upload) in log.contexts() {
            super::super::pipeline_tests::stop_remote_workers(&HaIndexContext { upload }).await;
        }
    }
    assert!(
        load.entered.load(Ordering::SeqCst),
        "cold load was not exercised"
    );
    assert!(
        !load.expired.load(Ordering::SeqCst),
        "a blocked native load prevented its sibling from consuming LIST"
    );
    result.unwrap();
    assert_eq!(
        Arc::strong_count(&manager),
        1,
        "startup driver remained live"
    );
}

async fn startup_releases_pending_driver(cancel: bool) {
    let _credentials = super::super::tests::Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(root.path());
    for tenant in ["a", "b"] {
        manager.create_tenant(tenant).unwrap();
    }
    manager.loaded.clear();
    let load = Arc::new(ColdLoad::default());
    let _hook = manager.set_configuration_load_hook_for_test({
        let load = Arc::clone(&load);
        Arc::new(move |tenant, kind| {
            if tenant == "a" && kind == "index" {
                load.wait(); // Pause after native load; cleanup cannot depend on disk latency.
            }
        })
    });
    let pending = Arc::new(tokio::sync::Notify::new());
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with({
            let load = Arc::clone(&load);
            let pending = Arc::clone(&pending);
            move |request: &wiremock::Request| {
                if request.url.path().starts_with("/test/log/b/") {
                    load.wait_for_entry();
                    load.release();
                    pending.notify_one();
                    return ResponseTemplate::new(404).set_delay(Duration::from_secs(5));
                }
                ResponseTemplate::new(if cancel { 404 } else { 403 }).set_delay(if cancel {
                    Duration::from_secs(5)
                } else {
                    Duration::ZERO
                })
            }
        })
        .mount(&server)
        .await;
    let mut config = super::super::tests::config(&server.uri());
    config.identities = BTreeMap::from([("a".into(), "a".into()), ("b".into(), "b".into())]);
    config.io_timeout = Duration::from_secs(2);
    let startup = {
        let manager = Arc::clone(&manager);
        tokio::spawn(async move { manager.enable_ha_log(config).await })
    };
    let observed = tokio::time::timeout(Duration::from_secs(3), pending.notified())
        .await
        .is_ok();
    if cancel || !observed {
        startup.abort();
    }
    let outcome = startup.await;
    load.release();
    manager.graceful_shutdown().await;
    let released = tokio::time::timeout(Duration::from_secs(1), async {
        while Arc::strong_count(&manager) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(
        observed && !load.expired.load(Ordering::SeqCst),
        "pending driver was not exercised"
    );
    assert!(
        released.is_ok(),
        "cancelled startup driver kept its manager alive"
    );
    assert!(manager.ha_log().is_none());
    if cancel {
        assert!(outcome.unwrap_err().is_cancelled());
    } else {
        assert!(outcome.unwrap().unwrap_err().is_ha_storage_unavailable());
    }
}
