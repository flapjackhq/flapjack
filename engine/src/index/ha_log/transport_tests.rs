//! Real socket failures exercise the HA transport, not a retrying test wrapper.
use super::tests::{config, Credentials};
use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[path = "transport_test_clock.rs"]
mod transport_test_clock;
pub(super) use transport_test_clock::drive;

#[derive(Clone, Copy)]
pub(super) enum Failure {
    Drop,
    DropListing,
    StallListing,
    Status(u16),
    PartialBody,
}

pub(super) struct RawStore {
    pub(super) endpoint: String,
    requests: Arc<std::sync::atomic::AtomicUsize>,
    listings: Arc<std::sync::atomic::AtomicUsize>,
    fingerprints: Arc<std::sync::Mutex<Vec<(String, usize)>>>,
    worker: tokio::task::JoinHandle<()>,
}
impl Drop for RawStore {
    fn drop(&mut self) {
        self.worker.abort();
    }
}
async fn read_fixture_request(
    socket: &mut tokio::net::TcpStream,
) -> Option<(Vec<u8>, (String, usize))> {
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        headers.push(socket.read_u8().await.ok()?);
        assert!(
            headers.len() <= 65_536,
            "fixture request headers exceeded the bound"
        );
    }
    let text = std::str::from_utf8(&headers).unwrap();
    let length = text
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    assert!(length <= 65_536, "fixture request body exceeded its bound");
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.ok()?;
    let mut fingerprint = text.lines().next().unwrap().as_bytes().to_vec();
    fingerprint.extend_from_slice(&body);
    Some((headers, (sha256(&fingerprint), length)))
}

impl RawStore {
    pub(super) async fn start(failures: usize, failure: Failure, object: bool) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = requests.clone();
        let listings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let list_count = listings.clone();
        let fingerprints = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = fingerprints.clone();
        let worker = tokio::spawn(async move {
            let mut stalled = Vec::new();
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let Some((headers, fingerprint)) = read_fixture_request(&mut socket).await else {
                    continue;
                };
                captured.lock().unwrap().push(fingerprint);
                let request_number = count.fetch_add(1, Ordering::SeqCst);
                let listing = headers
                    .windows(b"list-type=2".len())
                    .any(|part| part == b"list-type=2");
                let listing_number = listing.then(|| list_count.fetch_add(1, Ordering::SeqCst));
                let number = if matches!(failure, Failure::DropListing | Failure::StallListing) {
                    listing_number.unwrap_or(usize::MAX)
                } else {
                    request_number
                };
                if number < failures && matches!(failure, Failure::StallListing) {
                    stalled.push(socket);
                    tokio::time::advance(Duration::from_millis(701)).await;
                    continue;
                }
                if number < failures && matches!(failure, Failure::Drop | Failure::DropListing) {
                    drop(socket); // the complete request was received before the answer was lost
                    continue;
                }
                let body = if listing {
                    b"<ListBucketResult><Name>test</Name><IsTruncated>false</IsTruncated></ListBucketResult>".as_slice()
                } else {
                    b"complete object body".as_slice()
                };
                let status = if number < failures {
                    match failure {
                        Failure::Status(status) => status,
                        _ => 200,
                    }
                } else if listing || object {
                    200
                } else {
                    404
                };
                let truncated = number < failures && matches!(failure, Failure::PartialBody);
                let length = body.len() + usize::from(truncated) * 32;
                let head = format!("HTTP/1.1 {status} fixture\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
                if socket.write_all(head.as_bytes()).await.is_ok() {
                    let _ = socket.write_all(body).await;
                    let _ = socket.shutdown().await;
                }
            }
        });
        Self {
            endpoint,
            requests,
            listings,
            fingerprints,
            worker,
        }
    }
    pub(super) fn count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
    pub(super) fn fingerprints(&self) -> Vec<(String, usize)> {
        self.fingerprints.lock().unwrap().clone()
    }
}

pub(super) fn read_config(endpoint: &str) -> HaLogConfig {
    let mut cfg = config(endpoint);
    cfg.io_timeout = Duration::from_millis(700);
    cfg.snapshot_timeout = Duration::from_millis(700);
    cfg
}

async fn assert_read_recovers(listing: bool) {
    let _credentials = Credentials::local();
    for failures in [1, 2] {
        let server = RawStore::start(failures, Failure::Drop, true).await;
        let cfg = read_config(&server.endpoint);
        let result = if listing {
            cfg.list_keys("snapshots/unique-docs/").await.map(|keys| {
                assert!(keys.is_empty());
            })
        } else {
            cfg.get("log/unique-docs/00000000000000000001")
                .await
                .map(|body| {
                    assert_eq!(body.unwrap(), b"complete object body");
                })
        };
        assert!(
            result.is_ok(),
            "failures={failures} listing={listing}: {result:?}"
        );
        assert_eq!(
            server.count(),
            failures + 1,
            "one bounded operation, no test-side retry"
        );
    }
}

#[tokio::test]
#[serial_test::serial]
async fn ha_transport_get_retries_dropped_connections_before_returning_complete_results() {
    drive(async {
        assert_read_recovers(false).await;
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn ha_transport_list_retries_dropped_connections_before_returning_complete_results() {
    drive(async {
        assert_read_recovers(true).await;
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn ha_transport_retries_throttling_server_errors_and_interrupted_bodies_only() {
    drive(async {
        let _credentials = Credentials::local();
        for failure in [
            Failure::Status(429),
            Failure::Status(500),
            Failure::Status(503),
            Failure::PartialBody,
        ] {
            let server = RawStore::start(2, failure, true).await;
            let body = read_config(&server.endpoint)
                .get("log/unique-docs/00000000000000000001")
                .await;
            assert_eq!(body.unwrap().unwrap(), b"complete object body");
            assert_eq!(server.count(), 3);
        }
        for status in [401, 403] {
            let server = RawStore::start(2, Failure::Status(status), true).await;
            assert!(read_config(&server.endpoint)
                .get("log/unique-docs/1")
                .await
                .is_err());
            assert_eq!(server.count(), 1, "permission errors must not be retried");
        }
        let missing = RawStore::start(0, Failure::Drop, false).await;
        assert_eq!(
            read_config(&missing.endpoint)
                .get("log/unique-docs/1")
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            missing.count(),
            1,
            "authoritative404 must retain its existing meaning"
        );
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn ha_transport_file_get_restarts_a_partial_body_without_appending_duplicate_bytes() {
    drive(async {
        let _credentials = Credentials::local();
        let server = RawStore::start(2, Failure::PartialBody, true).await;
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"stale bytes that must be replaced").unwrap();
        let (length, digest) = read_config(&server.endpoint)
            .download_file_hashed("snapshots/unique-docs/archive.tar.gz", file.path())
            .await
            .unwrap();
        assert_eq!(std::fs::read(file.path()).unwrap(), b"complete object body");
        assert_eq!(length, b"complete object body".len() as u64);
        assert_eq!(digest, sha256(b"complete object body"));
        assert_eq!(server.count(), 3);
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn ha_transport_startup_recovers_a_dropped_list_and_keeps_a_permanent_failure_unapplied() {
    drive(async {
        let _credentials = Credentials::local();
        for failures in [2, usize::MAX] {
            let server = RawStore::start(failures, Failure::DropListing, false).await;
            let root = tempfile::tempdir().unwrap();
            let manager = IndexManager::new(root.path());
            manager.create_tenant("docs").unwrap();
            let mut cfg = read_config(&server.endpoint);
            cfg.io_timeout = Duration::from_millis(700);
            cfg.snapshot_timeout = Duration::from_millis(700);
            let result = tokio::time::timeout(Duration::from_secs(2), manager.enable_ha_log(cfg))
                .await
                .unwrap();
            if failures == usize::MAX {
                assert!(matches!(
                    result,
                    Err(FlapjackError::HaStorageUnavailable(_))
                ));
                assert_eq!(
                    server.listings.load(Ordering::SeqCst),
                    3,
                    "never-recovering LIST must stop at the attempt cap"
                );
                assert!(manager.ha_log().is_none());
            } else {
                assert!(result.is_ok(), "{result:?}");
                assert!(manager.ha_log().is_some());
                assert_eq!(server.listings.load(Ordering::SeqCst), 4);
                let fingerprints = server.fingerprints();
                let counts = fingerprints.iter().fold(
                    std::collections::BTreeMap::new(),
                    |mut counts, (key, _)| {
                        *counts.entry(key).or_insert(0usize) += 1;
                        counts
                    },
                );
                assert_eq!(
                    counts.values().filter(|&&n| n == 3).count(),
                    1,
                    "the failed snapshot LIST alone must use three attempts"
                );
            }
            assert_eq!(
                crate::index::oplog::read_committed_seq(&root.path().join("docs")),
                0
            );
            assert_eq!(manager.tenant_durable_doc_count("docs").unwrap(), 0);
            if root.path().join("docs").join(STATE_FILE).exists() {
                let journal = Journal::load(
                    &std::fs::read(root.path().join("docs").join(STATE_FILE)).unwrap(),
                )
                .unwrap();
                assert_eq!(journal.cursor, Cursor::default());
                assert!(journal.pending.is_none());
            }
            manager.graceful_shutdown().await;
        }
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn ha_transport_uncertain_conditional_log_put_still_yields_to_get_settlement() {
    drive(async {
        let _credentials = Credentials::local();
        let server = RawStore::start(2, Failure::Drop, false).await;
        assert!(read_config(&server.endpoint)
            .create("log/unique-docs/00000000000000000001", b"immutable bytes")
            .await
            .is_err());
        assert_eq!(
            server.count(),
            1,
            "uncertain conditional log PUT must never enter a generic transport retry"
        );
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn ha_transport_final_error_keeps_the_socket_cause_without_the_request_url() {
    drive(async {
        let _credentials = Credentials::local();
        let server = RawStore::start(usize::MAX, Failure::Drop, false).await;
        let error = read_config(&server.endpoint)
            .get("log/unique-docs/do-not-log-this-url")
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            !message.contains("do-not-log-this-url"),
            "request URL escaped sanitization"
        );
        assert!(
            !message.contains(&server.endpoint),
            "request endpoint escaped sanitization"
        );
        let cause = message.to_ascii_lowercase();
        assert!(
            cause.contains("connection closed")
                || cause.contains("incomplete message")
                || cause.contains("unexpected eof"),
            "final failure lost its underlying socket cause: {message}"
        );
        assert_eq!(server.count(), 3);
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn ha_transport_file_get_does_not_retry_a_local_destination_error() {
    drive(async {
        let _credentials = Credentials::local();
        let server = RawStore::start(0, Failure::Drop, true).await;
        let directory = tempfile::tempdir().unwrap();
        let result = read_config(&server.endpoint)
            .download_file_hashed("snapshots/unique-docs/archive.tar.gz", directory.path())
            .await;
        assert!(matches!(result, Err(FlapjackError::Io(_))));
        assert_eq!(
            server.count(),
            1,
            "a local file error is not a transport retry"
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn ha_transport_list_recovers_when_a_reused_idle_socket_closes_without_notice() {
    drive(async {
    let _credentials = Credentials::local();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (observed, reused) = tokio::sync::oneshot::channel();
    let worker = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let (first, _) = read_fixture_request(&mut socket).await.unwrap();
        assert!(first.starts_with(b"GET "));
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: keep-alive\r\n\r\nwarm",
            )
            .await
            .unwrap();
        // Hold the unannounced close until the next request has actually reused
        // this socket. This controls the idle-check/peer-close race, without a sleep.
        let (second, fingerprint) = read_fixture_request(&mut socket).await.unwrap();
        let is_list = second
            .windows(b"list-type=2".len())
            .any(|part| part == b"list-type=2");
        observed.send(is_list).unwrap();
        drop(socket);
        let (mut retry, _) = listener.accept().await.unwrap();
        let (_, retry_fingerprint) = read_fixture_request(&mut retry).await.unwrap();
        assert_eq!(
            retry_fingerprint, fingerprint,
            "the retry must keep the same LIST page"
        );
        let body = b"<ListBucketResult><Name>test</Name><IsTruncated>false</IsTruncated></ListBucketResult>";
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        retry.write_all(head.as_bytes()).await.unwrap();
        retry.write_all(body).await.unwrap();
    });
    let config = read_config(&endpoint);
    assert_eq!(
        config.get("log/unique-docs/warm").await.unwrap().unwrap(),
        b"warm"
    );
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        config.list_keys("snapshots/unique-docs/"),
    )
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(200), reused)
            .await
            .unwrap()
            .unwrap(),
        "the control must witness LIST on the first pooled connection"
    );
    let result = result.expect("the LIST operation exceeded the control bound");
    assert!(
        result.is_ok(),
        "a reused socket closed after admission must recover: {result:?}"
    );
    assert!(result.unwrap().is_empty());
    worker.await.unwrap();
    }).await;
}

struct AbortWorker(tokio::task::JoinHandle<()>);
impl Drop for AbortWorker {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn answer(socket: &mut tokio::net::TcpStream, status: u16, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {status} fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    if socket.write_all(header.as_bytes()).await.is_ok() {
        let _ = socket.write_all(body).await;
        let _ = socket.shutdown().await;
    }
}

async fn assert_signing_refresh(operation: &str) {
    drive(async {
        let _credentials = Credentials::local();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = read_config(&format!("http://{}", listener.local_addr().unwrap()));
        let operation_is_list=operation=="list";
        let worker = AbortWorker(tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            let (headers, fingerprint) = read_fixture_request(&mut first).await.unwrap();
            let signing_date = std::str::from_utf8(&headers)
                .unwrap()
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("x-amz-date")
                        .then(|| value.trim().to_owned())
                })
                .expect("signed request date");
            let old_date = signing_date.clone();
            // The SDK uses UTC, not Tokio's clock. Release the first response
            // only after its signing second has passed; no deadline time passes.
            tokio::task::spawn_blocking(move || {
                while chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string() == old_date {
                    std::thread::yield_now();
                }
            })
            .await
            .unwrap();
            answer(&mut first, 503, b"retry").await;
            let (mut retry, _) = listener.accept().await.unwrap();
            let (headers, retry_fingerprint) = read_fixture_request(&mut retry).await.unwrap();
            assert_eq!(fingerprint, retry_fingerprint, "same immutable request");
            let retry_date = std::str::from_utf8(&headers)
                .unwrap()
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("x-amz-date")
                        .then(|| value.trim())
                })
                .expect("retry must still be signed");
            let refreshed = retry_date != signing_date;
            answer(
                &mut retry,
                if refreshed { 200 } else { 403 },
                if operation_is_list {b"<ListBucketResult><Name>test</Name><IsTruncated>false</IsTruncated><Contents><Key>snapshots/unique-docs/freshly signed</Key><Size>1</Size><LastModified>2026-12-09T00:00:00Z</LastModified></Contents></ListBucketResult>"}else{b"freshly signed"},
            )
            .await;
        }));
        let value = if operation=="file" {
            let destination = tempfile::NamedTempFile::new().unwrap();
            let (length, digest) = cfg
                .download_file_hashed("snapshots/unique-docs/signature.tar.gz", destination.path())
                .await
                .unwrap();
            assert_eq!(length, b"freshly signed".len() as u64);
            assert_eq!(digest, sha256(b"freshly signed"));
            std::fs::read(destination.path()).unwrap()
        } else if operation=="list" {
            let keys=cfg.list_keys("snapshots/unique-docs/").await.unwrap();
            assert_eq!(keys,vec!["snapshots/unique-docs/freshly signed"]);b"freshly signed".to_vec()
        } else if operation=="part" {
            super::multipart::signing_part_for_test(&cfg).await
        } else {cfg.get("log/unique-docs/signature").await.unwrap().unwrap()};
        assert_eq!(value, b"freshly signed");
        drop(worker);
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn ha_transport_get_retry_signs_again_after_the_first_attempt_date_expires() {
    assert_signing_refresh("get").await;
}

#[tokio::test]
#[serial_test::serial]
async fn ha_transport_file_retry_signs_again_after_the_first_attempt_date_expires() {
    assert_signing_refresh("file").await;
}

#[tokio::test]
#[serial_test::serial]
async fn ha_transport_list_page_retry_signs_again_after_the_first_attempt_date_expires() {
    assert_signing_refresh("list").await;
}
#[tokio::test]
#[serial_test::serial]
async fn ha_transport_part_retry_signs_again_after_the_first_attempt_date_expires() {
    assert_signing_refresh("part").await;
}

async fn paginated_fixture(
    middle_failure: bool,
) -> (String, AbortWorker, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = count.clone();
    let worker = AbortWorker(tokio::spawn(async move {
        let mut middle_attempts = 0;
        let mut middle_fingerprint = None;
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let Some((headers, fingerprint)) = read_fixture_request(&mut socket).await else {
                continue;
            };
            seen.fetch_add(1, Ordering::SeqCst);
            let request = std::str::from_utf8(&headers)
                .unwrap()
                .lines()
                .next()
                .unwrap();
            let target = request.split_whitespace().nth(1).unwrap();
            let url = reqwest::Url::parse(&format!("http://fixture{target}")).unwrap();
            let token = url
                .query_pairs()
                .find(|(name, _)| name == "continuation-token")
                .map(|(_, value)| value.into_owned());
            let page = token
                .as_deref()
                .map(|s| s.strip_prefix("page+").unwrap().parse::<usize>().unwrap())
                .unwrap_or(0);
            if middle_failure && page == 1 {
                let previous = middle_fingerprint.get_or_insert(fingerprint.clone());
                assert_eq!(
                    previous, &fingerprint,
                    "page and token must remain identical on retry"
                );
                middle_attempts += 1;
                if middle_attempts <= 2 {
                    answer(&mut socket, 503, b"retry page two").await;
                    continue;
                }
            }
            let pages = if middle_failure { 2 } else { 16 };
            if !middle_failure {
                // Each page costs 50 ms, inside its own 100 ms budget; the full
                // listing costs 800 ms. The socket event determines advancement.
                tokio::time::advance(Duration::from_millis(50)).await;
            }
            let more = page + 1 < pages;
            let next = if more {
                format!(
                    "<NextContinuationToken>page+{}</NextContinuationToken>",
                    page + 1
                )
            } else {
                String::new()
            };
            let body = format!("<ListBucketResult><Name>test</Name><IsTruncated>{more}</IsTruncated>{next}<Contents><Key>log/unique-docs/{page:020}</Key><Size>1</Size><LastModified>2026-12-09T00:00:00Z</LastModified></Contents></ListBucketResult>");
            answer(&mut socket, 200, body.as_bytes()).await;
        }
    }));
    (endpoint, worker, count)
}

#[tokio::test]
#[serial_test::serial]
async fn ha_transport_list_each_page_keeps_its_original_io_deadline() {
    drive(async {
        let _credentials = Credentials::local();
        let (endpoint, _worker, requests) = paginated_fixture(false).await;
        let mut cfg = read_config(&endpoint);
        cfg.io_timeout = Duration::from_millis(100);
        let start = tokio::time::Instant::now();
        let keys = cfg.list_keys("log/unique-docs/").await.unwrap();
        assert_eq!(
            keys,
            (0..16)
                .map(|page| format!("log/unique-docs/{page:020}"))
                .collect::<Vec<_>>()
        );
        assert_eq!(requests.load(Ordering::SeqCst), 16);
        assert_eq!(
            tokio::time::Instant::now() - start,
            Duration::from_millis(800)
        );
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn ha_transport_list_middle_page_retry_never_repeats_or_skips_a_key() {
    drive(async {
        let _credentials = Credentials::local();
        let (endpoint, _worker, requests) = paginated_fixture(true).await;
        let keys = read_config(&endpoint)
            .list_keys("log/unique-docs/")
            .await
            .unwrap();
        assert_eq!(
            keys,
            vec![
                "log/unique-docs/00000000000000000000",
                "log/unique-docs/00000000000000000001"
            ]
        );
        assert_eq!(
            requests.load(Ordering::SeqCst),
            4,
            "first page once, second page three times"
        );
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn ha_transport_list_page_budgets_never_extend_the_enclosing_write_deadline() {
    drive(async {
        let _credentials = Credentials::local();
        let (endpoint, _worker, requests) = paginated_fixture(false).await;
        let mut cfg = read_config(&endpoint);
        cfg.io_timeout = Duration::from_millis(100);
        let start = tokio::time::Instant::now();
        let result = DOCUMENT_DEADLINE
            .scope(
                start + Duration::from_millis(225),
                cfg.list_keys("log/unique-docs/"),
            )
            .await;
        assert!(
            matches!(result, Err(FlapjackError::WriteAckTimeout)),
            "{result:?}"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 5);
        assert!(tokio::time::Instant::now() - start <= Duration::from_millis(250));
    })
    .await;
}

#[cfg(feature = "axum-support")]
#[tokio::test]
#[serial_test::serial]
async fn ha_transport_no_row_confirmation_keeps_the_ambiguous_503_at_its_ack_deadline() {
    use axum::response::IntoResponse;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let _credentials = Credentials::local();
    let server = MockServer::start().await;
    super::tests::mock_persistent_log(&server).await;
    let root = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    let mut cfg = config(&server.uri());
    cfg.ack_timeout = Duration::from_secs(5);
    cfg.io_timeout = Duration::from_secs(10);
    cfg.snapshot_timeout = Duration::from_secs(10);
    cfg.poll_interval = Duration::from_secs(60);
    manager.enable_ha_log(cfg).await.unwrap();
    let log = manager.ha_log().unwrap();
    assert!(log.promote(&manager, "docs", 1).await.unwrap());
    let context = log.index_context("docs").unwrap();
    super::pipeline_tests::stop_remote_workers(&context).await;
    let task = manager.make_noop_task("docs").unwrap();
    assert_eq!(task.committed_oplog_seqs.as_deref(), Some(&[][..]));
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = entered.clone();
    let (send, receive) = std::sync::mpsc::channel();
    struct Release(Option<std::sync::mpsc::Sender<()>>);
    impl Drop for Release {
        fn drop(&mut self) {
            if let Some(send) = self.0.take() {
                let _ = send.send(());
            }
        }
    }
    let release = Release(Some(send));
    let receive = std::sync::Mutex::new(receive);
    let slot = context.upload.journal.lock().await.cursor.slot + 1;
    Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/test/{}",
            log_key("unique-docs", slot)
        )))
        .respond_with(move |_: &wiremock::Request| {
            observed.store(true, Ordering::SeqCst);
            receive
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(20))
                .unwrap();
            ResponseTemplate::new(404)
        })
        .with_priority(1)
        .mount(&server)
        .await;
    tokio::time::pause();
    let response = {
        let request = log.document_request(manager.wait_for_write_durable(&task.id));
        tokio::pin!(request);
        let start = std::time::Instant::now();
        while !entered.load(Ordering::SeqCst) {
            assert!(
                futures::poll!(&mut request).is_pending(),
                "must reach the no-row fence read"
            );
            assert!(start.elapsed() < Duration::from_secs(10));
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(5)).await;
        request.await.unwrap().unwrap_err().into_response()
    };
    tokio::time::resume();
    drop(release);
    manager.graceful_shutdown().await;
    assert_eq!(response.status(), http::StatusCode::SERVICE_UNAVAILABLE);
    assert!(response.headers().get("retry-after").is_none());
    assert_eq!(response.headers()["x-flapjack-write-ambiguous"], "true");
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({
            "message":"Write acknowledgment timed out; write outcome is unknown", "status":503
        })
    );
    assert_eq!(manager.tenant_durable_doc_count("docs").unwrap(), 0);
}

#[tokio::test]
#[serial_test::serial]
async fn ha_transport_startup_deadline_stays_fatal_instead_of_holding_an_index() {
    drive(async {
        let _credentials = Credentials::local();
        let server = RawStore::start(usize::MAX, Failure::StallListing, false).await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let result = manager.enable_ha_log(read_config(&server.endpoint)).await;
        assert!(
            matches!(
                result,
                Err(FlapjackError::HaSnapshotReadUnavailable {
                    cause: crate::error::SnapshotReadFailure::Deadline,
                    ..
                })
            ),
            "storage deadlines must still abort startup: {result:?}"
        );
        assert!(manager.ha_log().is_none());
        assert_eq!(server.listings.load(Ordering::SeqCst), 1);
        manager.graceful_shutdown().await;
    })
    .await;
}
