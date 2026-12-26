//! Kill the actual HTTP writer between two remote upload objects, never roll back a prefix.
use super::*;
use std::{
    process::{Child, Command},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use wiremock::{Mock, MockServer, ResponseTemplate};
#[test]
#[serial_test::serial]
fn review_receipts_complete_uploaded_prefix_after_takeover() {
    run(false);
}
#[test]
#[serial_test::serial]
fn review_receipts_complete_uploaded_prefix_after_restart() {
    run(true);
}
fn batch(increment: bool) -> Value {
    json!({"requests":(0..1000).map(|i| json!({"action":if increment {"partialUpdateObject"} else {"addObject"},
        "body":{"objectID":format!("record-{i:04}"),"padding":"x".repeat(16*1024),
        "count":if increment {json!({"_operation":"Increment","value":1})} else {json!(0)}}})).collect::<Vec<_>>()})
}
pub(super) struct Writer(pub(super) Child);
impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn receipt_writer_child() {
    let Ok(root) = std::env::var("R19_RECEIPT_WRITER_ROOT") else {
        return;
    };
    let aux = tempfile::tempdir().unwrap();
    let n = node_at(std::path::Path::new(&root), &aux, "retry-admin-a").await;
    let _ = raw_call(&n, BATCH, Some("upload-cut"), batch(true)).await;
    std::future::pending::<()>().await;
}
fn counters(n: &Node) -> Vec<i64> {
    let manager = &n.state.manager;
    (0..1000)
        .map(|i| {
            let record = manager
                .get_document("docs", &format!("record-{i:04}"))
                .unwrap()
                .unwrap();
            record.to_json()["count"].as_i64().unwrap()
        })
        .collect()
}
fn run(restart: bool) {
    let _env = ENV_MUTEX.lock().unwrap();
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let server = crate::ha_log::snapshot_capture_tests::store().await;
            let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let _guards = environment(&server.uri());
            exercise(restart, &a, &b, &server).await;
        });
}
pub(super) fn after_first_retry_chunk() -> impl Fn(&wiremock::Request) -> bool + Send + Sync {
    let first_chunk = AtomicU64::new(0);
    move |r: &wiremock::Request| {
        if r.method.as_str() != "PUT" {
            return false;
        }
        let sequence = serde_json::from_slice::<Value>(&r.body).ok().and_then(|v| {
            v["entries"].as_array()?.iter().find_map(|row| {
                row["payload"].get("_r")?;
                row["seq"].as_u64()
            })
        });
        sequence.is_some_and(|seq| {
            let first = first_chunk
                .compare_exchange(0, seq, Ordering::AcqRel, Ordering::Acquire)
                .unwrap_or_else(|first| first);
            first > 0 && seq > first
        })
    }
}

pub(super) async fn release_upload(released: &AtomicBool) {
    released.store(true, Ordering::Release);
    assert!(HaLogConfig::from_env()
        .unwrap()
        .unwrap()
        .latest_snapshot_note("docs", "retry-docs")
        .await
        .expect("backing store LIST must survive upload fault release")
        .is_none());
}

async fn exercise(
    restart: bool,
    a: &tempfile::TempDir,
    b: &tempfile::TempDir,
    server: &MockServer,
) {
    let _on = EnvVarRestoreGuard::set("FLAPJACK_HA_RETRY_RESULTS", "1");
    let n = node(a, "retry-admin-a").await;
    promote(&n, 1).await;
    assert_eq!(call(&n, BATCH, None, batch(false)).await.0, StatusCode::OK);
    n.state.manager.graceful_shutdown().await;
    drop(n);
    let follower = if !restart {
        Some(node(b, "retry-admin-b").await)
    } else {
        None
    };
    let blocked = Arc::new(AtomicBool::new(false));
    let signal = blocked.clone();
    let released = Arc::new(AtomicBool::new(false));
    let active = released.clone();
    let later = after_first_retry_chunk();
    Mock::given(move |r: &wiremock::Request| !active.load(Ordering::Acquire) && later(r))
        .respond_with(move |_: &wiremock::Request| {
            signal.store(true, Ordering::Release);
            ResponseTemplate::new(503)
        })
        .with_priority(1)
        .mount(server)
        .await;
    let name = format!(
        "{}::receipt_writer_child",
        module_path!().split_once("::").unwrap().1
    );
    let mut child = Writer(
        Command::new(std::env::current_exe().unwrap())
            .args([name.as_str(), "--exact", "--nocapture"])
            .env("R19_RECEIPT_WRITER_ROOT", a.path())
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(20), async {
        while !blocked.load(Ordering::Acquire) {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "writer exited before split"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("second upload must be held after a real first part");
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    release_upload(&released).await;
    let n = match follower {
        Some(n) => {
            promote(&n, 2).await;
            n
        }
        None => node(a, "retry-admin-a").await,
    };
    if !restart {
        let before = counters(&n);
        assert!(
            before.contains(&0) && before.contains(&1),
            "confirmed partial effects stay until retry"
        );
        assert!(before.iter().all(|&v| v == 0 || v == 1));
    }
    let first = call(&n, BATCH, Some("upload-cut"), batch(true)).await;
    assert_eq!(first.0, StatusCode::OK, "retry reply={:?}", first.1);
    assert_eq!(
        call(&n, BATCH, Some("upload-cut"), batch(true)).await,
        first
    );
    assert_eq!(counters(&n), vec![1; 1000], "every increment exactly once");
    n.state.manager.graceful_shutdown().await;
}
