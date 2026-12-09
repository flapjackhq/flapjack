//! Engine-side wire attempts and payload counters; excludes HTTP/TLS overhead.
use super::*;
use futures::StreamExt;

// Keep the cause that reqwest's Display omits, without its signed request URL.
// Non-transport variants can contain response bodies or credential errors, so
// they deliberately do not contribute arbitrary text to transport diagnostics.
pub(super) fn request_error(error: s3::error::S3Error) -> String {
    let error = match error {
        s3::error::S3Error::Reqwest(error) => error,
        s3::error::S3Error::Io(error) => {
            return format!(
                "io_kind={:?} os_error={:?}",
                error.kind(),
                error.raw_os_error()
            )
        }
        s3::error::S3Error::HttpFailWithBody(status, _) => return format!("HTTP {status}"),
        _ => return "S3 request failed before transport".to_owned(),
    };
    let error = error.without_url();
    let mut parts = vec![format!(
        "reqwest timeout={} connect={} request={} body={}",
        error.is_timeout(),
        error.is_connect(),
        error.is_request(),
        error.is_body()
    )];
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(cause) = source {
        let text = cause
            .to_string()
            .split_whitespace()
            .map(|word| {
                if word.contains("://") {
                    "[URL omitted]"
                } else {
                    word
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        parts.push(text);
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            parts.push(format!(
                "io_kind={:?} os_error={:?}",
                io.kind(),
                io.raw_os_error()
            ));
        }
        source = cause.source();
    }
    parts.join("; source: ")
}

#[derive(Default)]
pub(super) struct Traffic {
    pub get: AtomicU64,
    pub list: AtomicU64,
    pub put: AtomicU64,
    pub post: AtomicU64,
    pub delete: AtomicU64,
    pub received: AtomicU64,
    pub attempted_send: AtomicU64,
}

impl Traffic {
    pub(super) fn snapshot(&self) -> serde_json::Value {
        let get = self.get.load(Ordering::Relaxed);
        let list = self.list.load(Ordering::Relaxed);
        let put = self.put.load(Ordering::Relaxed);
        let post = self.post.load(Ordering::Relaxed);
        let delete = self.delete.load(Ordering::Relaxed);
        serde_json::json!({"requests":get+list+put+post+delete,
            "get_requests":get,"list_requests":list,"put_requests":put,
            "post_requests":post,"delete_requests":delete,
            "response_payload_bytes":self.received.load(Ordering::Relaxed),
            "attempted_request_payload_bytes":self.attempted_send.load(Ordering::Relaxed),
            "byte_scope":"payload only; excludes HTTP and TLS; request bytes are attempted body sizes"})
    }
}

impl HaLogConfig {
    pub(super) async fn measured_body(&self, response: reqwest::Response) -> Result<Vec<u8>> {
        self.measured_wire_body(response)
            .await
            .map_err(|error| storage_error(format!("S3 response body: {error}")))
    }

    pub(super) async fn measured_wire_body(
        &self,
        response: reqwest::Response,
    ) -> std::result::Result<Vec<u8>, s3::error::S3Error> {
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| s3::error::S3Error::Reqwest(error.without_url()))?;
            self.traffic
                .received
                .fetch_add(chunk.len() as u64, Ordering::Relaxed);
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    pub(super) async fn list_keys(&self, relative_prefix: &str) -> Result<Vec<String>> {
        self.list_keys_after(relative_prefix, None).await
    }

    async fn list_keys_after(
        &self,
        relative_prefix: &str,
        relative_after: Option<&str>,
    ) -> Result<Vec<String>> {
        Ok(self
            .list_objects_after(relative_prefix, relative_after)
            .await?
            .into_iter()
            .map(|(key, _)| key)
            .collect())
    }

    pub(super) async fn list_objects_after(
        &self,
        relative_prefix: &str,
        relative_after: Option<&str>,
    ) -> Result<Vec<(String, u64)>> {
        use transport::AttemptError;
        let bucket = self.bucket()?;
        let prefix = self.scoped_key(relative_prefix);
        let start_after = relative_after.map(|key| self.scoped_key(key));
        let mut token = None;
        let mut seen = BTreeSet::new();
        let mut keys = Vec::new();
        loop {
            // Pagination keeps its original per-page IO budget. A document
            // request's enclosing acknowledgement deadline still caps every page.
            let deadline = transport::deadline(self.transfer_timeout(relative_prefix));
            let bytes = transport::run(
                "LIST",
                transport::identity(self),
                deadline,
                true,
                || async {
                    let request = ReqwestRequest::new(
                        &bucket,
                        "/",
                        Command::ListObjectsV2 {
                            prefix: prefix.clone(),
                            delimiter: None,
                            continuation_token: token.clone(),
                            start_after: start_after.clone(),
                            max_keys: Some(1000),
                        },
                    )
                    .await
                    .map_err(AttemptError::Wire)?;
                    self.traffic.list.fetch_add(1, Ordering::Relaxed);
                    let response = request.response().await.map_err(AttemptError::Wire)?;
                    let status = response.status().as_u16();
                    if status != 200 {
                        let _ = self.measured_wire_body(response).await;
                        return Err(AttemptError::Status(status));
                    }
                    self.measured_wire_body(response)
                        .await
                        .map_err(AttemptError::Wire)
                },
            )
            .await?;
            let page: s3::serde_types::ListBucketResult =
                quick_xml::de::from_reader(bytes.as_slice())
                    .map_err(|error| invalid(format!("LIST body: {error}")))?;
            if page.prefix.as_ref().is_some_and(|value| value != &prefix) {
                return Err(invalid("LIST returned a different prefix"));
            }
            for object in page.contents {
                if !object.key.starts_with(&prefix) {
                    return Err(invalid("LIST escaped the requested prefix"));
                }
                let key = if self.prefix.is_empty() {
                    object.key
                } else {
                    object
                        .key
                        .strip_prefix(&format!("{}/", self.prefix))
                        .ok_or_else(|| invalid("LIST escaped namespace"))?
                        .to_owned()
                };
                keys.push((key, object.size));
            }
            if !page.is_truncated {
                break;
            }
            let next = page
                .next_continuation_token
                .filter(|value| !value.is_empty())
                .ok_or_else(|| invalid("truncated LIST has no continuation token"))?;
            if !seen.insert(next.clone()) {
                return Err(invalid("LIST continuation token repeated"));
            }
            token = Some(next);
        }
        keys.sort();
        keys.dedup();
        Ok(keys)
    }

    pub async fn log_slots(&self, identity: &str) -> Result<Vec<u64>> {
        self.log_slots_from(identity, None).await
    }

    pub(super) async fn log_slots_after(&self, identity: &str, slot: u64) -> Result<Vec<u64>> {
        self.log_slots_from(identity, Some(slot)).await
    }

    async fn log_slots_from(&self, identity: &str, after: Option<u64>) -> Result<Vec<u64>> {
        let prefix = format!("log/{identity}/");
        let anchor = after.map(|slot| log_key(identity, slot));
        let mut slots = Vec::new();
        for key in self.list_keys_after(&prefix, anchor.as_deref()).await? {
            let suffix = key
                .strip_prefix(&prefix)
                .ok_or_else(|| invalid("log LIST escaped identity"))?;
            // Other keys are not log objects. Canonical numbers have exactly
            // twenty digits, including leading zeroes, and never slot zero.
            if suffix.len() != 20 || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
                continue;
            }
            let slot = suffix
                .parse::<u64>()
                .map_err(|_| invalid("invalid numeric log slot"))?;
            if slot == 0 {
                return Err(invalid("log slot zero is invalid"));
            }
            if after.is_none_or(|after| slot > after) {
                slots.push(slot);
            }
        }
        slots.sort_unstable();
        Ok(slots)
    }
}
