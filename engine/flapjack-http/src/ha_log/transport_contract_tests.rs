//! Exhausting one archive download still reselects the source snapshot.
use super::*;
use crate::test_helpers::{EnvVarRestoreGuard, ENV_MUTEX};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[path = "../../../src/index/ha_log/transport_test_clock.rs"]
mod transport_test_clock;

struct AbortWorker(tokio::task::JoinHandle<()>);
impl Drop for AbortWorker {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn interrupted_snapshot_download_reselects_before_publishing_any_tree() {
    let _env = ENV_MUTEX.lock().unwrap();
    let _credentials = [
        EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test"),
        EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test"),
        EnvVarRestoreGuard::set("AWS_SESSION_TOKEN", "local-test"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "test"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_INDEX_IDENTITIES", r#"{"docs":"unique-docs"}"#),
        EnvVarRestoreGuard::set("FLAPJACK_HA_S3_PREFIX", ""),
    ];
    transport_test_clock::drive(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _endpoint = EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", &format!("http://{}", listener.local_addr().unwrap()));
        let archives = Arc::new(AtomicUsize::new(0));
        let reads = archives.clone();
        let selections = Arc::new(AtomicUsize::new(0));
        let lists = selections.clone();
        let key = "snapshots/unique-docs/00000000000000000000-fixture.tar.gz";
        let note = serde_json::to_vec(&SnapshotNote {
            format:1, tenant_id:"docs".into(), index_identity:"unique-docs".into(),
            cursor:Cursor::default(), floor:0, snapshot_key:key.into(),
            snapshot_sha256:"0".repeat(64), promotion_number:0, writer_id:String::new()
        }).unwrap();
        let worker = AbortWorker(tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut headers = Vec::new();
                while !headers.ends_with(b"\r\n\r\n") {
                    let Ok(byte) = socket.read_u8().await else { break; };
                    headers.push(byte);
                    assert!(headers.len() < 65_536);
                }
                let request = std::str::from_utf8(&headers).unwrap().lines().next().unwrap_or("");
                let listing = request.contains("list-type=2");
                let archive = !listing && request.contains(".tar.gz") && !request.contains(".json");
                let (status, body) = if listing {
                    let selected = reads.load(Ordering::SeqCst) == 0 && request.contains("snapshots");
                    if request.contains("snapshots") { lists.fetch_add(1, Ordering::SeqCst); }
                    let contents = if selected { format!("<Contents><Key>{key}.json</Key><Size>{}</Size><LastModified>2026-12-09T00:00:00Z</LastModified></Contents>", note.len()) } else {String::new()};
                    (200, format!("<ListBucketResult><Name>test</Name><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>").into_bytes())
                } else if archive {
                    reads.fetch_add(1, Ordering::SeqCst);
                    (200, b"interrupted archive".to_vec())
                } else if request.contains(".json") { (200, note.clone()) }
                else { (404, Vec::new()) };
                let length = body.len() + if archive {32} else {0};
                let response = format!("HTTP/1.1 {status} fixture\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
                if socket.write_all(response.as_bytes()).await.is_ok() {
                    let _ = socket.write_all(&body).await;
                    let _ = socket.shutdown().await;
                }
            }
        }));
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        let mut config = HaLogConfig::from_env().unwrap().unwrap();
        config.snapshot_timeout = Duration::from_millis(700);
        config.io_timeout = Duration::from_millis(700);
        let result = restore_one_index(&manager, &config, "docs", "unique-docs", None).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(archives.load(Ordering::SeqCst), 3, "one bounded download exhausted before reselecting");
        assert_eq!(selections.load(Ordering::SeqCst), 3, "initial selection, reselection, final floor probe");
        assert_eq!(manager.tenant_durable_doc_count("docs").unwrap(), 0);
        assert!(!std::fs::read_dir(root.path()).unwrap().any(|entry| entry.unwrap().file_name().to_string_lossy().starts_with(".tmp-ha-")));
        manager.graceful_shutdown().await;
        drop(worker);
    }).await;
}

async fn assert_restore_same_cursor_recovery(stalls: usize) {
    let stall = stalls > 0;
    let _env = ENV_MUTEX.lock().unwrap();
    let _credentials = [
        EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test"),
        EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test"),
        EnvVarRestoreGuard::set("AWS_SESSION_TOKEN", "local-test"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "test"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_INDEX_IDENTITIES", r#"{"docs":"unique-docs"}"#),
        EnvVarRestoreGuard::set("FLAPJACK_HA_S3_PREFIX", ""),
    ];
    transport_test_clock::drive(async {
        let source=tempfile::tempdir().unwrap();
        let seed=IndexManager::new(source.path());seed.create_tenant("docs").unwrap();
        let key="snapshots/unique-docs/00000000000000000000-fixture.tar.gz";
        let mut note=SnapshotNote{format:1,tenant_id:"docs".into(),index_identity:"unique-docs".into(),cursor:Cursor::default(),floor:0,snapshot_key:key.into(),snapshot_sha256:"0".repeat(64),promotion_number:0,writer_id:String::new()};
        seed.drain_all_write_queues().await.unwrap();seed.unload(&"docs".into()).unwrap();
        std::fs::write(source.path().join("docs").join(SNAPSHOT_FILE),serde_json::to_vec(&note).unwrap()).unwrap();
        let archive=flapjack::index::snapshot::export_ha_to_file(&source.path().join("docs")).unwrap();
        note.snapshot_sha256=sha256_file(archive.path()).unwrap();
        let archive=std::fs::read(archive.path()).unwrap();
        let note=serde_json::to_vec(&note).unwrap();
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _endpoint=EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT",&format!("http://{}",listener.local_addr().unwrap()));
        let counts=Arc::new(std::sync::Mutex::new([0usize;4]));
        let received=counts.clone();
        let worker=AbortWorker(tokio::spawn(async move {
            let mut stalled=Vec::new();
            loop {
                let (mut socket,_)=listener.accept().await.unwrap();
                let mut headers=Vec::new();
                while !headers.ends_with(b"\r\n\r\n") {headers.push(socket.read_u8().await.unwrap());assert!(headers.len()<65536);}
                let request=std::str::from_utf8(&headers).unwrap().lines().next().unwrap();
                let listing=request.contains("list-type=2");
                let (status,body)=if listing && request.contains("snapshots") {
                    received.lock().unwrap()[0]+=1;
                    (200,format!("<ListBucketResult><Name>test</Name><IsTruncated>false</IsTruncated><Contents><Key>{key}.json</Key><Size>{}</Size><LastModified>2026-12-09T00:00:00Z</LastModified></Contents></ListBucketResult>",note.len()).into_bytes())
                } else if listing {(200,b"<ListBucketResult><Name>test</Name><IsTruncated>false</IsTruncated></ListBucketResult>".to_vec())}
                else if request.contains(".json") {
                    let n={let mut c=received.lock().unwrap();c[1]+=1;c[1]};
                    if !stall && n==2 {(404,Vec::new())}else{(200,note.clone())}
                } else if request.contains(".tar.gz") {received.lock().unwrap()[2]+=1;(200,archive.clone())}
                else {
                    let n={let mut c=received.lock().unwrap();c[3]+=1;c[3]};
                    if n<=stalls {
                        // The request has reached the wire while its original
                        // IO timer is registered. Keep this socket unanswered.
                        stalled.push(socket);
                        tokio::time::advance(Duration::from_millis(101)).await;
                        continue;
                    }
                    (404,Vec::new())
                };
                let header=format!("HTTP/1.1 {status} fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len());
                if socket.write_all(header.as_bytes()).await.is_ok(){let _=socket.write_all(&body).await;let _=socket.shutdown().await;}
            }
        }));
        let root=tempfile::tempdir().unwrap();let manager=IndexManager::new(root.path());
        let mut config=HaLogConfig::from_env().unwrap().unwrap();config.io_timeout=Duration::from_millis(100);
        let result=restore_one_index(&manager,&config,"docs","unique-docs",None).await;
        if stalls==usize::MAX {
            assert!(matches!(result,Err(FlapjackError::HaSnapshotReadUnavailable{cause:flapjack::error::SnapshotReadFailure::Deadline,..})),"{result:?}");
            assert_eq!(*counts.lock().unwrap(),[1,1,1,3]);
            assert!(!root.path().join("docs").exists());
            manager.graceful_shutdown().await;seed.graceful_shutdown().await;drop(worker);return;
        }
        assert!(result.is_ok(),"stall={stall}: {result:?}");
        assert_eq!(*counts.lock().unwrap(),if stall{[2,2,1,2]}else{[3,3,1,2]},"same cursor retries must not select/download the archive again");
        assert_eq!(manager.tenant_durable_doc_count("docs").unwrap(),0);
        manager.graceful_shutdown().await;seed.graceful_shutdown().await;drop(worker);
    }).await;
}
#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn restore_stalled_log_read_retries_the_same_cursor_without_redownloading_snapshot() {
    assert_restore_same_cursor_recovery(1).await;
}
#[tokio::test]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn restore_missing_end_note_rereads_the_same_cursor_without_redownloading_snapshot() {
    assert_restore_same_cursor_recovery(0).await;
}

#[tokio::test]
#[serial_test::serial]
async fn restore_stalled_log_read_stops_after_three_original_io_budgets() {
    assert_restore_same_cursor_recovery(usize::MAX).await;
}

#[tokio::test(start_paused = true)]
async fn restore_read_retries_only_typed_deadlines_and_missing_notes() {
    use flapjack::error::SnapshotReadFailure;
    for cause in [
        SnapshotReadFailure::Deadline,
        SnapshotReadFailure::MissingNote,
        SnapshotReadFailure::MissingArchive,
        SnapshotReadFailure::InterruptedBody,
    ] {
        let calls = std::cell::Cell::new(0);
        let result = restore_read("docs", || {
            calls.set(calls.get() + 1);
            std::future::ready(Err::<(), _>(FlapjackError::HaSnapshotReadUnavailable {
                cause,
                message: "fixture".into(),
            }))
        })
        .await;
        assert!(result.is_err());
        assert_eq!(
            calls.get(),
            if matches!(
                cause,
                SnapshotReadFailure::Deadline | SnapshotReadFailure::MissingNote
            ) {
                3
            } else {
                1
            }
        );
    }
    for error in [
        FlapjackError::HaStorageUnavailable("GET HTTP 503".into()),
        FlapjackError::WriteAckTimeout,
    ] {
        let calls = std::cell::Cell::new(0);
        let _ = restore_read("docs", || {
            calls.set(calls.get() + 1);
            std::future::ready(Err::<(), _>(error.clone()))
        })
        .await;
        assert_eq!(
            calls.get(),
            1,
            "transport exhaustion and caller deadlines must not multiply"
        );
    }
}
