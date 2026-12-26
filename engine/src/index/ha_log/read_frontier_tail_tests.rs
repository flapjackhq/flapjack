//! A fresh tail LIST and subsequent snapshot check both precede absence.
use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, Semaphore};

struct MetadataStore {
    endpoint: String,
    events: mpsc::UnboundedReceiver<&'static str>,
    snapshots: Arc<Semaphore>,
    slots: Arc<Semaphore>,
    worker: tokio::task::JoinHandle<()>,
}

impl Drop for MetadataStore {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl MetadataStore {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (send, events) = mpsc::unbounded_channel();
        let snapshots = Arc::new(Semaphore::new(0));
        let slots = Arc::new(Semaphore::new(0));
        let gates = [snapshots.clone(), slots.clone()];
        let worker = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let send = send.clone();
                let gates = gates.clone();
                connections.spawn(async move {
                    let mut headers = Vec::new();
                    while !headers.ends_with(b"\r\n\r\n") {
                        let Ok(byte) = socket.read_u8().await else { return };
                        headers.push(byte);
                        assert!(headers.len() < 16_384);
                    }
                    let headers = String::from_utf8(headers).unwrap();
                    let target = headers.split_whitespace().nth(1).unwrap();
                    let url = reqwest::Url::parse(&format!("http://local{target}")).unwrap();
                    let query: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
                    let (status, body) = if query.contains_key("list-type") {
                        let snapshot = query["prefix"].starts_with("snapshots/");
                        let _ = send.send(if snapshot { "snapshots" } else { "slots" });
                        gates[usize::from(!snapshot)].clone().acquire_owned().await.unwrap().forget();
                        (200, "<ListBucketResult><Name>test</Name><IsTruncated>false</IsTruncated></ListBucketResult>")
                    } else {
                        let _ = send.send("missing");
                        (404, "")
                    };
                    let response = format!("HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        Self {
            endpoint,
            events,
            snapshots,
            slots,
            worker,
        }
    }

    async fn event(&mut self) -> &'static str {
        tokio::time::timeout(Duration::from_secs(1), self.events.recv())
            .await
            .expect("read frontier did not reach its next required store operation")
            .unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn read_frontier_tail_uses_two_serial_lists_and_requires_both() {
    let _credentials = tests::Credentials::local();
    let mut store = MetadataStore::start().await;
    let mut config = tests::config(&store.endpoint);
    config.io_timeout = Duration::from_secs(2); // Phase gates, not the HTTP miss budget.
    let cursor = Cursor::default();
    let mut proof = Box::pin(config.next_read_log_object("docs", "unique-docs", &cursor));
    // A join! starts both attempts in this poll, before either gate can open.
    tokio::select! {
        biased;
        _ = &mut proof => panic!("proof finished before log LIST release"),
        event = store.event() => assert_eq!(event, "slots", "proof must start with log LIST"),
    }
    let started = config.traffic.list.load(Ordering::Relaxed);
    assert_eq!(started, 1, "overlapping LISTs");
    store.slots.add_permits(1);
    tokio::select! {
        biased;
        _ = &mut proof => panic!("proof finished before snapshot LIST release"),
        event = store.event() => assert_eq!(event, "snapshots"),
    }
    assert_eq!(config.traffic.list.load(Ordering::Relaxed), 2);
    store.snapshots.add_permits(1);
    assert!(matches!(proof.await.unwrap(), NextLogObject::End));
}

#[tokio::test]
#[serial_test::serial]
async fn read_frontier_tail_never_hides_holes_or_read_errors() {
    use wiremock::{matchers::any, Mock, MockServer, ResponseTemplate};
    let _credentials = tests::Credentials::local();
    for (case, snapshot_status, log_status, log_contents, truncated) in [
        ("higher slot", 200, 200, "<Contents><Key>log/unique-docs/00000000000000000002</Key><Size>1</Size><LastModified>2026-11-30T00:00:00Z</LastModified></Contents>", false),
        ("listed slot disappears", 200, 200, "<Contents><Key>log/unique-docs/00000000000000000001</Key><Size>1</Size><LastModified>2026-11-30T00:00:00Z</LastModified></Contents>", false),
        ("snapshot refusal", 403, 200, "", false),
        ("log refusal", 200, 403, "", false),
        ("incomplete log listing", 200, 200, "", true),
    ] {
        let server = MockServer::start().await;
        Mock::given(any()).respond_with(move |request: &wiremock::Request| {
            let query: BTreeMap<_, _> = request.url.query_pairs().into_owned().collect();
            if !query.contains_key("list-type") { return ResponseTemplate::new(404); }
            let snapshot = query["prefix"].starts_with("snapshots/");
            let status = if snapshot { snapshot_status } else { log_status };
            let contents = if snapshot { "" } else { log_contents };
            let truncated = !snapshot && truncated;
            ResponseTemplate::new(status).set_body_string(format!("<ListBucketResult><Name>test</Name><IsTruncated>{truncated}</IsTruncated>{contents}</ListBucketResult>"))
        }).mount(&server).await;
        let mut config = tests::config(&server.uri());
        config.io_timeout = Duration::from_secs(2);
        let result = config
            .next_read_log_object("docs", "unique-docs", &Cursor::default()).await;
        if case == "higher slot" {
            assert!(matches!(result, Ok(NextLogObject::Hole)), "{case}");
        } else {
            assert!(result.is_err(), "{case} authorized End");
        }
        if case == "listed slot disappears" {
            assert_eq!(server.received_requests().await.unwrap().len(), 3,
                "listed-slot uncertainty must not add a hidden re-probe");
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn read_frontier_tail_preserves_snapshot_floor_and_note_failure() {
    use wiremock::{matchers::any, Mock, MockServer, ResponseTemplate};
    let _credentials = tests::Credentials::local();
    for (floor, note_status) in [(1, 200), (0, 200), (1, 403)] {
        let server = MockServer::start().await;
        let note = SnapshotNote {
            format: 1,
            tenant_id: "docs".into(),
            index_identity: "unique-docs".into(),
            cursor: Cursor {
                slot: 1,
                ..Cursor::default()
            },
            floor,
            snapshot_key: "snapshots/unique-docs/00000000000000000001-proof.tar.gz".into(),
            snapshot_sha256: "a".repeat(64),
            promotion_number: 0,
            writer_id: String::new(),
        };
        Mock::given(any()).respond_with(move |request: &wiremock::Request| {
            let query: BTreeMap<_, _> = request.url.query_pairs().into_owned().collect();
            if query.contains_key("list-type") {
                let contents = if query["prefix"].starts_with("snapshots/") {
                    format!("<Contents><Key>{}.json</Key><Size>1</Size><LastModified>2026-11-30T00:00:00Z</LastModified></Contents>", note.snapshot_key)
                } else { String::new() };
                return ResponseTemplate::new(200).set_body_string(format!("<ListBucketResult><Name>test</Name><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"));
            }
            if request.url.path().ends_with(".json") {
                return ResponseTemplate::new(note_status).set_body_json(&note);
            }
            ResponseTemplate::new(404)
        }).mount(&server).await;
        let mut config = tests::config(&server.uri());
        config.io_timeout = Duration::from_secs(2);
        let result = config
            .next_read_log_object("docs", "unique-docs", &Cursor::default())
            .await;
        match (floor, note_status) {
            (_, 403) => assert!(result.is_err(), "unreadable note authorized End"),
            (1, _) => assert!(
                matches!(result, Ok(NextLogObject::RestoreRequired(note)) if note.floor == 1)
            ),
            _ => assert!(matches!(result, Ok(NextLogObject::Hole))),
        }
    }
}
