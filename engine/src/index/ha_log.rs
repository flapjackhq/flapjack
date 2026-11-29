//! Experimental single-writer document log. No cleanup, followers or takeover.
//!
//! The journal is synced before PUT. Uncertainty is settled by GET; a confirmed
//! missing slot permits a conditional re-send of identical bytes to that slot.
use crate::error::{FlapjackError, Result};
use crate::index::oplog::OpLogEntry;
use crate::index::s3::S3Config;
use crate::index::utils::atomic_write;
use crate::IndexManager;
use s3::command::Command;
use s3::request::{tokio_backend::ReqwestRequest, Request as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::Mutex;

pub const MAX_ENTRIES_BYTES: usize = 8 * 1024 * 1024;
tokio::task_local! { static DOCUMENT_DEADLINE: tokio::time::Instant; }

pub const STATE_FILE: &str = "ha-log-state.json";
pub const SNAPSHOT_FILE: &str = "ha-snapshot.json";

fn invalid(message: impl Into<String>) -> FlapjackError {
    FlapjackError::S3(format!("HA log: {}", message.into()))
}

pub fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[derive(Clone)]
pub struct HaLogConfig {
    pub s3: S3Config,
    pub prefix: String,
    pub identities: BTreeMap<String, String>,
    pub ack_timeout: Duration,
    pub io_timeout: Duration,
    pub snapshot_timeout: Duration,
    pool: Arc<std::sync::OnceLock<s3::Bucket>>,
    pub writer_id: String,
}

impl HaLogConfig {
    pub fn from_env() -> Result<Option<Self>> {
        match std::env::var("FLAPJACK_HA_S3_LOG").as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("") | Ok("0") => return Ok(None),
            Ok("1") => (),
            _ => return Err(invalid("FLAPJACK_HA_S3_LOG must be 0 or 1")),
        }
        crate::index::snapshot::validate_ha_encryption_config()?;
        let s3 = S3Config::from_env().ok_or_else(|| invalid("S3 configuration is required"))?;
        crate::index::s3::upload_encryption_headers()?;
        let prefix = std::env::var("FLAPJACK_HA_S3_PREFIX").unwrap_or_default();
        validate_prefix(&prefix)?;
        let identities: BTreeMap<String, String> = serde_json::from_str(
            &std::env::var("FLAPJACK_HA_INDEX_IDENTITIES")
                .map_err(|_| invalid("FLAPJACK_HA_INDEX_IDENTITIES is required"))?,
        )?;
        let mut seen = BTreeSet::new();
        if identities.is_empty() {
            return Err(invalid("at least one index identity is required"));
        }
        for (tenant, identity) in &identities {
            crate::validate_index_name(tenant)?;
            if identity.is_empty()
                || identity.len() > 128
                || !identity
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
                || !seen.insert(identity)
            {
                return Err(invalid(
                    "index identities must be unique safe path components",
                ));
            }
        }
        fn duration(name: &str, default: u64) -> Result<Duration> {
            let ms = std::env::var(name)
                .map_or(Ok(default), |s| s.parse::<u64>())
                .map_err(|_| invalid(format!("invalid {name}")))?;
            if ms == 0 {
                return Err(invalid(format!("{name} must be positive")));
            }
            Ok(Duration::from_millis(ms))
        }
        Ok(Some(Self {
            s3,
            prefix,
            identities,
            ack_timeout: duration("FLAPJACK_HA_ACK_TIMEOUT_MS", 10_000)?,
            io_timeout: duration("FLAPJACK_HA_IO_TIMEOUT_MS", 3_000)?,
            snapshot_timeout: duration("FLAPJACK_HA_SNAPSHOT_TIMEOUT_MS", 1_800_000)?,
            pool: Arc::new(std::sync::OnceLock::new()),
            writer_id: uuid::Uuid::new_v4().to_string(),
        }))
    }

    fn bucket(&self) -> Result<s3::Bucket> {
        if self.pool.get().is_none() {
            // One transport pool for HA. Its long client timeout must not cut
            // snapshots off at the library's 60 s default; log I/O is bounded
            // separately below. Clones share sockets, never credential state.
            let bucket = s3::Bucket::new(
                &self.s3.bucket_name,
                self.s3.region()?,
                s3::creds::Credentials::anonymous().map_err(|e| invalid(e.to_string()))?,
            )
            .map_err(|e| invalid(e.to_string()))?
            .with_request_timeout(self.snapshot_timeout)
            .map_err(|e| invalid(e.to_string()))?;
            let bucket = if self.s3.endpoint.is_some() {
                bucket.with_path_style()
            } else {
                bucket
            };
            let _ = self.pool.set(*bucket);
        }
        let mut bucket = self.pool.get().unwrap().clone();
        bucket.set_credentials(
            s3::creds::Credentials::default().map_err(|e| invalid(e.to_string()))?,
        );
        Ok(bucket)
    }

    fn transfer_timeout(&self, key: &str) -> Duration {
        if key.starts_with("snapshots/") {
            self.snapshot_timeout
        } else {
            self.io_timeout
        }
    }

    pub async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let bucket = self.bucket()?;
        let response = tokio::time::timeout(
            self.transfer_timeout(key),
            bucket.get_object(self.scoped_key(key)),
        )
        .await
        .map_err(|_| invalid("GET deadline"))?
        .map_err(|e| invalid(format!("GET: {e}")))?;
        match response.status_code() {
            200 => Ok(Some(response.to_vec())),
            404 => Ok(None),
            status => Err(invalid(format!("GET HTTP {status}"))),
        }
    }

    pub async fn create(&self, key: &str, bytes: &[u8]) -> Result<()> {
        let bucket = self.bucket()?;
        let scoped_key = self.scoped_key(key);
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::IF_NONE_MATCH,
            http::HeaderValue::from_static("*"),
        );
        for (name, value) in crate::index::s3::upload_encryption_headers()? {
            headers.insert(
                http::header::HeaderName::from_static(name),
                value
                    .parse()
                    .map_err(|e: http::header::InvalidHeaderValue| invalid(e.to_string()))?,
            );
        }
        // The high-level builder calls response_data(), which automatically
        // retries transport failures. Use the signed, single-attempt primitive
        // so the very first uncertain result transfers ownership to GET.
        let request = ReqwestRequest::new(
            &bucket,
            &scoped_key,
            Command::PutObject {
                content: bytes,
                content_type: if key.ends_with(".tar.gz") {
                    "application/gzip"
                } else {
                    "application/json"
                },
                custom_headers: Some(headers),
                multipart: None,
            },
        )
        .await
        .map_err(|e| invalid(e.to_string()))?;
        let response = tokio::time::timeout(self.transfer_timeout(key), async {
            let response = if bytes.len() > 16 * 1024 * 1024 {
                // A single >2 GiB buffer reaches macOS writev as an invalid
                // write. Keep one signed conditional PUT and its exact length,
                // while yielding bounded body buffers to the same HTTP pool.
                bucket
                    .http_client()
                    .put(request.url()?.as_str())
                    .headers(request.headers().await?)
                    .body(reqwest::Body::wrap_stream(upload_chunks(bytes.to_vec())))
                    .send()
                    .await?
            } else {
                request.response().await?
            };
            let status = response.status();
            // Drain the response so its connection returns to the shared pool.
            let _ = response.bytes().await?;
            Ok::<_, s3::error::S3Error>(status)
        })
        .await
        .map_err(|_| invalid("PUT deadline"))?
        .map_err(|e| invalid(format!("PUT: {e}")))?;
        if response.as_u16() != 200 {
            return Err(invalid(format!("conditional PUT HTTP {}", response)));
        }
        Ok(())
    }

    /// A single conditional file PUT; the body and digest are both streamed.
    pub async fn create_file(&self, key: &str, path: &Path) -> Result<()> {
        let size = std::fs::metadata(path)?.len();
        if size > 5_000_000_000 {
            return Err(FlapjackError::InvalidDocument(
                "snapshot exceeds the 5 GB single-PUT limit; multipart upload is not supported"
                    .into(),
            ));
        }
        let bucket = self.bucket()?;
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::IF_NONE_MATCH,
            http::HeaderValue::from_static("*"),
        );
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/gzip"),
        );
        headers.insert(
            http::header::CONTENT_LENGTH,
            size.to_string()
                .parse()
                .map_err(|e| invalid(format!("file size: {e}")))?,
        );
        for (name, value) in crate::index::s3::upload_encryption_headers()? {
            headers.insert(
                http::header::HeaderName::from_static(name),
                value
                    .parse()
                    .map_err(|e| invalid(format!("encryption header: {e}")))?,
            );
        }
        // Presigning supports a file body without constructing a fake in-memory
        // PutObject command. The create condition and encryption headers are signed.
        let url = bucket
            .presign_put(
                self.scoped_key(key),
                self.snapshot_timeout.as_secs().clamp(1, 604800) as u32,
                Some(headers.clone()),
                None,
            )
            .await
            .map_err(|_| invalid("file PUT signing failed"))?;
        let file = std::fs::File::open(path)?;
        let stream = futures::stream::try_unfold(file, |mut file| async move {
            use std::io::Read;
            let mut chunk = vec![0; 64 * 1024];
            let count = file.read(&mut chunk)?;
            if count == 0 {
                Ok::<_, std::io::Error>(None)
            } else {
                chunk.truncate(count);
                Ok(Some((chunk, file)))
            }
        });
        tokio::time::timeout(self.snapshot_timeout, async {
            let response = bucket
                .http_client()
                .put(url)
                .headers(headers)
                .body(reqwest::Body::wrap_stream(stream))
                .send()
                .await
                .map_err(|e| invalid(format!("file PUT: {}", e.without_url())))?;
            let status = response.status();
            response
                .bytes()
                .await
                .map_err(|e| invalid(format!("file PUT body: {}", e.without_url())))?;
            if status.as_u16() != 200 {
                return Err(invalid(format!("conditional file PUT HTTP {status}")));
            }
            Ok(())
        })
        .await
        .map_err(|_| invalid("snapshot file PUT deadline"))?
    }

    pub async fn download_file(&self, key: &str, path: &Path) -> Result<u64> {
        use futures::StreamExt;
        use std::io::Write;
        let bucket = self.bucket()?;
        let scoped_key = self.scoped_key(key);
        let request = ReqwestRequest::new(&bucket, &scoped_key, Command::GetObject)
            .await
            .map_err(|e| invalid(e.to_string()))?;
        tokio::time::timeout(self.snapshot_timeout, async {
            let response = request
                .response()
                .await
                .map_err(|e| invalid(format!("file GET: {e}")))?;
            if response.status().as_u16() != 200 {
                return Err(invalid(format!(
                    "snapshot file GET HTTP {}",
                    response.status()
                )));
            }
            let mut stream = response.bytes_stream();
            let mut file = std::io::BufWriter::new(std::fs::File::create(path)?);
            let mut total = 0u64;
            while let Some(chunk) = stream.next().await {
                let chunk =
                    chunk.map_err(|e| invalid(format!("file GET body: {}", e.without_url())))?;
                total += chunk.len() as u64;
                file.write_all(&chunk)?;
            }
            file.flush()?;
            file.get_ref().sync_all()?;
            Ok(total)
        })
        .await
        .map_err(|_| invalid("snapshot file GET deadline"))?
    }

    pub async fn snapshot_notes(&self, identity: &str) -> Result<Vec<String>> {
        let bucket = self.bucket()?;
        let pages = tokio::time::timeout(
            self.snapshot_timeout,
            bucket.list(self.scoped_key(&format!("snapshots/{identity}/")), None),
        )
        .await
        .map_err(|_| invalid("snapshot LIST deadline"))?
        .map_err(|e| invalid(format!("snapshot LIST: {e}")))?;
        let mut keys: Vec<_> = pages
            .into_iter()
            .flat_map(|p| p.contents)
            .map(|o| o.key)
            .filter_map(|key| {
                if self.prefix.is_empty() {
                    Some(key)
                } else {
                    key.strip_prefix(&format!("{}/", self.prefix))
                        .map(str::to_owned)
                }
            })
            .filter(|k| k.ends_with(".json"))
            .collect();
        keys.sort();
        Ok(keys)
    }

    fn scoped_key(&self, key: &str) -> String {
        if self.prefix.is_empty() {
            key.into()
        } else {
            format!("{}/{key}", self.prefix)
        }
    }
}

fn validate_prefix(prefix: &str) -> Result<()> {
    if !prefix.is_empty()
        && prefix.split('/').any(|part| {
            part.is_empty()
                || part == "."
                || part == ".."
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        })
    {
        return Err(invalid("FLAPJACK_HA_S3_PREFIX must contain safe nonempty path components without leading/trailing slashes"));
    }
    Ok(())
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Cursor {
    pub slot: u64,
    pub source_seq: u64,
    pub hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogObject {
    pub format: u32,
    pub record_type: String,
    pub index_identity: String,
    pub tenant_id: String,
    pub slot: u64,
    pub batch_id: String,
    pub digest: String,
    pub promotion_number: u64,
    pub writer_id: String,
    pub previous_hash: String,
    pub entries: Vec<OpLogEntry>,
}

pub fn log_key(identity: &str, slot: u64) -> String {
    format!("log/{identity}/{slot:020}")
}

impl LogObject {
    fn new(
        config: &HaLogConfig,
        tenant: &str,
        identity: &str,
        cursor: &Cursor,
        entries: Vec<OpLogEntry>,
    ) -> Result<Self> {
        Ok(Self {
            format: 1,
            record_type: "batch".into(),
            index_identity: identity.into(),
            tenant_id: tenant.into(),
            slot: cursor
                .slot
                .checked_add(1)
                .ok_or_else(|| invalid("slot exhausted"))?,
            batch_id: uuid::Uuid::new_v4().to_string(),
            digest: sha256(&serde_json::to_vec(&entries)?),
            promotion_number: 0,
            writer_id: config.writer_id.clone(),
            previous_hash: cursor.hash.clone(),
            entries,
        })
    }

    fn validate_coordinates(&self, tenant: &str, identity: &str, cursor: &Cursor) -> Result<u64> {
        if self.format != 1
            || self.record_type != "batch"
            || self.index_identity != identity
            || self.tenant_id != tenant
            || cursor.slot.checked_add(1) != Some(self.slot)
            || self.previous_hash != cursor.hash
            || self.entries.is_empty()
            || self.batch_id.is_empty()
        {
            return Err(invalid("invalid log identity, slot, chain or digest"));
        }
        let mut seq = cursor.source_seq;
        for entry in &self.entries {
            if seq.checked_add(1) != Some(entry.seq)
                || entry.tenant_id != tenant
                || !matches!(entry.op_type.as_str(), "upsert" | "delete")
            {
                return Err(invalid("noncontiguous or unsupported log entry"));
            }
            seq = entry.seq;
        }
        Ok(seq)
    }

    pub fn validate_after(&self, tenant: &str, identity: &str, cursor: &Cursor) -> Result<Cursor> {
        let seq = self.validate_coordinates(tenant, identity, cursor)?;
        if self.digest != sha256(&serde_json::to_vec(&self.entries)?) {
            return Err(invalid("invalid entry digest"));
        }
        Ok(Cursor {
            slot: self.slot,
            source_seq: seq,
            hash: sha256(&serde_json::to_vec(self)?),
        })
    }

    /// Validate the stored wire representation without reserializing payload
    /// values (in particular floating-point numbers) to calculate its hashes.
    pub fn decode_stored_after(
        bytes: &[u8],
        tenant: &str,
        identity: &str,
        cursor: &Cursor,
    ) -> Result<(Self, Cursor)> {
        #[derive(Deserialize)]
        struct RawEntries<'a> {
            #[serde(borrow)]
            entries: &'a serde_json::value::RawValue,
        }
        let object: Self = serde_json::from_slice(bytes)?;
        let raw: RawEntries<'_> = serde_json::from_slice(bytes)?;
        let seq = object.validate_coordinates(tenant, identity, cursor)?;
        if object.digest != sha256(raw.entries.get().as_bytes()) {
            return Err(invalid("stored entry digest mismatch"));
        }
        let next = Cursor {
            slot: object.slot,
            source_seq: seq,
            hash: sha256(bytes),
        };
        Ok((object, next))
    }

    fn same_batch_header(&self, other: &Self) -> bool {
        self.format == other.format
            && self.record_type == other.record_type
            && self.index_identity == other.index_identity
            && self.tenant_id == other.tenant_id
            && self.slot == other.slot
            && self.batch_id == other.batch_id
            && self.digest == other.digest
            && self.promotion_number == other.promotion_number
            && self.writer_id == other.writer_id
            && self.previous_hash == other.previous_hash
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    format: u32,
    identity: String,
    #[serde(default)]
    prefix: String,
    cursor: Cursor,
    #[serde(default, skip_serializing)]
    pending: Option<LogObject>,
    #[serde(default)]
    pending_wire: Option<String>,
}

impl Journal {
    fn load(bytes: &[u8]) -> Result<Self> {
        #[derive(Deserialize)]
        struct LegacyRawPending<'a> {
            #[serde(borrow)]
            pending: Option<&'a serde_json::value::RawValue>,
        }
        let mut journal: Self = serde_json::from_slice(bytes)?;
        if let Some(pending) = &journal.pending {
            // Upgrade the accepted slice-1a journal from its exact raw field,
            // never from a reconstructed JSON object.
            if journal.pending_wire.is_none() {
                let legacy: LegacyRawPending<'_> = serde_json::from_slice(bytes)?;
                journal.pending_wire = Some(
                    legacy
                        .pending
                        .ok_or_else(|| invalid("missing legacy batch bytes"))?
                        .get()
                        .to_string(),
                );
            }
            let decoded: LogObject = serde_json::from_str(journal.pending_wire.as_ref().unwrap())?;
            if !pending.same_batch_header(&decoded) {
                return Err(invalid("journal header and immutable batch bytes disagree"));
            }
            journal.pending = Some(decoded);
        }
        if let Some(wire) = &journal.pending_wire {
            journal.pending = Some(serde_json::from_str(wire)?);
        }
        Ok(journal)
    }

    fn save(&self, path: &Path) -> Result<()> {
        atomic_write(path, &serde_json::to_vec(self)?)?;
        Ok(())
    }
}

pub fn save_recovered_cursor(
    path: &Path,
    identity: &str,
    prefix: &str,
    cursor: Cursor,
) -> Result<()> {
    Journal {
        format: 1,
        identity: identity.into(),
        prefix: prefix.into(),
        cursor,
        pending: None,
        pending_wire: None,
    }
    .save(&path.join(STATE_FILE))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotNote {
    pub format: u32,
    pub tenant_id: String,
    pub index_identity: String,
    pub cursor: Cursor,
    pub floor: u64,
    pub snapshot_key: String,
    pub snapshot_sha256: String,
}

struct IndexUpload {
    journal: Mutex<Journal>,
    confirmed: AtomicU64,
    held: std::sync::Mutex<Option<String>>,
}

pub struct HaLog {
    pub config: HaLogConfig,
    indexes: BTreeMap<String, Arc<IndexUpload>>,
    workers: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl Drop for HaLog {
    fn drop(&mut self) {
        for worker in self.workers.get_mut().unwrap().drain(..) {
            worker.abort();
        }
    }
}

impl HaLog {
    pub async fn start(manager: &Arc<IndexManager>, config: HaLogConfig) -> Result<Arc<Self>> {
        let mut indexes = BTreeMap::new();
        for (tenant, identity) in &config.identities {
            let path = manager.base_path.join(tenant).join(STATE_FILE);
            let journal = match std::fs::read(&path) {
                Ok(bytes) => Journal::load(&bytes)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if manager
                        .get_existing_oplog(tenant)?
                        .is_some_and(|o| o.current_seq() != 0)
                        || manager.tenant_durable_doc_count(tenant)? != 0
                    {
                        return Err(invalid("enable HA on an empty index or a restored HA tree"));
                    }
                    Journal {
                        format: 1,
                        identity: identity.clone(),
                        prefix: config.prefix.clone(),
                        cursor: Cursor::default(),
                        pending: None,
                        pending_wire: None,
                    }
                }
                Err(e) => return Err(e.into()),
            };
            if journal.format != 1
                || &journal.identity != identity
                || journal.prefix != config.prefix
            {
                return Err(invalid("local journal identity mismatch"));
            }
            if journal.cursor.slot > 0 {
                let bytes = config
                    .get(&log_key(identity, journal.cursor.slot))
                    .await?
                    .ok_or_else(|| invalid("confirmed local slot is missing remotely"))?;
                if sha256(&bytes) != journal.cursor.hash {
                    return Err(invalid("confirmed local slot has different bytes"));
                }
                let object: LogObject = serde_json::from_slice(&bytes)?;
                if object.slot != journal.cursor.slot
                    || object.tenant_id != *tenant
                    || object.index_identity != *identity
                    || object.entries.last().map(|e| e.seq) != Some(journal.cursor.source_seq)
                {
                    return Err(invalid(
                        "local cursor does not describe its confirmed object",
                    ));
                }
            }
            if let Some(pending) = &journal.pending {
                let (decoded, _) = LogObject::decode_stored_after(
                    journal.pending_wire.as_ref().unwrap().as_bytes(),
                    tenant,
                    identity,
                    &journal.cursor,
                )?;
                if !pending.same_batch_header(&decoded) {
                    return Err(invalid("pending wire header mismatch"));
                }
            }
            indexes.insert(
                tenant.clone(),
                Arc::new(IndexUpload {
                    confirmed: AtomicU64::new(journal.cursor.source_seq),
                    journal: Mutex::new(journal),
                    held: std::sync::Mutex::new(None),
                }),
            );
        }
        let log = Arc::new(Self {
            config,
            indexes,
            workers: std::sync::Mutex::new(Vec::new()),
        });
        for (tenant, upload) in &log.indexes {
            let weak = Arc::downgrade(manager);
            let config = log.config.clone();
            let upload = Arc::clone(upload);
            let tenant = tenant.clone();
            log.workers.lock().unwrap().push(tokio::spawn(async move {
                run_uploader(weak, config, tenant, upload).await;
            }));
        }
        Ok(log)
    }

    pub fn write_deadline(&self) -> tokio::time::Instant {
        DOCUMENT_DEADLINE
            .try_with(|deadline| *deadline)
            .unwrap_or_else(|_| tokio::time::Instant::now() + self.config.ack_timeout)
    }

    pub async fn document_request<F: std::future::Future>(&self, future: F) -> Result<F::Output> {
        let deadline = tokio::time::Instant::now() + self.config.ack_timeout;
        DOCUMENT_DEADLINE
            .scope(deadline, tokio::time::timeout_at(deadline, future))
            .await
            .map_err(|_| FlapjackError::WriteAckTimeout)
    }

    pub fn admit(&self, tenant: &str) -> Result<()> {
        if let Some(upload) = self.indexes.get(tenant) {
            if upload.held.lock().unwrap().is_none() {
                return Ok(());
            }
        }
        Err(FlapjackError::WriteAckTimeout)
    }

    /// The task identity and its complete committed rows, rather than a high
    /// watermark alone, establish exactly which operation the caller awaits.
    pub async fn confirm_task(&self, manager: &IndexManager, task_id: &str) -> Result<()> {
        let task = manager.get_task(task_id)?;
        let tenant = self
            .indexes
            .keys()
            .filter(|t| task_id.starts_with(&format!("task_{t}_")))
            .max_by_key(|t| t.len())
            .ok_or_else(|| invalid("task has no configured index"))?;
        let upload = &self.indexes[tenant];
        if task.status != crate::types::TaskStatus::Succeeded || task.rejected_count != 0 {
            return Err(FlapjackError::WriteAckTimeout);
        }
        let sequences = task
            .committed_oplog_seqs
            .as_ref()
            .ok_or_else(|| invalid("task has no committed row certificate"))?;
        if sequences.len() != task.received_documents
            || sequences.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(invalid("exact committed task rows are missing"));
        }
        let through = sequences.last().copied().unwrap_or(0);
        loop {
            self.admit(tenant)?;
            if upload.confirmed.load(Ordering::Acquire) >= through {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Caller holds TenantQuiesce throughout this call AND byte export.
    pub async fn checkpoint(&self, manager: &IndexManager, tenant: &str) -> Result<SnapshotNote> {
        self.admit(tenant)?;
        let upload = &self.indexes[tenant];
        let target = manager
            .get_existing_oplog(tenant)?
            .map(|o| o.committed_seq())
            .transpose()?
            .flatten()
            .unwrap_or(0);
        let wait = async {
            loop {
                self.admit(tenant)?;
                if upload.confirmed.load(Ordering::Acquire) == target {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let journal = upload.journal.lock().await;
            if journal.cursor.source_seq != target || journal.pending.is_some() {
                return Err(invalid("snapshot checkpoint did not settle exactly"));
            }
            let note = SnapshotNote {
                format: 1,
                tenant_id: tenant.into(),
                index_identity: journal.identity.clone(),
                cursor: journal.cursor.clone(),
                floor: 0,
                snapshot_key: String::new(),
                snapshot_sha256: String::new(),
            };
            atomic_write(
                &manager.base_path.join(tenant).join(SNAPSHOT_FILE),
                &serde_json::to_vec(&note)?,
            )?;
            Ok(note)
        };
        tokio::time::timeout(self.config.snapshot_timeout, wait)
            .await
            .map_err(|_| FlapjackError::WriteAckTimeout)?
    }
}

impl IndexManager {
    pub fn ha_log(&self) -> Option<&Arc<HaLog>> {
        self.ha_log.get()
    }

    pub async fn enable_ha_log(self: &Arc<Self>, config: HaLogConfig) -> Result<()> {
        let log = HaLog::start(self, config).await?;
        self.ha_log
            .set(log)
            .map_err(|_| invalid("HA log already initialized"))
    }

    /// Must be called while the snapshot producer holds TenantQuiesce.
    pub async fn checkpoint_ha_snapshot(&self, tenant: &str) -> Result<()> {
        if let Some(log) = self.ha_log.get() {
            log.checkpoint(self, tenant).await?;
        }
        Ok(())
    }
}

async fn run_uploader(
    manager: Weak<IndexManager>,
    config: HaLogConfig,
    tenant: String,
    upload: Arc<IndexUpload>,
) {
    let mut delay = Duration::from_millis(10);
    loop {
        tokio::time::sleep(delay).await;
        let Some(manager) = manager.upgrade() else {
            return;
        };
        if !manager.base_path.join(&tenant).exists() {
            continue;
        }
        match upload_once(&manager, &config, &tenant, &upload).await {
            Ok(pending) => delay = Duration::from_millis(if pending { 100 } else { 10 }),
            Err(error) => {
                tracing::error!(tenant, %error, "HA uploader held; no further writes can be acknowledged");
                *upload.held.lock().unwrap() = Some(error.to_string());
                return;
            }
        }
    }
}

async fn upload_once(
    manager: &IndexManager,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
) -> Result<bool> {
    let mut journal = upload.journal.lock().await;
    let state_path: PathBuf = manager.base_path.join(tenant).join(STATE_FILE);
    if journal.pending.is_none() {
        let Some(oplog) = manager.get_existing_oplog(tenant)? else {
            return Ok(false);
        };
        // Idle indexes must not rescan the growing, unretired log on every tick.
        let committed = oplog.committed_seq()?.unwrap_or(0).min(oplog.current_seq());
        if committed == journal.cursor.source_seq {
            return Ok(false);
        }
        let entries = oplog.read_committed_bounded(journal.cursor.source_seq, MAX_ENTRIES_BYTES)?;
        if entries.is_empty() {
            return Err(invalid("committed HA suffix is missing"));
        }
        let object = LogObject::new(config, tenant, &journal.identity, &journal.cursor, entries)?;
        object.validate_after(tenant, &journal.identity, &journal.cursor)?;
        journal.pending_wire = Some(serde_json::to_string(&object)?);
        journal.pending = Some(object);
        // Includes slot, batch id, digest AND exact immutable bytes. If this fails,
        // the worker is held and absolutely no network PUT is attempted.
        journal.save(&state_path)?;
        #[cfg(any(test, feature = "fault-injection"))]
        if std::env::var("FLAPJACK_HA_TEST_PAUSE_AFTER_JOURNAL_SYNC").as_deref() == Ok(tenant) {
            tracing::warn!(tenant, "HA journal synced; test pause before upload");
            std::future::pending::<()>().await;
        }
        let object = journal.pending.as_ref().unwrap();
        let bytes = journal.pending_wire.as_ref().unwrap().as_bytes();
        let key = log_key(&journal.identity, object.slot);
        match config.create(&key, bytes).await {
            Ok(()) => {
                let (_, cursor) = LogObject::decode_stored_after(
                    bytes,
                    tenant,
                    &journal.identity,
                    &journal.cursor,
                )?;
                confirm_journal(&mut journal, cursor, &state_path, upload)?;
                return Ok(false);
            }
            Err(error) => {
                tracing::warn!(tenant, %error, "HA upload uncertain; settling recorded slot")
            }
        }
    }
    let pending = journal.pending.as_ref().unwrap();
    let identical_bytes = journal
        .pending_wire
        .as_ref()
        .ok_or_else(|| invalid("pending batch has no immutable bytes"))?
        .as_bytes();
    let key = log_key(&journal.identity, pending.slot);
    let bytes = match config.get(&key).await {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            // Only an authoritative 404 permits a re-send. The persisted batch
            // and slot never change. Sync again before each explicit attempt.
            journal.save(&state_path)?;
            let _ = config.create(&key, identical_bytes).await;
            // A success, 412 or uncertain reply all transfer back to GET.
            match config.get(&key).await {
                Ok(Some(bytes)) => bytes,
                Ok(None) | Err(_) => return Ok(true),
            }
        }
        // Forbidden, timeout and transport errors do not establish absence.
        Err(_) => return Ok(true),
    };
    if bytes != identical_bytes {
        return Err(invalid(
            "slot occupied by takeover or different batch; stopping",
        ));
    }
    let (decoded, cursor) =
        LogObject::decode_stored_after(&bytes, tenant, &journal.identity, &journal.cursor)?;
    if !pending.same_batch_header(&decoded) {
        return Err(invalid("confirmed batch header mismatch"));
    }
    confirm_journal(&mut journal, cursor, &state_path, upload)?;
    Ok(false)
}

fn confirm_journal(
    journal: &mut Journal,
    cursor: Cursor,
    state_path: &Path,
    upload: &IndexUpload,
) -> Result<()> {
    journal.cursor = cursor;
    journal.pending = None;
    journal.pending_wire = None;
    journal.save(state_path)?;
    upload
        .confirmed
        .store(journal.cursor.source_seq, Ordering::Release);
    Ok(())
}

pub fn sha256_file(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut file = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(hex::encode(digest.finalize()))
}

fn upload_chunks(bytes: Vec<u8>) -> impl futures::Stream<Item = std::io::Result<Vec<u8>>> {
    futures::stream::unfold((bytes, 0usize), |(bytes, offset)| async move {
        if offset == bytes.len() {
            None
        } else {
            let end = (offset + 64 * 1024).min(bytes.len());
            Some((Ok(bytes[offset..end].to_vec()), (bytes, end)))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Document, TaskInfo, TaskStatus};
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    #[serial_test::serial]
    async fn revision_flag_on_task_aliases_share_one_certificate() {
        let _credentials = Credentials::local();
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let task = manager
            .add_documents_durable(
                "docs",
                vec![Document::from_json(&serde_json::json!({"objectID":"one"})).unwrap()],
            )
            .await
            .unwrap();
        let uuid = manager.get_task(&task.id).unwrap();
        let numeric = manager.get_task(&task.numeric_id.to_string()).unwrap();
        assert!(Arc::ptr_eq(
            uuid.committed_oplog_seqs.as_ref().unwrap(),
            numeric.committed_oplog_seqs.as_ref().unwrap()
        ));
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn revision_flag_off_does_not_record_task_sequences() {
        let old = std::env::var_os("FLAPJACK_HA_S3_LOG");
        std::env::remove_var("FLAPJACK_HA_S3_LOG");
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let task = manager
            .add_documents_durable(
                "docs",
                vec![Document::from_json(&serde_json::json!({"objectID":"one"})).unwrap()],
            )
            .await
            .unwrap();
        let uuid = manager.get_task(&task.id).unwrap();
        let numeric = manager.get_task(&task.numeric_id.to_string()).unwrap();
        if let Some(value) = old {
            std::env::set_var("FLAPJACK_HA_S3_LOG", value);
        }
        manager.graceful_shutdown().await;
        assert!(uuid.committed_oplog_seqs.is_none());
        assert!(numeric.committed_oplog_seqs.is_none());
    }

    #[tokio::test]
    async fn revision_snapshot_refuses_single_put_above_five_gb() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("oversized");
        std::fs::File::create(&file)
            .unwrap()
            .set_len(5_000_000_001)
            .unwrap();
        let error = config("http://127.0.0.1:1")
            .create_file("snapshots/id/large.tar.gz", &file)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("5 GB"), "{error}");
        assert!(error.api_message().contains("5 GB"));
    }

    fn config(endpoint: &str) -> HaLogConfig {
        HaLogConfig {
            prefix: String::new(),
            s3: S3Config {
                bucket_name: "test".into(),
                region: "us-east-1".into(),
                endpoint: Some(endpoint.into()),
            },
            identities: BTreeMap::from([("docs".into(), "unique-docs".into())]),
            ack_timeout: Duration::from_millis(100),
            io_timeout: Duration::from_millis(50),
            snapshot_timeout: Duration::from_secs(2),
            pool: Arc::new(std::sync::OnceLock::new()),
            writer_id: "test-writer".into(),
        }
    }

    struct Credentials(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Credentials {
        fn local() -> Self {
            Self(
                [
                    ("AWS_ACCESS_KEY_ID", "local-test"),
                    ("AWS_SECRET_ACCESS_KEY", "local-test"),
                    ("FLAPJACK_OPLOG_RETENTION", "100000"),
                    ("FLAPJACK_HA_S3_LOG", "1"),
                ]
                .into_iter()
                .map(|(name, value)| {
                    let old = std::env::var_os(name);
                    std::env::set_var(name, value);
                    (name, old)
                })
                .collect(),
            )
        }
    }
    impl Drop for Credentials {
        fn drop(&mut self) {
            for (name, previous) in &self.0 {
                match previous {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    #[test]
    fn log_validation_rejects_gaps_changed_effects_and_wrong_chain() {
        let cfg = config("http://127.0.0.1:1");
        let row = OpLogEntry {
            seq: 1,
            timestamp_ms: 10,
            node_id: "writer".into(),
            tenant_id: "docs".into(),
            op_type: "delete".into(),
            payload: serde_json::json!({"objectID": "a"}),
        };
        let object =
            LogObject::new(&cfg, "docs", "unique-docs", &Cursor::default(), vec![row]).unwrap();
        assert_eq!(
            object
                .validate_after("docs", "unique-docs", &Cursor::default())
                .unwrap()
                .source_seq,
            1
        );
        let mut bad = object.clone();
        bad.entries[0].payload["objectID"] = "changed".into();
        assert!(bad
            .validate_after("docs", "unique-docs", &Cursor::default())
            .is_err());
        let mut bad = object.clone();
        bad.previous_hash = "foreign".into();
        assert!(bad
            .validate_after("docs", "unique-docs", &Cursor::default())
            .is_err());
        assert!(object
            .validate_after(
                "docs",
                "unique-docs",
                &Cursor {
                    source_seq: 1,
                    ..Cursor::default()
                }
            )
            .is_err());
        assert!(object
            .validate_after("other", "unique-docs", &Cursor::default())
            .is_err());
    }

    #[test]
    fn checkpoint_sidecars_are_preserved_by_snapshot_publication() {
        use crate::index::manager::publication::{
            classify_tenant_relative_path, ArtifactDisposition, TantivyManagedInventory,
        };
        let inventory = TantivyManagedInventory::new(Vec::<PathBuf>::new()).unwrap();
        for name in [STATE_FILE, SNAPSHOT_FILE] {
            assert_eq!(
                classify_tenant_relative_path(Path::new(name), &inventory).unwrap(),
                ArtifactDisposition::Preserve
            );
        }
        assert!(classify_tenant_relative_path(Path::new("ha-unknown.json"), &inventory).is_err());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn admission_only_and_fabricated_task_success_cannot_be_acknowledged() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant("docs").unwrap();
        manager.enable_ha_log(config(&server.uri())).await.unwrap();
        let mut task = TaskInfo::new("task_docs_waiting".into(), 1, 1);
        manager.insert_task_for_test(task.clone());
        assert!(matches!(
            manager.wait_for_write_durable(&task.id).await,
            Err(FlapjackError::WriteAckTimeout)
        ));
        task.status = TaskStatus::Succeeded;
        manager.insert_task_for_test(task.clone());
        assert!(manager.wait_for_write_durable(&task.id).await.is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_journal_persistence_prevents_every_put() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant("docs").unwrap();
        manager.enable_ha_log(config(&server.uri())).await.unwrap();
        std::fs::create_dir(tmp.path().join("docs").join(STATE_FILE)).unwrap();
        let doc =
            Document::from_json(&serde_json::json!({"objectID": "a", "title": "durable"})).unwrap();
        assert!(manager
            .add_documents_durable("docs", vec![doc])
            .await
            .is_err());
        assert!(server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method.as_str() != "PUT"));
        manager.graceful_shutdown().await;
    }

    fn pending_upload(config: &HaLogConfig) -> IndexUpload {
        let entry = OpLogEntry {
            seq: 1,
            timestamp_ms: 1,
            node_id: "writer".into(),
            tenant_id: "docs".into(),
            op_type: "delete".into(),
            payload: serde_json::json!({"objectID": "deleted"}),
        };
        let cursor = Cursor::default();
        let object = LogObject::new(config, "docs", "unique-docs", &cursor, vec![entry]).unwrap();
        IndexUpload {
            journal: Mutex::new(Journal {
                format: 1,
                identity: "unique-docs".into(),
                prefix: config.prefix.clone(),
                pending_wire: Some(serde_json::to_string(&object).unwrap()),
                pending: Some(object),
                cursor,
            }),
            confirmed: AtomicU64::new(0),
            held: std::sync::Mutex::new(None),
        }
    }

    #[test]
    fn prefix_validation_cannot_escape_namespace() {
        for prefix in ["", "runs/one-2026", "runs/safe.name"] {
            assert!(validate_prefix(prefix).is_ok());
        }
        for prefix in [
            "/root",
            "root/",
            "a//b",
            "a/../b",
            "a/./b",
            "a\\b",
            "a?prefix=x",
        ] {
            assert!(validate_prefix(prefix).is_err());
        }
    }

    #[tokio::test]
    async fn legacy_journal_retains_raw_wire_bytes_across_repeated_reopens() {
        #[derive(Serialize)]
        struct Legacy<'a> {
            format: u32,
            identity: &'a str,
            cursor: &'a Cursor,
            pending: &'a serde_json::value::RawValue,
        }
        let cfg = config("http://127.0.0.1:1");
        let upload = pending_upload(&cfg);
        let mut pending = upload.journal.lock().await.pending.clone().unwrap();
        let edge: serde_json::Value = serde_json::from_str("0.84551240822557006").unwrap();
        pending.entries[0].payload["extra"] = serde_json::json!({"float": edge, "text": "雪\n"});
        pending.digest = sha256(&serde_json::to_vec(&pending.entries).unwrap());
        // Deliberate wire spelling differs from reconstructed compact JSON.
        let wire = serde_json::to_string(&pending)
            .unwrap()
            .replacen('{', "{\n ", 1);
        let raw = serde_json::value::RawValue::from_string(wire.clone()).unwrap();
        let bytes = serde_json::to_vec(&Legacy {
            format: 1,
            identity: "unique-docs",
            cursor: &Cursor::default(),
            pending: &raw,
        })
        .unwrap();
        let journal = Journal::load(&bytes).unwrap();
        assert_eq!(journal.pending_wire.as_deref(), Some(wire.as_str()));
        let reopened = Journal::load(&serde_json::to_vec(&journal).unwrap()).unwrap();
        assert_eq!(reopened.pending_wire.as_deref(), Some(wire.as_str()));
        let (_, cursor) = LogObject::decode_stored_after(
            reopened.pending_wire.as_ref().unwrap().as_bytes(),
            "docs",
            "unique-docs",
            &Cursor::default(),
        )
        .unwrap();
        assert_eq!(cursor.hash, sha256(wire.as_bytes()));
        assert_eq!(cursor.source_seq, 1);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn missing_slot_resends_exact_bytes_then_reads_before_confirmation() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        let mut cfg = config(&server.uri());
        cfg.prefix = "test-prefix".into();
        let upload = pending_upload(&cfg);
        let expected =
            serde_json::to_vec(upload.journal.lock().await.pending.as_ref().unwrap()).unwrap();
        let stored = Arc::new(std::sync::Mutex::new(None::<Vec<u8>>));
        let reads = Arc::clone(&stored);
        Mock::given(method("GET"))
            .respond_with(
                move |_: &wiremock::Request| match reads.lock().unwrap().as_ref() {
                    Some(bytes) => ResponseTemplate::new(200).set_body_bytes(bytes.clone()),
                    None => ResponseTemplate::new(404),
                },
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(move |request: &wiremock::Request| {
                *stored.lock().unwrap() = Some(request.body.clone());
                ResponseTemplate::new(200)
            })
            .mount(&server)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant("docs").unwrap();
        upload
            .journal
            .lock()
            .await
            .save(&tmp.path().join("docs").join(STATE_FILE))
            .unwrap();
        assert!(!upload_once(&manager, &cfg, "docs", &upload).await.unwrap());
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .map(|r| r.method.as_str())
                .collect::<Vec<_>>(),
            ["GET", "PUT", "GET"]
        );
        assert!(requests
            .iter()
            .all(|r| r.url.path() == "/test/test-prefix/log/unique-docs/00000000000000000001"));
        assert_eq!(requests[1].body, expected);
        assert_eq!(requests[1].headers.get("if-none-match").unwrap(), "*");
        assert_eq!(upload.confirmed.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn unreadable_slot_never_authorizes_a_put() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let cfg = config(&server.uri());
        let upload = pending_upload(&cfg);
        let tmp = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant("docs").unwrap();
        assert!(upload_once(&manager, &cfg, "docs", &upload).await.unwrap());
        assert!(server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method.as_str() == "GET"));
        assert_eq!(upload.confirmed.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn restart_cannot_move_pending_batch_to_another_prefix() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        let mut cfg = config(&server.uri());
        let upload = pending_upload(&cfg);
        let tmp = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant("docs").unwrap();
        upload
            .journal
            .lock()
            .await
            .save(&tmp.path().join("docs").join(STATE_FILE))
            .unwrap();
        cfg.prefix = "another-prefix".into();
        assert!(HaLog::start(&manager, cfg).await.is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn resend_412_settles_own_batch_and_holds_any_other_record() {
        let _credentials = Credentials::local();
        for own in [true, false] {
            let server = MockServer::start().await;
            let cfg = config(&server.uri());
            let upload = pending_upload(&cfg);
            let body = if own {
                serde_json::to_vec(upload.journal.lock().await.pending.as_ref().unwrap()).unwrap()
            } else {
                br#"{"record_type":"takeover","promotion_number":1}"#.to_vec()
            };
            let attempted = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let read_attempted = Arc::clone(&attempted);
            Mock::given(method("GET"))
                .respond_with(move |_: &wiremock::Request| {
                    if read_attempted.load(Ordering::Acquire) {
                        ResponseTemplate::new(200).set_body_bytes(body.clone())
                    } else {
                        ResponseTemplate::new(404)
                    }
                })
                .mount(&server)
                .await;
            Mock::given(method("PUT"))
                .respond_with(move |_: &wiremock::Request| {
                    attempted.store(true, Ordering::Release);
                    ResponseTemplate::new(412)
                })
                .mount(&server)
                .await;
            let tmp = tempfile::tempdir().unwrap();
            let manager = IndexManager::new(tmp.path());
            manager.create_tenant("docs").unwrap();
            let result = upload_once(&manager, &cfg, "docs", &upload).await;
            if own {
                assert!(!result.unwrap());
                assert_eq!(upload.confirmed.load(Ordering::Acquire), 1);
            } else {
                assert!(result.is_err());
                assert_eq!(upload.confirmed.load(Ordering::Acquire), 0);
            }
            assert_eq!(server.received_requests().await.unwrap().len(), 3);
        }
    }
    #[tokio::test]
    #[serial_test::serial]
    async fn review_clean_create_confirms_without_get() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant("docs").unwrap();
        let doc =
            Document::from_json(&serde_json::json!({"objectID":"one", "marker":"clean"})).unwrap();
        manager
            .add_documents_durable("docs", vec![doc])
            .await
            .unwrap();
        let cfg = config(&server.uri());
        let upload = pending_upload(&cfg);
        {
            let mut journal = upload.journal.lock().await;
            journal.pending = None;
            journal.pending_wire = None;
        }
        assert!(!upload_once(&manager, &cfg, "docs", &upload).await.unwrap());
        assert_eq!(upload.confirmed.load(Ordering::Acquire), 1);
        assert_eq!(
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.method.as_str() == "GET")
                .count(),
            0
        );
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn review_large_conditional_transfer_preserves_bytes_and_headers() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        let bytes = vec![7; 17 * 1024 * 1024];
        Mock::given(method("PUT"))
            .and(wiremock::matchers::header("if-none-match", "*"))
            .and(wiremock::matchers::header(
                "content-length",
                bytes.len().to_string(),
            ))
            .and(wiremock::matchers::header(
                "content-type",
                "application/gzip",
            ))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let mut cfg = config(&server.uri());
        cfg.snapshot_timeout = Duration::from_secs(10);
        cfg.create("snapshots/id/large.tar.gz", &bytes)
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].body, bytes);
    }

    #[tokio::test]
    async fn review_large_transfer_body_uses_bounded_chunks() {
        use futures::StreamExt;
        let bytes = vec![7; 2 * 64 * 1024 + 17];
        let chunks: Vec<_> = Box::pin(upload_chunks(bytes.clone())).collect().await;
        let chunks: Vec<Vec<u8>> = chunks.into_iter().map(|v| v.unwrap()).collect();
        assert_eq!(
            chunks.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![65536, 65536, 17]
        );
        assert_eq!(chunks.concat(), bytes);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn review_snapshot_transfer_outlives_short_log_deadline() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(120))
                    .set_body_bytes(b"snapshot"),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(120)))
            .mount(&server)
            .await;
        let cfg = config(&server.uri());
        assert_eq!(
            cfg.get("snapshots/id/archive.tar.gz")
                .await
                .unwrap()
                .unwrap(),
            b"snapshot"
        );
        cfg.create("snapshots/id/archive.tar.gz", b"snapshot")
            .await
            .unwrap();
        assert!(cfg.get("log/id/1").await.is_err());
        assert!(cfg.create("log/id/1", b"log").await.is_err());
    }

    #[tokio::test]
    async fn review_journal_stores_pending_payload_once() {
        let cfg = config("http://127.0.0.1:1");
        let upload = pending_upload(&cfg);
        let bytes = serde_json::to_string(&*upload.journal.lock().await).unwrap();
        assert_eq!(bytes.matches("deleted").count(), 1);
    }

    #[test]
    #[serial_test::serial]
    fn review_document_ack_default_is_ten_seconds() {
        let old = std::env::var_os("FLAPJACK_HA_S3_LOG");
        let identities = std::env::var_os("FLAPJACK_HA_INDEX_IDENTITIES");
        let bucket = std::env::var_os("FLAPJACK_S3_BUCKET");
        let timeout = std::env::var_os("FLAPJACK_HA_ACK_TIMEOUT_MS");
        std::env::set_var("FLAPJACK_HA_S3_LOG", "1");
        std::env::set_var("FLAPJACK_HA_INDEX_IDENTITIES", r#"{"docs":"id"}"#);
        std::env::set_var("FLAPJACK_S3_BUCKET", "local-test");
        std::env::remove_var("FLAPJACK_HA_ACK_TIMEOUT_MS");
        let actual = HaLogConfig::from_env().unwrap().unwrap().ack_timeout;
        for (key, previous) in [
            ("FLAPJACK_HA_S3_LOG", old),
            ("FLAPJACK_HA_INDEX_IDENTITIES", identities),
            ("FLAPJACK_S3_BUCKET", bucket),
            ("FLAPJACK_HA_ACK_TIMEOUT_MS", timeout),
        ] {
            if let Some(value) = previous {
                std::env::set_var(key, value);
            } else {
                std::env::remove_var(key);
            }
        }
        assert_eq!(actual, Duration::from_secs(10));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn review_upload_reads_one_segment_after_four_thousand_rows() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        let stored = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let put = stored.clone();
        Mock::given(method("PUT"))
            .respond_with(move |r: &wiremock::Request| {
                *put.lock().unwrap() = r.body.clone();
                ResponseTemplate::new(200)
            })
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(move |_: &wiremock::Request| {
                ResponseTemplate::new(200).set_body_bytes(stored.lock().unwrap().clone())
            })
            .mount(&server)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant("docs").unwrap();
        for segment in 0..4 {
            let docs = (0..1000)
                .map(|n| {
                    Document::from_json(&serde_json::json!({"objectID":format!("{segment}-{n}")}))
                        .unwrap()
                })
                .collect();
            manager.add_documents_durable("docs", docs).await.unwrap();
            manager
                .get_oplog("docs")
                .unwrap()
                .rotate_segment_for_test()
                .unwrap();
        }
        let cfg = config(&server.uri());
        let upload = Arc::new(pending_upload(&cfg));
        {
            let mut journal = upload.journal.lock().await;
            journal.pending = None;
            journal.pending_wire = None;
        }
        assert!(!upload_once(&manager, &cfg, "docs", &upload).await.unwrap());
        let task = manager
            .add_documents_durable(
                "docs",
                vec![Document::from_json(&serde_json::json!({"objectID":"last"})).unwrap()],
            )
            .await
            .unwrap();
        let oplog = manager.get_oplog("docs").unwrap();
        oplog.take_read_segments();
        assert!(!upload_once(&manager, &cfg, "docs", &upload).await.unwrap());
        assert!(
            oplog.take_read_segments() <= 1,
            "upload parsed old segments"
        );
        let log = HaLog {
            config: cfg,
            indexes: BTreeMap::from([("docs".into(), upload)]),
            workers: std::sync::Mutex::new(Vec::new()),
        };
        log.confirm_task(&manager, &task.id).await.unwrap();
        assert_eq!(
            oplog.take_read_segments(),
            0,
            "task confirmation scanned history after uploader passed task"
        );
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn review_upload_caps_entries_and_sends_backlog_in_consecutive_slots() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        let stored = Arc::new(std::sync::Mutex::new(Vec::new()));
        let put = stored.clone();
        Mock::given(method("PUT"))
            .respond_with(move |r: &wiremock::Request| {
                *put.lock().unwrap() = r.body.clone();
                ResponseTemplate::new(200)
            })
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(move |_: &wiremock::Request| {
                ResponseTemplate::new(200).set_body_bytes(stored.lock().unwrap().clone())
            })
            .mount(&server)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant("docs").unwrap();
        let docs = (0..420)
            .map(|n| {
                Document::from_json(&serde_json::json!({
            "objectID":format!("cap-{n}"),"padding":"x ".repeat(10000)}))
                .unwrap()
            })
            .collect();
        let task = manager.add_documents_durable("docs", docs).await.unwrap();
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(5);
        let upload = Arc::new(pending_upload(&cfg));
        {
            let mut journal = upload.journal.lock().await;
            journal.pending = None;
            journal.pending_wire = None;
        }
        assert!(!upload_once(&manager, &cfg, "docs", &upload).await.unwrap());
        let first: LogObject = serde_json::from_slice(&stored_for_test(&server).await).unwrap();
        assert!(serde_json::to_vec(&first.entries).unwrap().len() <= 8 * 1024 * 1024);
        assert!(first.entries.len() < 420);
        let log = HaLog {
            config: cfg.clone(),
            indexes: BTreeMap::from([("docs".into(), upload.clone())]),
            workers: std::sync::Mutex::new(Vec::new()),
        };
        assert!(
            tokio::time::timeout(
                Duration::from_millis(20),
                log.confirm_task(&manager, &task.id)
            )
            .await
            .is_err(),
            "a task spanning objects confirmed before its last row"
        );
        assert!(!upload_once(&manager, &cfg, "docs", &upload).await.unwrap());
        let second: LogObject = serde_json::from_slice(&stored_for_test(&server).await).unwrap();
        assert_eq!(second.slot, first.slot + 1);
        assert_eq!(second.entries[0].seq, first.entries.last().unwrap().seq + 1);
        assert_eq!(second.entries.last().unwrap().seq, 420);
        log.confirm_task(&manager, &task.id).await.unwrap();
        manager.graceful_shutdown().await;
    }
    async fn stored_for_test(server: &MockServer) -> Vec<u8> {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .rev()
            .find(|r| r.method.as_str() == "PUT")
            .unwrap()
            .body
    }
    #[tokio::test]
    #[serial_test::serial]
    async fn review_pool_reads_rotated_credentials_file_on_next_request() {
        let _credentials = Credentials::local();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("credentials");
        let keys = [
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_SECURITY_TOKEN",
            "AWS_PROFILE",
            "AWS_DEFAULT_PROFILE",
            "AWS_SHARED_CREDENTIALS_FILE",
            "AWS_EC2_METADATA_DISABLED",
        ];
        let _restore = Credentials(
            keys.into_iter()
                .map(|key| (key, std::env::var_os(key)))
                .collect(),
        );
        for key in keys {
            std::env::remove_var(key);
        }
        std::env::set_var("AWS_SHARED_CREDENTIALS_FILE", &path);
        std::env::set_var("AWS_EC2_METADATA_DISABLED", "true");
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let cfg = config(&server.uri());
        for key in ["local-old", "local-new"] {
            std::fs::write(
                &path,
                format!("[default]\naws_access_key_id={key}\naws_secret_access_key=local-test\n"),
            )
            .unwrap();
            cfg.create("log/id/1", b"body").await.unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        for (request, key) in requests.iter().zip(["local-old", "local-new"]) {
            assert!(request
                .headers
                .get("authorization")
                .unwrap()
                .to_str()
                .unwrap()
                .contains(&format!("Credential={key}/")));
        }
        assert_eq!(
            cfg.bucket().unwrap().request_timeout(),
            Some(cfg.snapshot_timeout)
        );
    }

    #[tokio::test]
    async fn review_replay_ignores_versions_and_preserves_each_row() {
        let tmp = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant("docs").unwrap();
        let entries: Vec<_> = [
            (100, "upsert", "first"),
            (1, "delete", ""),
            (0, "upsert", "last"),
        ]
        .into_iter()
        .enumerate()
        .map(|(number, (timestamp, op, marker))| OpLogEntry {
            seq: number as u64 + 1,
            timestamp_ms: timestamp,
            node_id: "writer".into(),
            tenant_id: "docs".into(),
            op_type: op.into(),
            payload: if op == "upsert" {
                serde_json::json!({"body":{"_id":"same","marker":marker}})
            } else {
                serde_json::json!({"objectID":"same"})
            },
        })
        .collect();
        manager.replay_ha_entries("docs", &entries).await.unwrap();
        assert_eq!(
            manager
                .get_document("docs", "same")
                .unwrap()
                .unwrap()
                .to_json()["marker"],
            "last"
        );
        assert_eq!(
            manager.get_oplog("docs").unwrap().committed_seq().unwrap(),
            Some(3)
        );
        manager.graceful_shutdown().await;
    }

    #[test]
    fn review_bounded_reader_always_sends_one_oversized_row() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("docs");
        let oplog =
            crate::index::oplog::OpLog::open(&path.join("oplog"), "docs", "writer").unwrap();
        oplog
            .append_batch(&[(
                "delete".into(),
                serde_json::json!({"objectID":"one","padding":"x".repeat(1024)}),
            )])
            .unwrap();
        crate::index::oplog::write_committed_seq(&path, 1).unwrap();
        assert_eq!(oplog.read_committed_bounded(0, 16).unwrap().len(), 1);
    }
}
