//! Bounded multipart snapshots. Only completion creates the immutable object.
use super::*;
use s3::serde_types::{CompleteMultipartUploadData, Part};
use std::io::Read;

const SINGLE_PUT_MAX: u64 = 5_000_000_000;
const PART_BYTES: u64 = 64 * 1024 * 1024;

pub(super) fn threshold() -> u64 {
    #[cfg(any(test, feature = "fault-injection"))]
    if let Ok(value) = std::env::var("FLAPJACK_HA_TEST_MULTIPART_THRESHOLD_BYTES") {
        if let Ok(value) = value.parse::<u64>() {
            return value.clamp(1, SINGLE_PUT_MAX);
        }
    }
    SINGLE_PUT_MAX
}

async fn send(
    config: &HaLogConfig,
    key: &str,
    command: Command<'_>,
    headers: http::HeaderMap,
) -> Result<(u16, http::HeaderMap, Vec<u8>)> {
    let bucket = config
        .bucket()?
        .with_extra_headers(headers)
        .map_err(|e| invalid(e.to_string()))?;
    // Replacing an existing numbered part with the same bytes and aborting
    // the same upload are idempotent. Initiation/completion keep their owner.
    let safe_to_repeat = matches!(
        &command,
        Command::PutObject {
            multipart: Some(_),
            ..
        } | Command::AbortMultipartUpload { .. }
    );
    let operation = match &command {
        Command::PutObject { .. } => "multipart part PUT",
        Command::AbortMultipartUpload { .. } => "multipart abort DELETE",
        Command::InitiateMultipartUpload { .. } => "multipart initiation POST",
        Command::CompleteMultipartUpload { .. } => "multipart completion POST",
        _ => return Err(invalid("unsupported multipart command")),
    };
    let deadline = transport::deadline(config.snapshot_timeout);
    let meter = match &command {
        Command::PutObject { .. } => &config.traffic.put,
        Command::InitiateMultipartUpload { .. } | Command::CompleteMultipartUpload { .. } => {
            &config.traffic.post
        }
        Command::AbortMultipartUpload { .. } => &config.traffic.delete,
        _ => return Err(invalid("unsupported multipart command")),
    };
    let request_bytes = command
        .content_length()
        .map_err(|error| invalid(error.to_string()))? as u64;
    let scoped = config.scoped_key(key);
    transport::run(
        operation,
        transport::identity(config),
        deadline,
        safe_to_repeat,
        || async {
            use transport::AttemptError;
            let request = ReqwestRequest::new(&bucket, &scoped, command.clone())
                .await
                .map_err(AttemptError::Wire)?;
            meter.fetch_add(1, Ordering::Relaxed);
            config
                .traffic
                .attempted_send
                .fetch_add(request_bytes, Ordering::Relaxed);
            let response = request.response().await.map_err(AttemptError::Wire)?;
            let status = response.status().as_u16();
            let headers = response.headers().clone();
            if safe_to_repeat && transport::transient_status(status) {
                let _ = config.measured_wire_body(response).await;
                return Err(AttemptError::Status(status));
            }
            let body = config.measured_wire_body(response).await.map_err(|error| {
                if (400..500).contains(&status) {
                    AttemptError::Terminal(storage_error(format!(
                        "{operation} HTTP {status}; {}",
                        traffic::request_error(error)
                    )))
                } else {
                    AttemptError::Wire(error)
                }
            })?;
            Ok((status, headers, body))
        },
    )
    .await
}

struct AbortGuard {
    config: HaLogConfig,
    key: String,
    upload_id: String,
    armed: bool,
}

impl AbortGuard {
    async fn abort(&mut self) {
        if !self.armed {
            return;
        }
        abort(&self.config, &self.key, &self.upload_id).await;
        self.armed = false;
    }
}

impl Drop for AbortGuard {
    fn drop(&mut self) {
        if self.armed {
            // A request deadline can cancel this future between part uploads.
            // Keep cleanup owned after cancellation, without retaining file data.
            let config = self.config.clone();
            let key = self.key.clone();
            let upload_id = self.upload_id.clone();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    abort(&config, &key, &upload_id).await;
                });
            }
        }
    }
}

async fn abort(config: &HaLogConfig, key: &str, upload_id: &str) {
    let outcome = tokio::time::timeout(
        config.snapshot_timeout,
        send(
            config,
            key,
            Command::AbortMultipartUpload { upload_id },
            http::HeaderMap::new(),
        ),
    )
    .await;
    if !matches!(outcome, Ok(Ok((200 | 204 | 404, _, _)))) {
        tracing::error!(
            key,
            upload_id,
            "HA multipart abort failed; upload remains for operator cleanup"
        );
    }
}

pub(super) async fn upload(config: &HaLogConfig, key: &str, path: &Path, size: u64) -> Result<()> {
    let deadline = tokio::time::Instant::now() + config.snapshot_timeout;
    if size > 5 * 1024u64.pow(4) {
        return Err(invalid("snapshot exceeds the multipart object size limit"));
    }
    let mut headers = http::HeaderMap::new();
    for (name, value) in crate::index::s3::upload_encryption_headers()? {
        headers.insert(
            http::header::HeaderName::from_static(name),
            value
                .parse()
                .map_err(|e| invalid(format!("multipart encryption header: {e}")))?,
        );
    }
    let (status, _, body) = tokio::time::timeout_at(
        deadline,
        send(
            config,
            key,
            Command::InitiateMultipartUpload {
                content_type: "application/gzip",
            },
            headers,
        ),
    )
    .await
    .map_err(|_| invalid("multipart initiation deadline"))??;
    if status != 200 {
        return Err(invalid(format!("multipart initiation HTTP {status}")));
    }
    #[derive(Deserialize)]
    struct Initiated {
        #[serde(rename = "UploadId")]
        upload_id: String,
    }
    let initiated: Initiated = quick_xml::de::from_reader(body.as_slice())
        .map_err(|e| invalid(format!("multipart initiation response: {e}")))?;
    if initiated.upload_id.is_empty() {
        return Err(invalid("missing multipart upload ID"));
    }
    let mut guard = AbortGuard {
        config: config.clone(),
        key: key.into(),
        upload_id: initiated.upload_id,
        armed: true,
    };
    let outcome = tokio::time::timeout_at(
        deadline,
        upload_parts(config, key, path, size, &guard.upload_id),
    )
    .await;
    match outcome {
        Ok(Ok(())) => {
            guard.armed = false;
            Ok(())
        }
        Ok(Err(error)) => {
            guard.abort().await;
            Err(error)
        }
        Err(_) => {
            guard.abort().await;
            Err(invalid("multipart snapshot deadline"))
        }
    }
}

async fn upload_parts(
    config: &HaLogConfig,
    key: &str,
    path: &Path,
    size: u64,
    upload_id: &str,
) -> Result<()> {
    let part_bytes = PART_BYTES.max(size.div_ceil(10_000));
    let mut file = std::fs::File::open(path)?;
    let mut remaining = size;
    let mut parts = Vec::new();
    while remaining > 0 {
        let mut bytes = vec![0; remaining.min(part_bytes) as usize];
        file.read_exact(&mut bytes)?;
        let number = parts.len() as u32 + 1;
        let command = Command::PutObject {
            content: &bytes,
            content_type: "application/gzip",
            custom_headers: None,
            multipart: Some(s3::command::Multipart::new(number, upload_id)),
        };
        let (status, headers, _) = send(config, key, command, http::HeaderMap::new()).await?;
        if status != 200 {
            return Err(invalid(format!("multipart part {number} HTTP {status}")));
        }
        let etag = headers
            .get(http::header::ETAG)
            .and_then(|h| h.to_str().ok())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid("multipart part has no ETag"))?;
        parts.push(Part {
            etag: etag.into(),
            part_number: number,
        });
        remaining -= bytes.len() as u64;
    }
    let mut extra = [0];
    if file.read(&mut extra)? != 0 {
        return Err(invalid("snapshot file grew during upload"));
    }
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::IF_NONE_MATCH,
        http::HeaderValue::from_static("*"),
    );
    let (status, _, body) = send(
        config,
        key,
        Command::CompleteMultipartUpload {
            upload_id,
            data: CompleteMultipartUploadData { parts },
        },
        headers,
    )
    .await?;
    if status != 200 {
        return Err(invalid(format!(
            "conditional multipart completion HTTP {status}"
        )));
    }
    validate_completion(&body, &config.s3.bucket_name, &config.scoped_key(key))
}

fn validate_completion(body: &[u8], bucket: &str, key: &str) -> Result<()> {
    let mut reader = quick_xml::Reader::from_reader(body);
    loop {
        match reader
            .read_event()
            .map_err(|e| invalid(format!("multipart completion XML: {e}")))?
        {
            quick_xml::events::Event::Start(element)
                if element.local_name().as_ref() == b"CompleteMultipartUploadResult" =>
            {
                break
            }
            quick_xml::events::Event::Decl(_) | quick_xml::events::Event::Text(_) => continue,
            _ => {
                return Err(invalid(
                    "multipart completion returned an error or invalid XML",
                ))
            }
        }
    }
    #[derive(Deserialize)]
    struct Completed {
        #[serde(rename = "Bucket")]
        bucket: String,
        #[serde(rename = "Key")]
        key: String,
        #[serde(rename = "ETag")]
        etag: String,
    }
    let completed: Completed = quick_xml::de::from_reader(body)
        .map_err(|e| invalid(format!("multipart completion response: {e}")))?;
    if completed.bucket != bucket || completed.key != key || completed.etag.is_empty() {
        return Err(invalid(
            "multipart completion identifies a different object",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::ha_log::tests::{config, Credentials};
    use wiremock::{
        matchers::{method, query_param},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    #[serial_test::serial]
    async fn completion_requires_create_condition_and_valid_success_xml() {
        let _credentials = Credentials::local();
        for (completion_status, body, success) in [
            (200, "<CompleteMultipartUploadResult><Bucket>test</Bucket><Key>snapshots/id/file.tar.gz</Key><ETag>etag</ETag></CompleteMultipartUploadResult>", true),
            (200, "<Error><Code>InternalError</Code></Error>", false),
            (412, "<Error><Code>PreconditionFailed</Code></Error>", false),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST")).and(query_param("uploads", ""))
                .respond_with(ResponseTemplate::new(200).set_body_string("<InitiateMultipartUploadResult><UploadId>owned-upload</UploadId></InitiateMultipartUploadResult>"))
                .mount(&server).await;
            Mock::given(method("PUT")).respond_with(ResponseTemplate::new(200).insert_header("ETag", "etag"))
                .mount(&server).await;
            Mock::given(method("POST")).and(query_param("uploadId", "owned-upload"))
                .respond_with(ResponseTemplate::new(completion_status).set_body_string(body))
                .mount(&server).await;
            Mock::given(method("DELETE")).respond_with(ResponseTemplate::new(204)).mount(&server).await;
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), b"snapshot bytes").unwrap();
            let outcome = upload(&config(&server.uri()), "snapshots/id/file.tar.gz", file.path(), 14).await;
            assert_eq!(outcome.is_ok(), success, "{outcome:?}");
            let requests = server.received_requests().await.unwrap();
            let complete = requests.iter().find(|r| r.method.as_str()=="POST" && r.url.query_pairs().any(|(key,_)|key=="uploadId")).unwrap();
            assert_eq!(complete.headers.get("if-none-match").unwrap(), "*");
            assert_eq!(requests.iter().filter(|r|r.method.as_str()=="DELETE").count(), usize::from(!success));
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_part_aborts_its_upload_without_completing() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        Mock::given(method("POST")).and(query_param("uploads", ""))
            .respond_with(ResponseTemplate::new(200).set_body_string("<InitiateMultipartUploadResult><UploadId>owned-upload</UploadId></InitiateMultipartUploadResult>"))
            .mount(&server).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"snapshot bytes").unwrap();
        assert!(upload(
            &config(&server.uri()),
            "snapshots/id/file.tar.gz",
            file.path(),
            14
        )
        .await
        .is_err());
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .map(|r| r.method.as_str())
                .collect::<Vec<_>>(),
            ["POST", "PUT", "PUT", "PUT", "DELETE"]
        );
        let parts: Vec<_> = requests
            .iter()
            .filter(|r| r.method.as_str() == "PUT")
            .collect();
        assert_eq!(parts.len(), 3);
        for part in parts {
            assert_eq!(part.body, b"snapshot bytes");
            assert!(part
                .url
                .query_pairs()
                .any(|(key, value)| key == "uploadId" && value == "owned-upload"));
            assert!(part
                .url
                .query_pairs()
                .any(|(key, value)| key == "partNumber" && value == "1"));
        }
        assert!(requests
            .last()
            .unwrap()
            .url
            .query_pairs()
            .any(|(key, value)| key == "uploadId" && value == "owned-upload"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn slice2_multipart_uses_one_budget_across_initiation_and_parts() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        Mock::given(method("POST")).and(query_param("uploads",""))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3))
                .set_body_string("<InitiateMultipartUploadResult><UploadId>owned-budget</UploadId></InitiateMultipartUploadResult>"))
            .mount(&server).await;
        Mock::given(method("PUT"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(3))
                    .insert_header("ETag", "part"),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST")).and(query_param("uploadId","owned-budget"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<CompleteMultipartUploadResult><Bucket>test</Bucket><Key>snapshots/id/file.tar.gz</Key><ETag>done</ETag></CompleteMultipartUploadResult>"))
            .mount(&server).await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let mut cfg = config(&server.uri());
        cfg.snapshot_timeout = Duration::from_secs(5);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"data").unwrap();
        let outcome = upload(&cfg, "snapshots/id/file.tar.gz", file.path(), 4).await;
        assert!(
            outcome.is_err(),
            "two phases must not each receive a fresh transfer budget"
        );
        assert!(outcome.unwrap_err().to_string().contains("deadline"));
        let requests = server.received_requests().await.unwrap();
        if requests.iter().any(|r| r.method.as_str() == "PUT") {
            assert_eq!(
                requests
                    .iter()
                    .filter(|r| r.method.as_str() == "DELETE")
                    .count(),
                1
            );
        }
    }

    #[test]
    fn embedded_error_in_a_200_is_not_success() {
        assert!(
            validate_completion(b" \n<Error><Code>SlowDown</Code></Error>", "test", "key").is_err()
        );
        assert!(validate_completion(b"<CompleteMultipartUploadResult><Bucket>test</Bucket><Key>other</Key><ETag>x</ETag></CompleteMultipartUploadResult>", "test", "key").is_err());
    }
}

#[cfg(test)]
mod transport_retry_tests {
    use super::*;
    use crate::index::ha_log::tests::Credentials;
    use crate::index::ha_log::transport_tests::{drive, read_config, Failure, RawStore};

    #[tokio::test]
    #[serial_test::serial]
    async fn multipart_part_retries_identical_bytes_at_the_same_upload_part() {
        drive(async {
            let _credentials = Credentials::local();
            let server = RawStore::start(2, Failure::Drop, true).await;
            let bytes = b"immutable part bytes";
            let outcome = send(
                &read_config(&server.endpoint),
                "snapshots/unique-docs/part.tar.gz",
                Command::PutObject {
                    content: bytes,
                    content_type: "application/gzip",
                    custom_headers: None,
                    multipart: Some(s3::command::Multipart::new(1, "owned-test-upload")),
                },
                http::HeaderMap::new(),
            )
            .await
            .unwrap();
            assert_eq!(outcome.0, 200);
            assert_eq!(server.count(), 3);
            let fingerprints = server.fingerprints();
            assert_eq!(fingerprints.len(), 3);
            assert!(fingerprints.iter().all(|value| value == &fingerprints[0]));
            assert_eq!(fingerprints[0].1, bytes.len());
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn multipart_abort_retries_only_its_existing_upload_identity() {
        drive(async {
            let _credentials = Credentials::local();
            let server = RawStore::start(2, Failure::Drop, true).await;
            let outcome = send(
                &read_config(&server.endpoint),
                "snapshots/unique-docs/part.tar.gz",
                Command::AbortMultipartUpload {
                    upload_id: "owned-test-upload",
                },
                http::HeaderMap::new(),
            )
            .await
            .unwrap();
            assert_eq!(outcome.0, 200);
            assert_eq!(server.count(), 3);
            let fingerprints = server.fingerprints();
            assert_eq!(fingerprints.len(), 3);
            assert!(fingerprints.iter().all(|value| value == &fingerprints[0]));
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn uncertain_multipart_initiation_and_completion_remain_single_attempt() {
        drive(async {
            let _credentials = Credentials::local();
            for command in [
                Command::InitiateMultipartUpload {
                    content_type: "application/gzip",
                },
                Command::CompleteMultipartUpload {
                    upload_id: "owned-test-upload",
                    data: CompleteMultipartUploadData { parts: Vec::new() },
                },
            ] {
                let server = RawStore::start(2, Failure::Drop, true).await;
                assert!(send(
                    &read_config(&server.endpoint),
                    "snapshots/unique-docs/part.tar.gz",
                    command,
                    http::HeaderMap::new()
                )
                .await
                .is_err());
                assert_eq!(
                    server.count(),
                    1,
                    "uncertain POST still belongs to its existing reconciliation/cleanup owner"
                );
            }
        })
        .await;
    }
}

#[cfg(test)]
pub(super) async fn signing_part_for_test(config: &HaLogConfig) -> Vec<u8> {
    let (status, _, body) = send(
        config,
        "snapshots/unique-docs/part.tar.gz",
        Command::PutObject {
            content: b"identical part bytes",
            content_type: "application/gzip",
            custom_headers: None,
            multipart: Some(s3::command::Multipart::new(1, "owned-signing-upload")),
        },
        http::HeaderMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(status, 200);
    body
}
