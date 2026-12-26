//! Opt-in ordered document log, snapshots, followers and fenced promotions.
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

pub(crate) mod ack_timeout_facts;
mod end_check;
mod fencing;
mod local_trim;
pub mod metadata;
mod multipart;
#[cfg(test)]
mod probe_store_barrier;
mod promotion;
mod read_frontier;
#[cfg(test)]
mod read_frontier_tail_tests;
#[cfg(test)]
mod read_frontier_tests;
mod rebuild;
pub use read_frontier::{ReadFrontierProof, TaskReadFrontier, WriterReadProof};
mod registry;
pub mod replace_commit;
pub mod replace_job;
pub mod replace_stage;
mod replay;
pub mod replica_views;
mod retirement;
mod roles;
mod runtime;
pub use retirement::{begin_snapshot_upload, finish_snapshot_upload, HaSnapshotLifetime};
#[cfg(test)]
#[path = "ha_log/native_phase_test_gate.rs"]
mod native_phase_test_gate;
#[cfg(test)]
#[path = "ha_log/partial_update_tests.rs"]
mod partial_update_tests;
mod pipeline;
#[cfg(test)]
#[path = "ha_log/pipeline_tests.rs"]
mod pipeline_tests;
#[cfg(test)]
#[path = "ha_log/poison_record_tests.rs"]
mod poison_record_tests;
#[cfg(test)]
#[path = "ha_log/segment_retraction_tests.rs"]
mod segment_retraction_tests;
mod snapshot_capture;
#[cfg(test)]
#[path = "ha_log/uploader_wake_tests.rs"]
mod uploader_wake_tests;
#[cfg(all(test, feature = "vector-search"))]
#[path = "ha_log/vector_compensation_tests.rs"]
mod vector_compensation_tests;
pub(crate) use pipeline::pipeline_from_env;
pub(crate) use pipeline::validate_user_provided_embedders;
pub use pipeline::validate_user_provided_settings;
mod snapshot_policy;
pub use snapshot_capture::{SnapshotCapture, SnapshotMetrics};
pub mod task_numbers;
mod traffic;
mod transport;
#[cfg(test)]
#[path = "ha_log/transport_tests.rs"]
mod transport_tests;
pub use rebuild::{finish_rebuild, quarantine_marked_indexes, StartupRebuildWatch};
pub use registry::{HaIndexContext, IndexRegistration, RegistrationOutcome};
pub use replay::ReplayGroup;
pub use roles::{Leadership, NextLogObject, Role};
pub use runtime::{HaIndexWorkGuard, RemovalOutcome};

pub const MAX_ENTRIES_BYTES: usize = 8 * 1024 * 1024;
tokio::task_local! { static DOCUMENT_DEADLINE: tokio::time::Instant; }
// Scope replay observations to the startup future, so other indexes' live
// pollers cannot contaminate a tenant's read count.
tokio::task_local! { static STARTUP_REPLAY_READS: std::cell::Cell<u64>; }

pub const STATE_FILE: &str = "ha-log-state.json";
pub const SNAPSHOT_FILE: &str = "ha-snapshot.json";

fn invalid(message: impl Into<String>) -> FlapjackError {
    FlapjackError::S3(format!("HA log: {}", message.into()))
}

fn storage_error(message: impl std::fmt::Display) -> FlapjackError {
    FlapjackError::HaStorageUnavailable(format!("HA log: {message}"))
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
    pipeline: bool,
    snapshot_policy: snapshot_policy::Policy,
    delete_by_query_max_matches: usize,
    pool: Arc<std::sync::OnceLock<s3::Bucket>>,
    pub poll_interval: Duration,
    traffic: Arc<traffic::Traffic>,
    startup_registry: Option<registry::Registry>,
    // Transient restore outcomes, consumed into the existing generation hold.
    // Never create a live tenant or a second durable hold owner for a refused image.
    startup_holds: BTreeMap<String, String>,
    attempt_root: Option<PathBuf>,
}

impl HaLogConfig {
    pub fn from_env() -> Result<Option<Self>> {
        match std::env::var("FLAPJACK_HA_S3_LOG").as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("") | Ok("0") => return Ok(None),
            Ok("1") => (),
            _ => return Err(invalid("FLAPJACK_HA_S3_LOG must be 0 or 1")),
        }
        retirement::upload_outcome_grace()?;
        crate::index::snapshot::validate_ha_encryption_config()?;
        let s3 = S3Config::from_env().ok_or_else(|| invalid("S3 configuration is required"))?;
        crate::index::s3::upload_encryption_headers()?;
        let prefix = std::env::var("FLAPJACK_HA_S3_PREFIX").unwrap_or_default();
        validate_prefix(&prefix)?;
        let identities: BTreeMap<String, String> = serde_json::from_str(
            &std::env::var("FLAPJACK_HA_INDEX_IDENTITIES").unwrap_or_else(|_| "{}".into()),
        )?;
        let mut seen = BTreeSet::new();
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
        let delete_by_query_max_matches = std::env::var("FLAPJACK_HA_DELETE_BY_QUERY_MAX_MATCHES")
            .map_or(Ok(100_000), |value| value.parse::<usize>())
            .map_err(|_| invalid("FLAPJACK_HA_DELETE_BY_QUERY_MAX_MATCHES must be positive"))?;
        if delete_by_query_max_matches == 0 || delete_by_query_max_matches > 100_000 {
            return Err(invalid(
                "FLAPJACK_HA_DELETE_BY_QUERY_MAX_MATCHES must be positive and at most 100000",
            ));
        }
        Ok(Some(Self {
            s3,
            prefix,
            identities,
            ack_timeout: duration("FLAPJACK_HA_ACK_TIMEOUT_MS", 10_000)?,
            io_timeout: duration("FLAPJACK_HA_IO_TIMEOUT_MS", 3_000)?,
            snapshot_timeout: duration("FLAPJACK_HA_SNAPSHOT_TIMEOUT_MS", 1_800_000)?,
            pipeline: pipeline_from_env()?,
            snapshot_policy: snapshot_policy::Policy::from_env()?,
            delete_by_query_max_matches,
            pool: Arc::new(std::sync::OnceLock::new()),
            poll_interval: duration("FLAPJACK_HA_POLL_INTERVAL_MS", 2_000)?,
            traffic: Arc::new(traffic::Traffic::default()),
            startup_registry: None,
            startup_holds: BTreeMap::new(),
            attempt_root: None,
        }))
    }

    fn bucket(&self) -> Result<s3::Bucket> {
        if self.pool.get().is_none() {
            // One transport pool for HA. Its long client timeout must not cut
            // snapshots off at the library's 60 s default; log I/O is bounded
            // separately below. Clones share sockets, never credential state.
            let bucket = s3::Bucket::new(
                &self.s3.bucket_name,
                self.s3.region().map_err(storage_error)?,
                s3::creds::Credentials::anonymous().map_err(storage_error)?,
            )
            .map_err(storage_error)?
            .with_request_timeout(self.snapshot_timeout)
            .map_err(storage_error)?;
            let bucket = if self.s3.endpoint.is_some() {
                bucket.with_path_style()
            } else {
                bucket
            };
            let _ = self.pool.set(*bucket);
        }
        let mut bucket = self.pool.get().unwrap().clone();
        bucket.set_credentials(s3::creds::Credentials::default().map_err(storage_error)?);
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
        use transport::AttemptError;
        let deadline = transport::deadline(self.transfer_timeout(key));
        let bucket = self.bucket()?;
        let scoped = self.scoped_key(key);
        transport::run("GET", transport::identity(self), deadline, true, || async {
            let request = ReqwestRequest::new(&bucket, &scoped, Command::GetObject)
                .await
                .map_err(AttemptError::Wire)?;
            self.traffic.get.fetch_add(1, Ordering::Relaxed);
            let _ = STARTUP_REPLAY_READS.try_with(|reads| {
                reads.set(reads.get().saturating_add(1));
            });
            let response = request.response().await.map_err(AttemptError::Wire)?;
            #[cfg(test)]
            probe_store_barrier::hold(self, key).await;
            let status = response.status().as_u16();
            if !matches!(status, 200 | 404) {
                let _ = self.measured_wire_body(response).await;
                return Err(AttemptError::Status(status));
            }
            let bytes = self.measured_wire_body(response).await.map_err(|error| {
                if status == 404 {
                    AttemptError::Terminal(storage_error(format!(
                        "GET body: {}",
                        traffic::request_error(error)
                    )))
                } else {
                    AttemptError::Wire(error)
                }
            })?;
            Ok((status == 200).then_some(bytes))
        })
        .await
    }

    pub async fn create(&self, key: &str, bytes: &[u8]) -> Result<()> {
        // This attempt's uncertainty outlives later same-slot settlement and
        // local folder removal. Cancellation must never erase the barrier.
        let barrier = self.begin_log_upload(key)?;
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
                    .map_err(|e: http::header::InvalidHeaderValue| storage_error(e.to_string()))?,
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
        .map_err(|e| storage_error(e.to_string()))?;
        let response = tokio::time::timeout(self.transfer_timeout(key), async {
            self.traffic.put.fetch_add(1, Ordering::Relaxed);
            self.traffic
                .attempted_send
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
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
            let _ = self.measured_wire_body(response).await?;
            Ok::<_, s3::error::S3Error>(status)
        })
        .await
        .map_err(|_| storage_error("PUT deadline"))?
        .map_err(|e| storage_error(format!("PUT: {e}")))?;
        if matches!(response.as_u16(), 200 | 412) {
            self.finish_log_upload(barrier.as_deref())?;
        }
        if response.as_u16() != 200 {
            return Err(if response == 412 {
                invalid("conditional PUT HTTP 412")
            } else {
                storage_error(format!("conditional PUT HTTP {response}"))
            });
        }
        Ok(())
    }

    pub fn snapshot_upload_mode(&self, size: u64) -> &'static str {
        if size > multipart::threshold() {
            "multipart"
        } else {
            "single"
        }
    }

    /// Stream a snapshot, conditionally completing multipart uploads above the
    /// single-request limit. Neither path buffers the complete snapshot.
    pub async fn create_file(&self, key: &str, path: &Path) -> Result<()> {
        let size = std::fs::metadata(path)?.len();
        if size > multipart::threshold() {
            return multipart::upload(self, key, path, size).await;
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
                .map_err(|e| storage_error(format!("file size: {e}")))?,
        );
        for (name, value) in crate::index::s3::upload_encryption_headers()? {
            headers.insert(
                http::header::HeaderName::from_static(name),
                value
                    .parse()
                    .map_err(|e| storage_error(format!("encryption header: {e}")))?,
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
            .map_err(|_| storage_error("file PUT signing failed"))?;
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
            self.traffic.put.fetch_add(1, Ordering::Relaxed);
            self.traffic
                .attempted_send
                .fetch_add(size, Ordering::Relaxed);
            let response = bucket
                .http_client()
                .put(url)
                .headers(headers)
                .body(reqwest::Body::wrap_stream(stream))
                .send()
                .await
                .map_err(|e| storage_error(format!("file PUT: {}", e.without_url())))?;
            let status = response.status();
            self.measured_body(response).await?;
            if status.as_u16() != 200 {
                return Err(if status == 412 {
                    invalid("conditional file PUT HTTP 412")
                } else {
                    storage_error(format!("conditional file PUT HTTP {status}"))
                });
            }
            Ok(())
        })
        .await
        .map_err(|_| storage_error("snapshot file PUT deadline"))?
    }

    pub async fn download_file(&self, key: &str, path: &Path) -> Result<u64> {
        self.download_file_inner(key, path, false)
            .await
            .map(|(bytes, _)| bytes)
    }

    /// Hash the exact downloaded chunks without rereading the local archive.
    pub async fn download_file_hashed(&self, key: &str, path: &Path) -> Result<(u64, String)> {
        let (bytes, digest) = self.download_file_inner(key, path, true).await?;
        Ok((
            bytes,
            digest.ok_or_else(|| invalid("snapshot digest missing"))?,
        ))
    }

    async fn download_file_inner(
        &self,
        key: &str,
        path: &Path,
        hash: bool,
    ) -> Result<(u64, Option<String>)> {
        use futures::StreamExt;
        use std::io::Write;
        use transport::AttemptError;
        let deadline = transport::deadline(self.snapshot_timeout);
        let bucket = self.bucket()?;
        let scoped_key = self.scoped_key(key);
        transport::run(
            "snapshot file GET",
            transport::identity(self),
            deadline,
            true,
            || async {
                let request = ReqwestRequest::new(&bucket, &scoped_key, Command::GetObject)
                    .await
                    .map_err(AttemptError::Wire)?;
                self.traffic.get.fetch_add(1, Ordering::Relaxed);
                let response = request.response().await.map_err(AttemptError::Wire)?;
                let status = response.status();
                if status.as_u16() != 200 {
                    let _ = self.measured_wire_body(response).await;
                    return Err(if status == 404 {
                        AttemptError::Terminal(FlapjackError::HaSnapshotReadUnavailable {
                            cause: crate::error::SnapshotReadFailure::MissingArchive,
                            message: format!("snapshot file GET HTTP {status}"),
                        })
                    } else {
                        AttemptError::Status(status.as_u16())
                    });
                }
                let local = |error: std::io::Error| AttemptError::Terminal(error.into());
                let mut stream = response.bytes_stream();
                // Every retry truncates the failed partial file and starts a fresh hash.
                let mut file = std::io::BufWriter::new(std::fs::File::create(path).map_err(local)?);
                let mut total = 0u64;
                let mut digest = hash.then(Sha256::new);
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(|error| {
                        AttemptError::Body(s3::error::S3Error::Reqwest(error.without_url()))
                    })?;
                    total += chunk.len() as u64;
                    self.traffic
                        .received
                        .fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    if let Some(digest) = digest.as_mut() {
                        digest.update(&chunk);
                    }
                    file.write_all(&chunk).map_err(local)?;
                }
                file.flush().map_err(local)?;
                file.get_ref().sync_all().map_err(local)?;
                Ok((total, digest.map(|digest| hex::encode(digest.finalize()))))
            },
        )
        .await
    }

    pub async fn snapshot_notes(&self, identity: &str) -> Result<Vec<String>> {
        Ok(self
            .list_keys(&format!("snapshots/{identity}/"))
            .await?
            .into_iter()
            .filter(|key| key.ends_with(".json"))
            .collect())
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
        tenant: &str,
        identity: &str,
        cursor: &Cursor,
        entries: Vec<OpLogEntry>,
        writer_id: &str,
        promotion_number: u64,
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
            promotion_number,
            writer_id: writer_id.into(),
            previous_hash: cursor.hash.clone(),
            entries,
        })
    }

    fn validate_coordinates(&self, tenant: &str, identity: &str, cursor: &Cursor) -> Result<u64> {
        if self.format != 1
            || !matches!(self.record_type.as_str(), "batch" | "takeover")
            || self.index_identity != identity
            || self.tenant_id != tenant
            || cursor.slot.checked_add(1) != Some(self.slot)
            || self.previous_hash != cursor.hash
            || (self.record_type == "batch" && self.entries.is_empty())
            || (self.record_type == "takeover"
                && (!self.entries.is_empty() || self.promotion_number == 0))
            || self.writer_id.is_empty()
            || self.batch_id.is_empty()
        {
            return Err(invalid("invalid log identity, slot, chain or digest"));
        }
        let mut seq = cursor.source_seq;
        for entry in &self.entries {
            if seq.checked_add(1) != Some(entry.seq)
                || entry.tenant_id != tenant
                || !(matches!(entry.op_type.as_str(), "upsert" | "delete")
                    || metadata::is_metadata(&entry.op_type))
            {
                return Err(invalid("noncontiguous or unsupported log entry"));
            }
            task_numbers::TaskFrame::read(&entry.payload)?;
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
    #[serde(default)]
    role: Role,
    #[serde(default)]
    own_writer_id: String,
    #[serde(default)]
    leadership: Leadership,
    #[serde(default)]
    promotion_intent: Option<u64>,
    #[serde(default)]
    promotion_plan: Option<promotion::PromotionPlan>,
    #[serde(default)]
    promotion_slots_lost: u64,
    #[serde(default)]
    takeover_slot: Option<u64>,
    #[serde(default)]
    applied_at_ms: i64,
    #[serde(default)]
    max_task_number: i64,
    #[serde(default)]
    requires_legacy_reconcile: bool,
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
    save_recovered_position(path, identity, prefix, cursor, Leadership::default())
}

pub fn save_recovered_position(
    path: &Path,
    identity: &str,
    prefix: &str,
    cursor: Cursor,
    leadership: Leadership,
) -> Result<()> {
    let max_task_number = match std::fs::read(path.join(STATE_FILE)) {
        Ok(bytes) => Journal::load(&bytes)?.max_task_number,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error.into()),
    };
    Journal {
        max_task_number,
        format: 1,
        identity: identity.into(),
        prefix: prefix.into(),
        cursor,
        pending: None,
        pending_wire: None,
        role: Role::Follower,
        own_writer_id: uuid::Uuid::new_v4().to_string(),
        leadership,
        promotion_intent: None,
        promotion_plan: None,
        promotion_slots_lost: 0,
        takeover_slot: None,
        requires_legacy_reconcile: false,
        applied_at_ms: chrono::Utc::now().timestamp_millis(),
    }
    .save(&path.join(STATE_FILE))
}

pub fn save_recovered_task_floor(path: &Path, number: i64) -> Result<()> {
    let file = path.join(STATE_FILE);
    let mut journal = Journal::load(&std::fs::read(&file)?)?;
    journal.max_task_number = journal.max_task_number.max(number);
    journal.save(&file)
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
    #[serde(default)]
    pub promotion_number: u64,
    #[serde(default)]
    pub writer_id: String,
}
impl SnapshotNote {
    pub fn leadership(&self) -> Leadership {
        Leadership {
            promotion_number: self.promotion_number,
            writer_id: self.writer_id.clone(),
        }
    }
}

#[cfg(test)]
type UploaderTestHook = Arc<dyn Fn() + Send + Sync>;
#[cfg(test)]
type ProbeUseTestHook = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

struct IndexUpload {
    config: HaLogConfig,
    registration: std::sync::RwLock<IndexRegistration>,
    generation: uuid::Uuid,
    registered_at_ms: std::sync::atomic::AtomicI64,
    ready: std::sync::atomic::AtomicBool,
    stopped: std::sync::atomic::AtomicBool,
    workers: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    removal: Mutex<Option<tokio::task::JoinHandle<std::result::Result<RemovalOutcome, String>>>>,
    end_check: std::sync::Mutex<end_check::EndCheck>,
    journal: Mutex<Journal>,
    replay_pending: Mutex<Option<crate::index::manager::HaReplayTask>>,
    promotion_attempts: AtomicU64,
    promotion_permit: std::sync::Mutex<Option<Box<dyn Send + Sync>>>,
    confirmed: AtomicU64,
    writable: std::sync::atomic::AtomicBool,
    apply_gate: Arc<Mutex<()>>,
    read_frontier: read_frontier::ReadFrontier,
    probe_serial: Mutex<()>,
    probe_request: tokio::sync::Notify,
    probe_progress: tokio::sync::Notify,
    probe_force: std::sync::atomic::AtomicBool,
    // Explicit promotion/retirement controls may interrupt a pending retry.
    wake: tokio::sync::Notify,
    // Committed work never shortens or postpones an existing retry deadline.
    committed_wake: tokio::sync::Notify,
    stop_wake: tokio::sync::Notify,
    // Write through set_hold; otherwise idle stages can remain parked.
    held: std::sync::Mutex<Option<String>>,
    // Only a checked takeover sets this; any different hold invalidates it.
    superseded: std::sync::atomic::AtomicBool,
    held_wake: tokio::sync::Notify,
    #[cfg(test)]
    idle_stages: pipeline::IdleStages,
    #[cfg(test)]
    before_upload_wait: std::sync::Mutex<Option<UploaderTestHook>>,
    #[cfg(test)]
    on_committed_notification: std::sync::Mutex<Option<UploaderTestHook>>,
    #[cfg(test)]
    before_probe_use: std::sync::Mutex<Option<ProbeUseTestHook>>,
    #[cfg(test)]
    before_probe_read: std::sync::Mutex<Option<ProbeUseTestHook>>,
    verified_snapshot: std::sync::Mutex<Option<(String, SnapshotNote)>>,
    snapshot_archive_size: std::sync::Mutex<Option<(String, u64)>>,
    task_progress: std::sync::Mutex<task_numbers::ReplayProgress>,
    admission_waiters: tokio::sync::Semaphore,
    retired: std::sync::atomic::AtomicBool,
    snapshot_lifetime: Arc<tokio::sync::RwLock<()>>,
    snapshot_capture: Arc<Mutex<()>>,
    snapshot_failures: std::sync::Mutex<snapshot_capture::SnapshotFailures>,
    last_confirmed:
        std::sync::Mutex<std::collections::VecDeque<snapshot_capture::ConfirmedPosition>>,
    applied: AtomicU64,
}

pub struct HaLog {
    pub config: HaLogConfig,
    indexes: std::sync::RwLock<BTreeMap<String, Arc<IndexUpload>>>,
    workers: std::sync::Mutex<Vec<tokio::task::AbortHandle>>,
    registration_gate: Mutex<()>,
    suppressed_bootstrap: std::sync::Mutex<BTreeSet<String>>,
    retired_identities: std::sync::Mutex<BTreeSet<(String, String)>>,
    snapshot_contexts: std::sync::Mutex<Vec<Weak<IndexUpload>>>,
    retirements: retirement::Slots,
    remote_put_tracking_complete: bool,
}

impl Drop for HaLog {
    fn drop(&mut self) {
        for worker in self.workers.get_mut().unwrap().drain(..) {
            worker.abort();
        }
    }
}

impl HaLog {
    pub fn delete_by_query_max_matches(&self) -> usize {
        self.config.delete_by_query_max_matches
    }

    pub async fn start(manager: &Arc<IndexManager>, config: HaLogConfig) -> Result<Arc<Self>> {
        runtime::start(manager, config).await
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

    /// The highest source sequence of this index that is confirmed in the log
    /// (from the durably saved journal), or None for an unregistered index.
    pub fn confirmed_source_seq(&self, tenant: &str) -> Option<u64> {
        self.index_upload(tenant)
            .ok()
            .map(|upload| upload.confirmed.load(Ordering::Acquire))
    }

    pub fn admit(&self, tenant: &str) -> Result<()> {
        if let Ok(upload) = self.index_upload(tenant) {
            if upload.ready.load(Ordering::Acquire)
                && !upload.stopped.load(Ordering::Acquire)
                && !upload.retired.load(Ordering::Acquire)
                && upload.writable.load(Ordering::Acquire)
                && upload.held.lock().unwrap().is_none()
            {
                return Ok(());
            }
        }
        Err(FlapjackError::WriteAckTimeout)
    }

    pub(crate) fn admission_generation(&self, tenant: &str) -> Result<uuid::Uuid> {
        self.admit(tenant)?;
        Ok(self.index_upload(tenant)?.generation)
    }

    pub(crate) fn validate_admission_generation(
        &self,
        tenant: &str,
        generation: uuid::Uuid,
    ) -> Result<()> {
        self.admit(tenant)?;
        if self.index_upload(tenant)?.generation != generation {
            return Err(FlapjackError::WriteAckTimeout);
        }
        Ok(())
    }

    /// The exact numbered row certificate identifies the operation being
    /// confirmed. Pipeline confirmation is independent of APPLY publication.
    pub async fn confirm_task(&self, manager: &IndexManager, task_id: &str) -> Result<()> {
        let task = manager.get_task(task_id)?;
        let (tenant, upload) = {
            let indexes = self.indexes.read().unwrap();
            let tenant = indexes
                .keys()
                .filter(|t| task.id.starts_with(&format!("task_{t}_")))
                .max_by_key(|t| t.len())
                .cloned()
                .ok_or_else(|| invalid("task has no configured index"))?;
            let upload = Arc::clone(&indexes[&tenant]);
            (tenant, upload)
        };
        if task.ha_registration_generation != Some(upload.generation) {
            return Err(FlapjackError::WriteAckTimeout);
        }
        if (!self.config.pipeline && task.status != crate::types::TaskStatus::Succeeded)
            || matches!(task.status, crate::types::TaskStatus::Failed(_))
            || task.rejected_count != 0
            || !task.rejected_documents.is_empty()
        {
            return Err(FlapjackError::WriteAckTimeout);
        }
        let sequences = task
            .committed_oplog_seqs
            .as_ref()
            .ok_or_else(|| invalid("task has no committed row certificate"))?;
        if sequences.len() != task_numbers::expected_rows(&task)
            || sequences.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(invalid("exact committed task rows are missing"));
        }
        let no_rows = sequences.is_empty();
        let through = task
            .ha_source_seq()
            .ok_or_else(|| invalid("task has no accepted source position"))?;
        loop {
            self.validate_admission_generation(&tenant, upload.generation)?;
            if upload.confirmed.load(Ordering::Acquire) >= through {
                if no_rows {
                    // The probe starts only after every row this no-op could
                    // have observed is durable. A probe before this wait would
                    // allow an unconfirmed local delete to hide a remote match.
                    fencing::observe_running_writer(
                        manager,
                        &upload.config,
                        &tenant,
                        &upload,
                        true,
                    )
                    .await?;
                    self.validate_admission_generation(&tenant, upload.generation)?;
                }
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Confirmation is after admission and can follow a successful local
    /// commit. A failed proof cannot certify refusal; clients must keep polling
    /// the admitted task rather than interpreting a bare storage error as final.
    pub(crate) async fn confirm_client_task(
        &self,
        manager: &IndexManager,
        task_id: &str,
    ) -> Result<()> {
        self.confirm_task(manager, task_id).await.map_err(|error| {
            tracing::warn!(%task_id, %error, "admitted write confirmation is uncertain");
            FlapjackError::WriteAckTimeout
        })
    }

    /// A local task is published only when its own rows are remotely confirmed
    /// under the same registration generation. This check never waits on S3.
    pub fn task_published(&self, task: &crate::types::TaskInfo) -> Result<bool> {
        let indexes = self.indexes.read().unwrap();
        let upload = indexes
            .iter()
            .filter(|(name, _)| task.id.starts_with(&format!("task_{name}_")))
            .max_by_key(|(name, _)| name.len())
            .map(|(_, upload)| upload)
            .ok_or_else(|| FlapjackError::TaskNotFound(task.numeric_id.to_string()))?;
        if task.ha_registration_generation != Some(upload.generation)
            || upload.stopped.load(Ordering::Acquire)
            || upload.retired.load(Ordering::Acquire)
        {
            return Err(FlapjackError::TaskNotFound(task.numeric_id.to_string()));
        }
        let Some(sequences) = &task.committed_oplog_seqs else {
            return Ok(false);
        };
        Ok(task.status == crate::types::TaskStatus::Succeeded
            && task.rejected_count == 0
            && task.rejected_documents.is_empty()
            && sequences.len() == task_numbers::expected_rows(task)
            && sequences
                .last()
                .is_none_or(|seq| *seq <= upload.confirmed.load(Ordering::Acquire)))
    }

    /// Called on a follower while capture owns its apply gate, pin and finalization permit.
    async fn checkpoint(&self, manager: &IndexManager, tenant: &str) -> Result<SnapshotNote> {
        let upload = self.index_upload(tenant)?;
        if upload.held.lock().unwrap().is_some() {
            return Err(invalid("stopped index cannot checkpoint"));
        }
        let target = manager
            .get_existing_oplog(tenant)?
            .map(|log| log.committed_seq())
            .transpose()?
            .flatten()
            .unwrap_or(0);
        let journal = upload.journal.lock().await;
        if journal.cursor.source_seq != target
            || journal.pending.is_some()
            || journal.promotion_intent.is_some()
        {
            return Err(invalid("checkpoint is not a whole settled log object"));
        }
        let note = SnapshotNote {
            format: 1,
            tenant_id: tenant.into(),
            index_identity: journal.identity.clone(),
            cursor: journal.cursor.clone(),
            floor: 0,
            snapshot_key: String::new(),
            snapshot_sha256: String::new(),
            promotion_number: journal.leadership.promotion_number,
            writer_id: journal.leadership.writer_id.clone(),
        };
        atomic_write(
            &manager.base_path.join(tenant).join(SNAPSHOT_FILE),
            &serde_json::to_vec(&note)?,
        )?;
        Ok(note)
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

async fn follower_tick(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
    poll_at: &mut tokio::time::Instant,
) -> Duration {
    let now = tokio::time::Instant::now();
    let requested = upload.read_frontier.pending();
    if requested.is_none() && now < *poll_at {
        return *poll_at - now;
    }
    let result = transport::aggregate_warnings(async {
        if requested.is_some() {
            // The index's sole uploader owns this probe and its native apply gate.
            // Only the captured cohort may use its End; later arrivals get the
            // next probe immediately, without spending their budget on a cooldown.
            roles::follow_read_once(manager, config, tenant, upload).await
        } else {
            roles::follow_once(manager, config, tenant, upload)
                .await
                .map(|advanced| (advanced, false))
        }
    })
    .await;
    if let Some(epoch) = requested {
        match &result {
            Ok((_, true)) => {
                #[cfg(test)]
                upload.read_frontier.after_end().await;
                upload.read_frontier.settle(epoch, true);
            }
            Err(_) | Ok((false, false)) => upload.read_frontier.settle(epoch, false),
            _ => {}
        }
    }
    match result {
        Ok((true, _)) => {
            *poll_at = tokio::time::Instant::now();
            Duration::ZERO
        }
        Ok((false, _)) => {
            if upload.read_frontier.pending().is_some() {
                return Duration::ZERO;
            }
            let interval = upload.poll_interval(config);
            *poll_at = tokio::time::Instant::now() + interval;
            interval
        }
        Err(error) => {
            upload.invalidate_end();
            if let Some(failures) = upload.read_frontier.failure_warning() {
                tracing::warn!(tenant,failures,interval_ms=read_frontier::FAILURE_LOG_INTERVAL_MS,%error,"HA follower did not advance; no writer authority granted");
            }
            let interval = upload.poll_interval(config);
            *poll_at = tokio::time::Instant::now() + interval;
            interval
        }
    }
}

// Retry delays remain relative to completion of the preceding attempt/trim,
// just as before. Protocol probes use their independent absolute deadline.
enum UploadSchedule {
    Now,
    At(tokio::time::Instant),
    RetryAfter(Duration),
}

impl UploadSchedule {
    fn after(delay: Duration) -> Self {
        if delay.is_zero() {
            Self::Now
        } else {
            Self::At(tokio::time::Instant::now() + delay)
        }
    }

    fn retry_after(delay: Duration) -> Self {
        if delay.is_zero() {
            Self::Now
        } else {
            Self::RetryAfter(delay)
        }
    }
}

enum WriterProgress {
    Retry(Duration),
    Ready,
    Idle,
}

async fn writer_tick(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
) -> Result<(WriterProgress, bool)> {
    #[cfg(any(test, feature = "fault-injection"))]
    if std::env::var_os("FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE")
        .is_some_and(|path| Path::new(&path).exists())
    {
        return Ok((WriterProgress::Retry(Duration::from_millis(10)), false));
    }
    let outcome = {
        let _gate = upload.apply_gate.lock().await;
        upload_once_outcome(manager, config, tenant, upload).await?
    };
    if matches!(outcome, UploadOutcome::Pending) {
        return Ok((WriterProgress::Retry(Duration::from_millis(100)), false));
    }
    // One notification can cover many objects, including rows committed while
    // an uncertain slot was waiting. Drain that durable frontier without
    // depending on another notification or a periodic upload tick.
    let source_seq = upload.journal.lock().await.cursor.source_seq;
    let more = committed_upload_source(manager, tenant, source_seq)?.is_some();
    Ok((
        if more {
            WriterProgress::Ready
        } else {
            WriterProgress::Idle
        },
        matches!(outcome, UploadOutcome::Settled),
    ))
}

async fn advance_index(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
    poll_at: &mut tokio::time::Instant,
) -> Option<UploadSchedule> {
    let (role, promoting) = {
        let journal = upload.journal.lock().await;
        (journal.role, journal.promotion_intent.is_some())
    };
    if promoting || role == Role::Writer {
        upload.read_frontier.fail_pending();
    }
    if promoting {
        return advance_promotion(manager, config, tenant, upload, poll_at)
            .await
            .map(UploadSchedule::retry_after);
    }
    match role {
        Role::Follower => Some(UploadSchedule::after(
            follower_tick(manager, config, tenant, upload, poll_at).await,
        )),
        Role::Writer => advance_writer(manager, config, tenant, upload, poll_at).await,
    }
}

async fn advance_promotion(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
    poll_at: &mut tokio::time::Instant,
) -> Option<Duration> {
    let result = promotion::drive(manager, config, tenant, upload).await;
    upload.promotion_attempts.fetch_add(1, Ordering::Release);
    if let Err(error) = &result {
        upload.invalidate_end();
        tracing::warn!(tenant,%error,"HA promotion remains nonwritable; same intent retained");
    }
    if upload.held.lock().unwrap().is_some() {
        return None;
    }
    if matches!(result, Ok(true)) {
        *poll_at = tokio::time::Instant::now();
        return Some(Duration::ZERO);
    }
    Some(upload.poll_interval(config).min(Duration::from_secs(1)))
}

async fn advance_writer(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
    poll_at: &mut tokio::time::Instant,
) -> Option<UploadSchedule> {
    let before = upload.confirmed.load(Ordering::Acquire);
    let result = writer_tick(manager, config, tenant, upload).await;
    match result {
        Ok((progress, settled)) => {
            let now = tokio::time::Instant::now();
            if !settled && upload.confirmed.load(Ordering::Acquire) != before {
                // Fresh conditional PUTs retain the normal idle-check schedule.
                // A settlement GET must also inspect the slot behind its entry.
                *poll_at = now + upload.poll_interval(config);
            } else if settled || now >= *poll_at {
                *poll_at = now + upload.poll_interval(config);
                upload.probe_force.fetch_or(settled, Ordering::Release);
                upload.probe_request.notify_one();
            }
            let schedule = match progress {
                WriterProgress::Retry(delay) => UploadSchedule::RetryAfter(delay),
                WriterProgress::Ready => UploadSchedule::Now,
                WriterProgress::Idle => UploadSchedule::At(*poll_at),
            };
            upload.held.lock().unwrap().is_none().then_some(schedule)
        }
        Err(error) => {
            upload.invalidate_end();
            upload.writable.store(false, Ordering::Release);
            tracing::error!(tenant,%error,"HA uploader held; no further writes can be acknowledged");
            if !matches!(error, FlapjackError::HaWriterSuperseded) {
                upload.set_hold(error.to_string());
            }
            None
        }
    }
}

fn trace_uploader_trigger(upload: &IndexUpload, trigger: &str) {
    tracing::debug!(target: "flapjack_write_timing", phase="ha_uploader_trigger",
        generation=%upload.generation, trigger);
}

fn trace_upload_rows(tenant: &str, upload: &IndexUpload, since: u64, through: u64) {
    tracing::debug!(target: "flapjack_write_timing", phase="ha_upload_rows",
        tenant, generation=%upload.generation, since, through);
}

// Subscribe before checking authoritative facts. In particular retirement
// uses notify_waiters (not a stored permit), and a hold must end a parked worker.
// No manager Arc is retained while an idle uploader awaits these events.
async fn wait_for_upload(upload: &IndexUpload, schedule: &UploadSchedule) -> bool {
    #[cfg(test)]
    if matches!(schedule, UploadSchedule::At(_)) {
        // The barrier is before notification subscription: the worst-case gap
        // between deciding there is no committed work and beginning the wait.
        let hook = upload.before_upload_wait.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
    }
    let retry_at = match schedule {
        UploadSchedule::RetryAfter(delay) => Some(tokio::time::Instant::now() + *delay),
        _ => None,
    };
    let control = upload.wake.notified();
    let held = upload.held_wake.notified();
    let read = upload.read_frontier.request_wake.notified();
    tokio::pin!(control, held, read);
    read.as_mut().enable();
    control.as_mut().enable();
    held.as_mut().enable();
    loop {
        let committed = upload.committed_wake.notified();
        tokio::pin!(committed);
        committed.as_mut().enable();
        if upload.stopped.load(Ordering::Acquire)
            || upload.retired.load(Ordering::Acquire)
            || upload.held.lock().unwrap().is_some()
        {
            return false;
        }
        if retry_at.is_none() && upload.read_frontier.pending().is_some() {
            trace_uploader_trigger(upload, "read-frontier");
            return true;
        }
        let deadline = match schedule {
            UploadSchedule::Now => {
                trace_uploader_trigger(upload, "immediate");
                return true;
            }
            UploadSchedule::At(at) => *at,
            UploadSchedule::RetryAfter(_) => retry_at.unwrap(),
        };
        tokio::select! {
            biased;
            _ = &mut held => return false,
            _ = &mut control => {
                trace_uploader_trigger(upload, "control");
                return true;
            },
            _ = tokio::time::sleep_until(deadline) => {
                trace_uploader_trigger(upload, "timer");
                return true;
            },
            _ = &mut read, if retry_at.is_none() => {
                trace_uploader_trigger(upload, "read-frontier");
                return true;
            },
            _ = &mut committed => {},
        }
        // Retain the control subscription across ignored committed-work wakes.
        // Those wakes cannot shorten or postpone writer/promotion retries.
        if retry_at.is_none_or(|at| tokio::time::Instant::now() >= at) {
            trace_uploader_trigger(upload, "committed");
            return true;
        }
    }
}

async fn run_uploader(
    manager: Weak<IndexManager>,
    log: Weak<HaLog>,
    tenant: String,
    upload: Arc<IndexUpload>,
) {
    let config = upload.config.clone();
    let mut last_trim_confirmed = 0;
    let mut schedule = UploadSchedule::Now;
    let mut poll_at = tokio::time::Instant::now() + upload.poll_interval(&config);
    while wait_for_upload(&upload, &schedule).await {
        let Some(manager) = manager.upgrade() else {
            return;
        };
        if upload.stopped.load(Ordering::Acquire) || upload.retired.load(Ordering::Acquire) {
            return;
        }
        if !manager.base_path.join(&tenant).exists() {
            upload.invalidate_end();
            upload.writable.store(false, Ordering::Release);
            upload.set_hold("local data folder disappeared; rebuild required".into());
            return;
        }
        if upload.held.lock().unwrap().is_some() {
            return;
        }
        let Some(next_schedule) =
            advance_index(&manager, &config, &tenant, &upload, &mut poll_at).await
        else {
            return;
        };
        schedule = next_schedule;
        let confirmed = upload.confirmed.load(Ordering::Acquire);
        if confirmed != last_trim_confirmed {
            last_trim_confirmed = confirmed;
            if let Some(log) = log.upgrade() {
                if let Err(error) = log
                    .trim_context(
                        &manager,
                        &HaIndexContext {
                            upload: Arc::clone(&upload),
                        },
                    )
                    .await
                {
                    tracing::warn!(tenant,%error,"HA local trim did not advance");
                }
            } else {
                return;
            }
        }
    }
}

// Object creation and the next scheduling decision use the same journal
// coordinate. The publication atomic may lag during promotion; it is not the
// cursor from which a new immutable object would be built.
fn committed_upload_source(
    manager: &IndexManager,
    tenant: &str,
    source_seq: u64,
) -> Result<Option<Arc<crate::index::oplog::OpLog>>> {
    let Some(oplog) = manager.get_existing_oplog(tenant)? else {
        return Ok(None);
    };
    // Idle indexes must not rescan the growing, unretired log.
    match oplog.committed_read_ceiling()?.cmp(&source_seq) {
        std::cmp::Ordering::Less => Err(FlapjackError::Io(
            "HA committed prefix moved backwards".into(),
        )),
        std::cmp::Ordering::Equal => Ok(None),
        std::cmp::Ordering::Greater => Ok(Some(oplog)),
    }
}

#[derive(Clone, Copy)]
enum UploadOutcome {
    Pending,
    Complete,
    Settled,
}

async fn upload_once(
    manager: &IndexManager,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
) -> Result<bool> {
    Ok(matches!(
        upload_once_outcome(manager, config, tenant, upload).await?,
        UploadOutcome::Pending
    ))
}

async fn upload_once_outcome(
    manager: &IndexManager,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
) -> Result<UploadOutcome> {
    let mut journal = upload.journal.lock().await;
    let state_path: PathBuf = manager.base_path.join(tenant).join(STATE_FILE);
    if journal.pending.is_none() {
        if journal.role != Role::Writer {
            return Ok(UploadOutcome::Complete);
        }
        let Some(oplog) = committed_upload_source(manager, tenant, journal.cursor.source_seq)?
        else {
            return Ok(UploadOutcome::Complete);
        };
        let entries = oplog.read_committed_bounded(journal.cursor.source_seq, MAX_ENTRIES_BYTES)?;
        if entries.is_empty() {
            return Err(invalid("committed HA suffix is missing"));
        }
        trace_upload_rows(
            tenant,
            upload,
            journal.cursor.source_seq,
            entries.last().unwrap().seq,
        );
        let object = LogObject::new(
            tenant,
            &journal.identity,
            &journal.cursor,
            entries,
            &journal.own_writer_id,
            journal.leadership.promotion_number,
        )?;
        journal.leadership.after(&object)?;
        object.validate_after(tenant, &journal.identity, &journal.cursor)?;
        journal.pending_wire = Some(serde_json::to_string(&object)?);
        journal.pending = Some(object);
        // Includes slot, batch id, digest AND exact immutable bytes. If this fails,
        // the worker is held and absolutely no network PUT is attempted.
        journal.save(&state_path)?;
        #[cfg(any(test, feature = "fault-injection"))]
        if std::env::var("FLAPJACK_HA_TEST_PAUSE_AFTER_JOURNAL_SYNC").as_deref() == Ok(tenant) {
            tracing::warn!(tenant, "HA journal synced; test pause before upload");
            while !upload.stopped.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            return Ok(UploadOutcome::Pending);
        }
        let object = journal.pending.as_ref().unwrap();
        let bytes = journal.pending_wire.as_ref().unwrap().as_bytes();
        let key = log_key(&journal.identity, object.slot);
        let _remote_timer = crate::index::write_queue::WritePhaseTimer::for_tasks(
            "ha_s3_create_confirm",
            object.entries.iter().filter_map(|entry| {
                crate::index::oplog::payload_task_id(&entry.payload).map(str::to_owned)
            }),
        );
        match config.create(&key, bytes).await {
            Ok(()) => {
                let (_, cursor) = LogObject::decode_stored_after(
                    bytes,
                    tenant,
                    &journal.identity,
                    &journal.cursor,
                )?;
                confirm_journal(&mut journal, cursor, &state_path, upload)?;
                return Ok(UploadOutcome::Complete);
            }
            Err(error) => {
                tracing::warn!(tenant, %error, "HA upload uncertain; settling recorded slot")
            }
        }
    }
    let _remote_timer = crate::index::write_queue::WritePhaseTimer::for_tasks(
        "ha_s3_settle_confirm",
        journal
            .pending
            .iter()
            .flat_map(|object| object.entries.iter())
            .filter_map(|entry| {
                crate::index::oplog::payload_task_id(&entry.payload).map(str::to_owned)
            }),
    );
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
                Ok(None) | Err(_) => return Ok(UploadOutcome::Pending),
            }
        }
        // Forbidden, timeout and transport errors do not establish absence.
        Err(_) => return Ok(UploadOutcome::Pending),
    };
    confirm_observed_pending(manager, tenant, upload, &mut journal, &bytes)?;
    Ok(UploadOutcome::Settled)
}

fn checked_pending(journal: &Journal, tenant: &str, bytes: &[u8]) -> Result<Cursor> {
    if journal.pending_wire.as_deref().map(str::as_bytes) != Some(bytes) {
        return Err(invalid(
            "slot occupied by takeover or different batch; stopping",
        ));
    }
    let (decoded, cursor) =
        LogObject::decode_stored_after(bytes, tenant, &journal.identity, &journal.cursor)?;
    if !journal
        .pending
        .as_ref()
        .is_some_and(|pending| pending.same_batch_header(&decoded))
    {
        return Err(invalid("confirmed batch header mismatch"));
    }
    journal.leadership.after(&decoded)?;
    Ok(cursor)
}

fn confirm_observed_pending(
    manager: &IndexManager,
    tenant: &str,
    upload: &IndexUpload,
    journal: &mut Journal,
    bytes: &[u8],
) -> Result<()> {
    if journal.pending_wire.as_deref().map(str::as_bytes) != Some(bytes)
        && fencing::fence_takeover(manager, tenant, upload, journal, bytes)?
    {
        return Err(FlapjackError::HaWriterSuperseded);
    }
    let cursor = checked_pending(journal, tenant, bytes)?;
    confirm_journal(
        journal,
        cursor,
        &manager.base_path.join(tenant).join(STATE_FILE),
        upload,
    )
}

fn confirm_journal(
    journal: &mut Journal,
    cursor: Cursor,
    state_path: &Path,
    upload: &IndexUpload,
) -> Result<()> {
    let pending = journal
        .pending
        .as_ref()
        .ok_or_else(|| invalid("confirmation has no pending record"))?;
    journal.max_task_number = journal
        .max_task_number
        .max(task_numbers::max_number(&pending.entries)?);
    journal.leadership = journal.leadership.after(pending)?;
    let own_intent = pending.record_type == "takeover";
    if own_intent {
        if pending.writer_id != journal.own_writer_id
            || journal.promotion_intent != Some(pending.promotion_number)
        {
            return Err(invalid("confirmed takeover does not match recorded intent"));
        }
        journal.role = Role::Writer;
        journal.takeover_slot = Some(pending.slot);
        journal.promotion_intent = None;
    }
    journal.cursor = cursor;
    journal.applied_at_ms = chrono::Utc::now().timestamp_millis();
    journal.pending = None;
    journal.pending_wire = None;
    journal.save(state_path)?;
    upload.note_object();
    if journal.promotion_intent.is_none() {
        upload.record_confirmed(journal);
    }
    if own_intent {
        upload.writable.store(true, Ordering::Release);
        upload.wake.notify_one();
    }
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
#[path = "ha_log/restart_frame_tests.rs"]
mod restart_frame_tests;

#[cfg(test)]
#[path = "ha_log/takeover_restart_tests.rs"]
mod takeover_restart_tests;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::types::{Document, TaskInfo, TaskStatus};
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

    pub(crate) async fn mock_empty_listing(server: &MockServer) {
        Mock::given(method("GET")).and(wiremock::matchers::query_param("list-type","2"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<ListBucketResult><Name>test</Name><IsTruncated>false</IsTruncated></ListBucketResult>"))
            .mount(server).await;
    }

    pub(super) async fn mock_persistent_log(server: &MockServer) {
        let objects = Arc::new(std::sync::Mutex::new(BTreeMap::<String, Vec<u8>>::new()));
        Mock::given(wiremock::matchers::any()).respond_with(move |request: &wiremock::Request| {
            let query: BTreeMap<_, _> = request.url.query_pairs().into_owned().collect();
            let key = request.url.path().trim_start_matches("/test/").to_owned();
            let mut objects = objects.lock().unwrap();
            if request.method.as_str() == "GET" && query.contains_key("list-type") {
                let prefix = query.get("prefix").map(String::as_str).unwrap_or("");
                let after = query.get("start-after").map(String::as_str).unwrap_or("");
                let contents: String = objects.keys().filter(|key| key.starts_with(prefix) && key.as_str() > after)
                    .map(|key| format!("<Contents><Key>{key}</Key><Size>1</Size><LastModified>2026-11-30T00:00:00Z</LastModified></Contents>")).collect();
                return ResponseTemplate::new(200).set_body_string(format!("<ListBucketResult><Name>test</Name><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"));
            }
            match request.method.as_str() {
                "PUT" => {
                    if request.headers.get("if-none-match").and_then(|h| h.to_str().ok()) != Some("*") { return ResponseTemplate::new(400); }
                    if objects.contains_key(&key) { return ResponseTemplate::new(412); }
                    objects.insert(key, request.body.clone());
                    ResponseTemplate::new(200)
                }
                "GET" => objects.get(&key).map(|bytes| ResponseTemplate::new(200).set_body_bytes(bytes.clone())).unwrap_or_else(|| ResponseTemplate::new(404)),
                _ => ResponseTemplate::new(405),
            }
        }).mount(server).await;
    }

    async fn synthetic_committed_row(manager: &IndexManager) {
        // A local coordinate discrepancy, not an acknowledged HTTP document.
        manager
            .replay_ha_entries(
                "docs",
                &[OpLogEntry {
                    seq: 1,
                    timestamp_ms: 1,
                    node_id: "fixture".into(),
                    tenant_id: "docs".into(),
                    op_type: "upsert".into(),
                    payload: serde_json::json!({"body":{"_id":"synthetic-local-row"}}),
                }],
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn slice3_writer_refresh_yields_apply_gate_to_existing_snapshot_fence() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        mock_persistent_log(&server).await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(2);
        let upload = IndexUpload::new(
            &cfg,
            IndexRegistration {
                tenant_id: "docs".into(),
                identity: "unique-docs".into(),
                bucket: "test".into(),
                region: "us-east-1".into(),
                prefix: String::new(),
                snapshots: false,
            },
            uuid::Uuid::new_v4(),
        );
        let mut journal = Journal::fresh("unique-docs", "");
        let mut first = LogObject::new(
            "docs",
            "unique-docs",
            &journal.cursor,
            vec![],
            &journal.own_writer_id,
            1,
        )
        .unwrap();
        first.record_type = "takeover".into();
        let wire = serde_json::to_vec(&first).unwrap();
        cfg.create(&log_key("unique-docs", 1), &wire).await.unwrap();
        journal.cursor =
            LogObject::decode_stored_after(&wire, "docs", "unique-docs", &journal.cursor)
                .unwrap()
                .1;
        journal.leadership = journal.leadership.after(&first).unwrap();
        journal.role = Role::Writer;
        journal.promotion_intent = Some(2);
        journal
            .save(&root.path().join("docs").join(STATE_FILE))
            .unwrap();
        *upload.journal.lock().await = journal;
        // Simulate the existing writer-snapshot ordering: quiesce first,
        // then wait for the apply gate after its confirmation check.
        let quiesce = manager.quiesce_tenant(&"docs".to_owned()).await.unwrap();
        let mut drive = Box::pin(promotion::drive(&manager, &cfg, "docs", &upload));
        let early = tokio::select! {
            result=&mut drive => Some(result),
            _=tokio::time::sleep(Duration::from_millis(100)) => None,
        };
        let gate_available =
            tokio::time::timeout(Duration::from_millis(100), upload.apply_gate.lock())
                .await
                .is_ok();
        drop(quiesce);
        if early.is_none() {
            drive.await.unwrap();
        } else {
            promotion::drive(&manager, &cfg, "docs", &upload)
                .await
                .unwrap();
        }
        manager.graceful_shutdown().await;
        assert!(
            gate_available,
            "refresh held apply gate while waiting on a snapshot's publication fence"
        );
        assert!(upload.writable.load(Ordering::Acquire));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn slice3_end_coordinate_follower_refuses_uncovered_committed_state() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        mock_persistent_log(&server).await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        synthetic_committed_row(&manager).await;
        save_recovered_cursor(
            &root.path().join("docs"),
            "unique-docs",
            "",
            Cursor::default(),
        )
        .unwrap();
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(2);
        cfg.identities
            .insert("healthy".into(), "unique-healthy".into());
        cfg.ack_timeout = Duration::from_secs(5);
        manager.create_tenant("healthy").unwrap();
        manager.enable_ha_log(cfg).await.unwrap();
        let log = manager.ha_log().unwrap();
        let state = log.status("docs").await.unwrap();
        assert_eq!(state["state"], "needs_rebuild");
        assert_eq!(state["writable"], false);
        assert!(
            state["end_confirmed_at_ms"].is_null(),
            "follower published End below its committed state"
        );
        assert!(log.admit("docs").is_err());
        assert!(root.path().join(".ha-rebuild-docs.json").exists());
        assert!(log.promote(&manager, "healthy", 1).await.unwrap());
        manager
            .add_documents_durable(
                "healthy",
                vec![Document::from_json(
                    &serde_json::json!({"objectID":"kept", "marker":"healthy"}),
                )
                .unwrap()],
            )
            .await
            .unwrap();
        assert_eq!(
            manager
                .get_document("healthy", "kept")
                .unwrap()
                .unwrap()
                .to_json()["marker"],
            "healthy"
        );
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn slice3_end_coordinate_promotion_refuses_uncovered_committed_state() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        mock_persistent_log(&server).await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(2);
        manager.enable_ha_log(cfg).await.unwrap();
        synthetic_committed_row(&manager).await;
        let log = manager.ha_log().unwrap();
        assert!(
            !log.promote(&manager, "docs", 1).await.unwrap_or(false),
            "promotion became writable below committed state"
        );
        assert!(!log
            .index_upload("docs")
            .unwrap()
            .writable
            .load(Ordering::Acquire));
        assert_eq!(log.status("docs").await.unwrap()["state"], "needs_rebuild");
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn slice2_client_can_conditionally_complete_multipart() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(412))
            .mount(&server)
            .await;
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::IF_NONE_MATCH,
            http::HeaderValue::from_static("*"),
        );
        let bucket = config(&server.uri())
            .bucket()
            .unwrap()
            .with_extra_headers(headers)
            .unwrap();
        let response = bucket
            .complete_multipart_upload("snapshot", "test-upload", vec![])
            .await
            .unwrap();
        assert_eq!(response.status_code(), 412);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].headers.get("if-none-match").unwrap(), "*");
        assert!(requests[0]
            .url
            .query_pairs()
            .any(|(key, value)| key == "uploadId" && value == "test-upload"));
    }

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
    #[serial_test::serial]
    async fn slice2_snapshot_above_five_gb_initiates_multipart_without_reading_the_file() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("oversized");
        std::fs::File::create(&file)
            .unwrap()
            .set_len(5_000_000_001)
            .unwrap();
        let error = config(&server.uri())
            .create_file("snapshots/id/large.tar.gz", &file)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("multipart initiation HTTP 503"),
            "{error}"
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method.as_str(), "POST");
        assert!(requests[0]
            .url
            .query_pairs()
            .any(|(key, _)| key == "uploads"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn slice3_registration_uses_own_storage_and_transport_pool() {
        let _credentials = Credentials::local();
        let mut base = config("http://127.0.0.1:9");
        base.prefix = "global".into();
        base.bucket().unwrap();
        let registration = IndexRegistration {
            tenant_id: "docs".into(),
            identity: "unique-docs".into(),
            bucket: "other-bucket".into(),
            region: "eu-west-1".into(),
            prefix: "another/prefix".into(),
            snapshots: false,
        };
        let upload = IndexUpload::new(&base, registration.clone(), uuid::Uuid::new_v4());
        assert_eq!(upload.config.s3.bucket_name, registration.bucket);
        assert_eq!(upload.config.s3.region, registration.region);
        assert_eq!(upload.config.prefix, registration.prefix);
        assert_eq!(upload.config.s3.endpoint, base.s3.endpoint);
        assert!(!Arc::ptr_eq(&upload.config.pool, &base.pool));
        assert!(Arc::ptr_eq(&upload.config.traffic, &base.traffic));
        assert_eq!(
            upload
                .config
                .scoped_key("log/unique-docs/00000000000000000001"),
            "another/prefix/log/unique-docs/00000000000000000001"
        );
        assert_eq!(base.s3.bucket_name, "test");
        assert_eq!(base.prefix, "global");
    }

    pub(crate) fn config(endpoint: &str) -> HaLogConfig {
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
            pipeline: false,
            snapshot_policy: snapshot_policy::Policy::default(),
            delete_by_query_max_matches: 100_000,
            pool: Arc::new(std::sync::OnceLock::new()),
            poll_interval: Duration::from_secs(2),
            traffic: Arc::new(traffic::Traffic::default()),
            startup_registry: None,
            startup_holds: BTreeMap::new(),
            attempt_root: None,
        }
    }

    pub(crate) struct Credentials(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Credentials {
        pub(crate) fn local() -> Self {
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
        let row = OpLogEntry {
            seq: 1,
            timestamp_ms: 10,
            node_id: "writer".into(),
            tenant_id: "docs".into(),
            op_type: "delete".into(),
            payload: serde_json::json!({"objectID": "a"}),
        };
        let object = LogObject::new(
            "docs",
            "unique-docs",
            &Cursor::default(),
            vec![row],
            "test-writer",
            0,
        )
        .unwrap();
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
        mock_persistent_log(&server).await;
        let tmp = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant("docs").unwrap();
        let mut protocol_config = config(&server.uri());
        // Discovery/promotion are new fixture setup, independent of the kept
        // three50ms upload uncertainty fixtures below.
        protocol_config.io_timeout = Duration::from_secs(2);
        manager.enable_ha_log(protocol_config).await.unwrap();
        assert!(manager
            .ha_log()
            .unwrap()
            .promote(&manager, "docs", 1)
            .await
            .unwrap());
        let mut task = TaskInfo::new("task_docs_waiting".into(), 1, 1);
        manager.insert_task_for_test(task.clone());
        assert!(matches!(
            manager.wait_for_write_durable(&task.id).await,
            Err(FlapjackError::WriteAckTimeout)
        ));
        task.status = TaskStatus::Succeeded;
        manager.insert_task_for_test(task.clone());
        assert!(manager.wait_for_write_durable(&task.id).await.is_err());
        assert!(server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "PUT")
            .all(|r| serde_json::from_slice::<LogObject>(&r.body)
                .unwrap()
                .record_type
                == "takeover"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_journal_persistence_prevents_every_put() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        mock_persistent_log(&server).await;
        let tmp = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant("docs").unwrap();
        let mut protocol_config = config(&server.uri());
        // Discovery/promotion are new fixture setup, independent of the kept
        // three50ms upload uncertainty fixtures below.
        protocol_config.io_timeout = Duration::from_secs(2);
        manager.enable_ha_log(protocol_config).await.unwrap();
        assert!(manager
            .ha_log()
            .unwrap()
            .promote(&manager, "docs", 1)
            .await
            .unwrap());
        std::fs::remove_file(tmp.path().join("docs").join(STATE_FILE)).unwrap();
        std::fs::create_dir(tmp.path().join("docs").join(STATE_FILE)).unwrap();
        let doc =
            Document::from_json(&serde_json::json!({"objectID": "a", "title": "durable"})).unwrap();
        assert!(manager
            .add_documents_durable("docs", vec![doc])
            .await
            .is_err());
        tokio::time::timeout(Duration::from_secs(2), async {
            while manager
                .ha_log()
                .unwrap()
                .index_upload("docs")
                .unwrap()
                .held
                .lock()
                .unwrap()
                .is_none()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "PUT")
            .all(|r| serde_json::from_slice::<LogObject>(&r.body)
                .unwrap()
                .record_type
                == "takeover"));
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    async fn runtime_registration_rejects_old_task_against_replacement_watermark() {
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        let cfg = config("http://127.0.0.1:1");
        let upload = Arc::new(pending_upload(&cfg));
        upload.confirmed.store(100, Ordering::Release);
        let mut task = crate::types::TaskInfo::new("task_docs_old".into(), 1, 1);
        task.status = crate::types::TaskStatus::Succeeded;
        task.committed_oplog_seqs = Some(Arc::from([1_u64]));
        task.ha_registration_generation = Some(uuid::Uuid::new_v4());
        manager.insert_task_for_test(task.clone());
        let log = HaLog {
            config: cfg,
            indexes: std::sync::RwLock::new(BTreeMap::from([("docs".into(), upload)])),
            workers: std::sync::Mutex::new(Vec::new()),
            registration_gate: Mutex::new(()),
            suppressed_bootstrap: std::sync::Mutex::new(BTreeSet::new()),
            retired_identities: std::sync::Mutex::new(BTreeSet::new()),
            snapshot_contexts: std::sync::Mutex::new(Vec::new()),
            retirements: std::sync::Mutex::new(BTreeMap::new()),
            remote_put_tracking_complete: true,
        };
        assert!(
            log.confirm_task(&manager, &task.id).await.is_err(),
            "a replacement generation's watermark confirmed an old task"
        );
        task.ha_registration_generation = Some(log.index_upload("docs").unwrap().generation);
        manager.insert_task_for_test(task.clone());
        log.confirm_task(&manager, &task.numeric_id.to_string())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn confirmation_error_after_local_commit_retains_ambiguous_outcome() {
        assert_confirmation_error_is_ambiguous(false).await;
    }

    #[tokio::test]
    async fn pipeline_confirmation_error_after_local_commit_retains_ambiguous_outcome() {
        assert_confirmation_error_is_ambiguous(true).await;
    }

    async fn assert_confirmation_error_is_ambiguous(pipeline: bool) {
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let admitted = manager
            .add_documents_durable(
                "docs",
                vec![Document::from_json(&serde_json::json!({"objectID":"committed"})).unwrap()],
            )
            .await
            .unwrap();
        let mut task = manager.get_task(&admitted.id).unwrap();
        assert_eq!(task.status, TaskStatus::Succeeded);
        assert!(manager.get_document("docs", "committed").unwrap().is_some());
        let mut cfg = config("http://127.0.0.1:1");
        cfg.pipeline = pipeline;
        let upload = Arc::new(pending_upload(&cfg));
        task.ha_registration_generation = Some(upload.generation);
        task.committed_oplog_seqs = None;
        manager.insert_task_for_test(task.clone());
        // No store/credential loading: inject only the corrupt confirmation
        // metadata after a real local commit, before a client durable wait.
        let log = HaLog {
            config: cfg,
            indexes: std::sync::RwLock::new(BTreeMap::from([("docs".into(), upload)])),
            workers: std::sync::Mutex::new(Vec::new()),
            registration_gate: Mutex::new(()),
            suppressed_bootstrap: std::sync::Mutex::new(BTreeSet::new()),
            retired_identities: std::sync::Mutex::new(BTreeSet::new()),
            snapshot_contexts: std::sync::Mutex::new(Vec::new()),
            retirements: std::sync::Mutex::new(BTreeMap::new()),
            remote_put_tracking_complete: true,
        };
        assert!(manager.ha_log.set(Arc::new(log)).is_ok());
        let ready = manager.get_task(&task.id).unwrap();
        assert_eq!(ready.status, TaskStatus::Succeeded);
        assert!(ready.committed_oplog_seqs.is_none());
        let confirmation = manager
            .ha_log()
            .unwrap()
            .confirm_task(&manager, &task.id)
            .await
            .unwrap_err();
        assert!(
            matches!(confirmation, FlapjackError::S3(_)),
            "must reach the corrupt certificate, not a pending-task timeout: {confirmation:?}"
        );
        let error = manager.wait_for_write_durable(&task.id).await.unwrap_err();
        manager.graceful_shutdown().await;
        assert!(
            error.write_outcome_is_unknown(),
            "post-commit confirmation error: {error:?}"
        );
        assert_eq!(
            manager.get_task(&task.id).unwrap().numeric_id,
            task.numeric_id
        );
    }

    #[test]
    #[serial_test::serial]
    fn snapshot_policy_ratio_rejects_zero_negative_and_nonfinite() {
        let name = "FLAPJACK_HA_SNAPSHOT_LOG_RATIO";
        let _restore = Credentials(vec![(name, std::env::var_os(name))]);
        for value in ["0", "-1", "NaN", "inf", "not-a-number"] {
            std::env::set_var(name, value);
            assert!(
                snapshot_policy::Policy::from_env().is_err(),
                "accepted ratio {value}"
            );
        }
        for value in ["0.5", "1", "2"] {
            std::env::set_var(name, value);
            assert!(snapshot_policy::Policy::from_env().is_ok());
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn snapshot_policy_scales_bytes_with_latest_archive_and_keeps_floor() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        let mib = 1024 * 1024;
        let fixture = Arc::new(std::sync::Mutex::new((
            String::new(),
            Some(256 * mib),
            64 * mib + 1,
        )));
        let replies = Arc::clone(&fixture);
        Mock::given(method("GET")).respond_with(move |request: &wiremock::Request| {
            let (key, archive_size, log_size) = replies.lock().unwrap().clone();
            let prefix = request.url.query_pairs().find(|(key, _)| key == "prefix").map(|(_, value)| value.into_owned());
            if let Some(prefix) = prefix {
                let contents = if prefix.starts_with("snapshots/") {
                    let archive = archive_size.map(|size| format!("<Contents><Key>{key}</Key><Size>{size}</Size><LastModified>2026-12-03T00:00:00Z</LastModified></Contents>")).unwrap_or_default();
                    format!("{archive}<Contents><Key>{key}.json</Key><Size>512</Size><LastModified>2026-12-03T00:00:00Z</LastModified></Contents>")
                } else {
                    format!("<Contents><Key>log/unique-docs/00000000000000000002</Key><Size>{log_size}</Size><LastModified>2026-12-03T00:00:00Z</LastModified></Contents>")
                };
                return ResponseTemplate::new(200).set_body_string(format!("<ListBucketResult><Name>test</Name><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"));
            }
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "format":1,"tenant_id":"docs","index_identity":"unique-docs",
                "cursor":{"slot":1,"source_seq":1,"hash":"boundary"},"floor":0,
                "snapshot_key":key,"snapshot_sha256":"0".repeat(64),
                "promotion_number":1,"writer_id":"source"
            }))
        }).mount(&server).await;
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(2);
        let upload = Arc::new(pending_upload(&cfg));
        upload.registration.write().unwrap().snapshots = true;
        upload.journal.lock().await.cursor.slot = 2;
        let log = membership_log(cfg, Arc::clone(&upload));
        let context = log.index_context("docs").unwrap();
        for (archive, tail, expected) in [
            (Some(256 * mib), 64 * mib + 1, false),
            (Some(256 * mib), 256 * mib - 1, false),
            (Some(256 * mib), 256 * mib, true),
            (Some(mib), 64 * mib - 1, false),
            (Some(mib), 64 * mib, true),
            (None, 64 * mib, true),
        ] {
            let key = format!(
                "snapshots/unique-docs/{:020}-{}-{}.tar.gz",
                1,
                chrono::Utc::now().timestamp_nanos_opt().unwrap(),
                uuid::Uuid::new_v4()
            );
            *fixture.lock().unwrap() = (key, archive, tail);
            assert_eq!(
                log.scheduled_snapshot_due(&context).await.unwrap(),
                expected,
                "archive={archive:?},tail={tail}"
            );
        }
        // Cache only this immutable archive key; ordinary note/tail reads remain.
        let key = format!(
            "snapshots/unique-docs/{:020}-{}-cache.tar.gz",
            1,
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        );
        *fixture.lock().unwrap() = (key, Some(256 * mib), 256 * mib);
        assert!(log.scheduled_snapshot_due(&context).await.unwrap());
        let before = server.received_requests().await.unwrap().len();
        assert!(log.scheduled_snapshot_due(&context).await.unwrap());
        assert_eq!(
            server.received_requests().await.unwrap().len() - before,
            3,
            "cached size needs only note LIST/GET and tail LIST"
        );
        // Existing independent object and age conditions must still win.
        fixture.lock().unwrap().2 = 0;
        upload.journal.lock().await.cursor.slot = 5002;
        assert!(log.scheduled_snapshot_due(&context).await.unwrap());
        upload.journal.lock().await.cursor.slot = 2;
        fixture.lock().unwrap().0 = format!(
            "snapshots/unique-docs/{:020}-{}-old.tar.gz",
            1,
            (chrono::Utc::now() - chrono::Duration::hours(7))
                .timestamp_nanos_opt()
                .unwrap()
        );
        assert!(log.scheduled_snapshot_due(&context).await.unwrap());
        let name = "FLAPJACK_HA_SNAPSHOT_LOG_RATIO";
        let _restore = Credentials(vec![(name, std::env::var_os(name))]);
        std::env::set_var(name, "2");
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(2);
        cfg.snapshot_policy = snapshot_policy::Policy::from_env().unwrap();
        let upload = Arc::new(pending_upload(&cfg));
        upload.registration.write().unwrap().snapshots = true;
        upload.journal.lock().await.cursor.slot = 2;
        let log = membership_log(cfg, upload);
        let context = log.index_context("docs").unwrap();
        fixture.lock().unwrap().0 = format!(
            "snapshots/unique-docs/{:020}-{}-ratio2.tar.gz",
            1,
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        );
        fixture.lock().unwrap().2 = 256 * mib;
        assert!(!log.scheduled_snapshot_due(&context).await.unwrap());
        fixture.lock().unwrap().2 = 512 * mib;
        assert!(log.scheduled_snapshot_due(&context).await.unwrap());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn snapshot_ahead_contents_refreshes_but_trims_only_to_note_cursor() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        mock_persistent_log(&server).await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let path = root.path().join("docs");
        for end in [2, 4, 6] {
            let rows = (end - 1..=end).map(|seq| OpLogEntry {
                seq, timestamp_ms: seq, node_id: "source".into(), tenant_id: "docs".into(),
                op_type: "upsert".into(), payload: serde_json::json!({"objectID":format!("row-{seq}"),"body":{"_id":format!("row-{seq}")}}),
            }).collect::<Vec<_>>();
            manager.replay_ha_entries("docs", &rows).await.unwrap();
            manager
                .get_oplog("docs")
                .unwrap()
                .rotate_segment_for_test()
                .unwrap();
        }
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(2);
        let upload = Arc::new(pending_upload(&cfg));
        upload.confirmed.store(6, Ordering::Release);
        let log = membership_log(cfg.clone(), Arc::clone(&upload));
        let context = log.index_context("docs").unwrap();
        for contents in [1, 6] {
            let mut note = SnapshotNote {
                format: 1,
                tenant_id: "docs".into(),
                index_identity: "unique-docs".into(),
                cursor: Cursor {
                    source_seq: 2,
                    slot: 1,
                    hash: "boundary".into(),
                },
                floor: 0,
                snapshot_key: format!("snapshots/unique-docs/{:020}-contents-{contents}.tar.gz", 1),
                snapshot_sha256: String::new(),
                promotion_number: 1,
                writer_id: "source".into(),
            };
            crate::index::utils::atomic_write(
                &path.join("committed_seq"),
                contents.to_string().as_bytes(),
            )
            .unwrap();
            crate::index::utils::atomic_write(
                &path.join(SNAPSHOT_FILE),
                &serde_json::to_vec(&note).unwrap(),
            )
            .unwrap();
            let archive = crate::index::snapshot::export_ha_to_file(&path).unwrap();
            note.snapshot_sha256 = sha256_file(archive.path()).unwrap();
            cfg.create(&note.snapshot_key, &std::fs::read(archive.path()).unwrap())
                .await
                .unwrap();
            cfg.create(
                &format!("{}.json", note.snapshot_key),
                &serde_json::to_vec(&note).unwrap(),
            )
            .await
            .unwrap();
            // Verification reads an external archive; local data is always6.
            crate::index::utils::atomic_write(&path.join("committed_seq"), b"6").unwrap();
            let result = log.refresh_snapshot_context(&manager, &context).await;
            if contents < 2 {
                assert!(result.is_err());
                assert_eq!(manager.get_oplog("docs").unwrap().ha_trim_limit(), 0);
            } else {
                result.unwrap();
                assert_eq!(
                    upload
                        .verified_snapshot
                        .lock()
                        .unwrap()
                        .as_ref()
                        .unwrap()
                        .1
                        .cursor
                        .source_seq,
                    2
                );
                let oplog = manager.get_oplog("docs").unwrap();
                assert_eq!(oplog.ha_trim_limit(), 2);
                assert_eq!(
                    oplog
                        .read_recovery_bounded(2, MAX_ENTRIES_BYTES)
                        .unwrap()
                        .iter()
                        .map(|row| row.seq)
                        .collect::<Vec<_>>(),
                    vec![3, 4, 5, 6]
                );
            }
        }
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn follower_trim_preserves_suffix_until_replay_cursor_is_persisted() {
        follower_trim_crash_window("before").await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn follower_trim_preserves_suffix_while_cursor_save_is_pending() {
        follower_trim_crash_window("pending").await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn follower_trim_preserves_suffix_after_cursor_save_fails() {
        follower_trim_crash_window("failed").await;
    }

    async fn follower_trim_crash_window(scenario: &str) {
        let _credentials = Credentials::local();
        let root = tempfile::tempdir().unwrap();
        let manager = Arc::new(IndexManager::new(root.path()));
        manager.create_tenant("docs").unwrap();
        for end in [2, 4, 6] {
            let rows = (end-1..=end).map(|seq| OpLogEntry {
                seq,
                timestamp_ms: seq,
                node_id: "source".into(),
                tenant_id: "docs".into(),
                op_type: "upsert".into(),
                payload: serde_json::json!({"objectID":format!("row-{seq}"),"body":{"_id":format!("row-{seq}")}}),
            }).collect::<Vec<_>>();
            manager.replay_ha_entries("docs", &rows).await.unwrap();
            if end < 6 {
                manager
                    .get_oplog("docs")
                    .unwrap()
                    .rotate_segment_for_test()
                    .unwrap();
            }
        }
        let cfg = config("http://127.0.0.1:9");
        let upload = Arc::new(pending_upload(&cfg));
        {
            let mut journal = upload.journal.lock().await;
            journal.role = Role::Follower;
            journal.pending = None;
            journal.pending_wire = None;
            journal.cursor.source_seq = 2;
            journal.cursor.slot = 1;
            journal
                .save(&root.path().join("docs").join(STATE_FILE))
                .unwrap();
        }
        upload.confirmed.store(2, Ordering::Release);
        let note = SnapshotNote {
            format: 1,
            tenant_id: "docs".into(),
            index_identity: "unique-docs".into(),
            cursor: Cursor {
                source_seq: 6,
                slot: 3,
                hash: "snapshot".into(),
            },
            floor: 3,
            snapshot_key: "fixture".into(),
            snapshot_sha256: "0".repeat(64),
            promotion_number: 1,
            writer_id: "source".into(),
        };
        // A verified snapshot from the source is newer than the follower's
        // persisted cursor. Replay committed6, but save_progress has not run.
        *upload.verified_snapshot.lock().unwrap() = Some(("fixture.json".into(), note));
        if scenario != "before" {
            let mut attempted = upload.journal.lock().await.clone();
            attempted.cursor.source_seq = 6;
            attempted.cursor.slot = 3;
            if scenario == "pending" {
                // Exact save_progress window after publishing the attempted
                // journal in memory and before its durable save completes.
                *upload.journal.lock().await = attempted;
            } else {
                let path = root.path().join("docs").join(STATE_FILE);
                let durable = std::fs::read(&path).unwrap();
                std::fs::remove_file(&path).unwrap();
                std::fs::create_dir(&path).unwrap();
                assert!(replay::save_progress(&manager, "docs", &upload, &attempted)
                    .await
                    .is_err());
                assert!(upload.held.lock().unwrap().is_some());
                assert_eq!(upload.journal.lock().await.cursor.source_seq, 6);
                // Remove only the fixture's failed rename target and restore
                // the old durable journal, as a crash would leave it.
                std::fs::remove_dir(&path).unwrap();
                atomic_write(&path, &durable).unwrap();
            }
            assert_eq!(upload.confirmed.load(Ordering::Acquire), 2);
            let durable: Journal = serde_json::from_slice(
                &std::fs::read(root.path().join("docs").join(STATE_FILE)).unwrap(),
            )
            .unwrap();
            assert_eq!(durable.cursor.source_seq, 2);
        }
        let log = membership_log(cfg, Arc::clone(&upload));
        let context = log.index_context("docs").unwrap();
        let pin = context.pin(&manager, &log).unwrap();
        local_trim::trim(&manager, "docs", &upload, pin)
            .await
            .unwrap();
        assert_eq!(manager.get_oplog("docs").unwrap().ha_trim_limit(), 2);
        manager.graceful_shutdown().await;
        drop(manager);
        // This is the startup task-floor scan's exact disk read after a crash
        // in that commit-to-cursor window. It must retain3..6 contiguously.
        let reopened = IndexManager::new(root.path());
        reopened.get_or_load("docs").unwrap();
        let oplog = reopened.get_oplog("docs").unwrap();
        let rows = oplog.read_recovery_bounded(2, MAX_ENTRIES_BYTES).unwrap();
        assert_eq!(
            rows.iter().map(|row| row.seq).collect::<Vec<_>>(),
            vec![3, 4, 5, 6]
        );
        for seq in 1..=6 {
            assert!(reopened
                .get_document("docs", &format!("row-{seq}"))
                .unwrap()
                .is_some());
        }
        reopened.graceful_shutdown().await;
    }

    #[tokio::test]
    async fn registry_status_list_keeps_unloaded_restoring_and_held_registrations() {
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        let cfg = config("http://127.0.0.1:9");
        let held = Arc::new(pending_upload(&cfg));
        held.set_hold("fixture held".into());
        let restoring = Arc::new(pending_upload(&cfg));
        restoring.registration.write().unwrap().tenant_id = "unloaded".into();
        restoring.ready.store(false, Ordering::Release);
        let log = membership_log(cfg, held);
        log.indexes
            .write()
            .unwrap()
            .insert("unloaded".into(), restoring);
        let rows = log.statuses().await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["tenant_id"], "docs");
        assert_eq!(rows[0]["state"], "needs_rebuild");
        assert_eq!(rows[0]["held"], "fixture held");
        assert_eq!(rows[1]["tenant_id"], "unloaded");
        assert_eq!(rows[1]["state"], "restoring");
        assert!(manager.loaded_tenant_ids().is_empty());
        assert!(!root.path().join("unloaded").exists());
        log.indexes.write().unwrap().clear();
        assert!(log.statuses().await.unwrap().is_empty());
    }

    pub(super) fn membership_log(cfg: HaLogConfig, upload: Arc<IndexUpload>) -> Arc<HaLog> {
        Arc::new(HaLog {
            config: cfg,
            indexes: std::sync::RwLock::new(BTreeMap::from([("docs".into(), upload)])),
            workers: std::sync::Mutex::new(Vec::new()),
            registration_gate: Mutex::new(()),
            suppressed_bootstrap: std::sync::Mutex::new(BTreeSet::new()),
            retired_identities: std::sync::Mutex::new(BTreeSet::new()),
            snapshot_contexts: std::sync::Mutex::new(Vec::new()),
            retirements: std::sync::Mutex::new(BTreeMap::new()),
            remote_put_tracking_complete: true,
        })
    }

    async fn empty_membership_store() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .with_priority(10)
            .mount(&server)
            .await;
        mock_empty_listing(&server).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn runtime_registration_stale_removal_cannot_delete_replacement_tree() {
        let _credentials = Credentials::local();
        let server = empty_membership_store().await;
        let root = tempfile::tempdir().unwrap();
        let manager = Arc::new(IndexManager::new(root.path()));
        manager.create_tenant("docs").unwrap();
        let marker = root.path().join("docs/replacement-marker");
        std::fs::write(&marker, "no document has been acknowledged").unwrap();
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(2);
        let old = Arc::new(pending_upload(&cfg));
        old.writable.store(false, Ordering::Release);
        old.stopped.store(true, Ordering::Release);
        {
            let mut journal = old.journal.lock().await;
            *journal = Journal::fresh("unique-docs", &cfg.prefix);
        }
        let replacement = Arc::new(pending_upload(&cfg));
        let log = membership_log(cfg, replacement);
        let _ = log
            .perform_remove(&manager, &HaIndexContext { upload: old })
            .await;
        assert!(
            marker.exists(),
            "stale removal deleted a replacement generation's tree"
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "stale removal touched S3 before rejecting its generation"
        );
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn runtime_registration_promotion_rechecks_generation_after_gate_wait() {
        let _credentials = Credentials::local();
        let server = empty_membership_store().await;
        let root = tempfile::tempdir().unwrap();
        let manager = Arc::new(IndexManager::new(root.path()));
        manager.create_tenant("docs").unwrap();
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(2);
        let old = Arc::new(pending_upload(&cfg));
        old.writable.store(false, Ordering::Release);
        *old.journal.lock().await = Journal::fresh("unique-docs", &cfg.prefix);
        let log = membership_log(cfg.clone(), Arc::clone(&old));
        let gate = old.apply_gate.lock().await;
        let owner = Arc::clone(&log);
        let manager_copy = Arc::clone(&manager);
        let promotion = tokio::spawn(async move { owner.promote(&manager_copy, "docs", 1).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while Arc::strong_count(&old) < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        old.stopped.store(true, Ordering::Release);
        old.ready.store(false, Ordering::Release);
        log.indexes
            .write()
            .unwrap()
            .insert("docs".into(), Arc::new(pending_upload(&cfg)));
        drop(gate);
        assert!(
            !matches!(promotion.await.unwrap(), Ok(true)),
            "a removed generation claimed a promotion after waiting for the apply gate"
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "stale promotion touched S3 before rejecting its generation"
        );
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn runtime_registration_stopped_current_removal_remains_retryable() {
        let _credentials = Credentials::local();
        let server = empty_membership_store().await;
        let root = tempfile::tempdir().unwrap();
        let manager = Arc::new(IndexManager::new(root.path()));
        manager.create_tenant("docs").unwrap();
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(2);
        let upload = Arc::new(pending_upload(&cfg));
        upload.stopped.store(true, Ordering::Release);
        upload.ready.store(false, Ordering::Release);
        upload.writable.store(false, Ordering::Release);
        *upload.journal.lock().await = Journal::fresh("unique-docs", &cfg.prefix);
        let log = membership_log(cfg, Arc::clone(&upload));
        assert!(matches!(
            log.perform_remove(&manager, &HaIndexContext { upload })
                .await
                .unwrap(),
            RemovalOutcome::Removed
        ));
        assert!(!root.path().join("docs").exists());
        assert!(!log.contains_index("docs"));
        manager.graceful_shutdown().await;
    }

    fn trim_pin(manager: &IndexManager) -> HaIndexWorkGuard {
        use crate::index::manager::publication;
        let target = publication::PublicationTarget::new("docs").unwrap();
        let epoch = publication::capture_publication_epoch(&manager.base_path, &target).unwrap();
        HaIndexWorkGuard {
            _admission: Arc::new(
                publication::try_validate_publication_epoch_admission(
                    &manager.base_path,
                    &target,
                    epoch,
                )
                .unwrap(),
            ),
        }
    }

    pub(super) fn pending_upload(config: &HaLogConfig) -> IndexUpload {
        let entry = OpLogEntry {
            seq: 1,
            timestamp_ms: 1,
            node_id: "writer".into(),
            tenant_id: "docs".into(),
            op_type: "delete".into(),
            payload: serde_json::json!({"objectID": "deleted"}),
        };
        let cursor = Cursor::default();
        let object = LogObject::new(
            "docs",
            "unique-docs",
            &cursor,
            vec![entry],
            "test-writer",
            0,
        )
        .unwrap();
        IndexUpload {
            config: config.clone(),
            registration: std::sync::RwLock::new(IndexRegistration {
                tenant_id: "docs".into(),
                identity: "unique-docs".into(),
                bucket: config.s3.bucket_name.clone(),
                region: config.s3.region.clone(),
                prefix: config.prefix.clone(),
                snapshots: false,
            }),
            generation: uuid::Uuid::new_v4(),
            registered_at_ms: std::sync::atomic::AtomicI64::new(
                chrono::Utc::now().timestamp_millis(),
            ),
            ready: std::sync::atomic::AtomicBool::new(true),
            stopped: std::sync::atomic::AtomicBool::new(false),
            workers: std::sync::Mutex::new(Vec::new()),
            removal: Mutex::new(None),
            end_check: std::sync::Mutex::new(end_check::EndCheck::default()),
            replay_pending: Mutex::new(None),
            promotion_attempts: AtomicU64::new(0),
            promotion_permit: std::sync::Mutex::new(None),
            journal: Mutex::new(Journal {
                format: 1,
                identity: "unique-docs".into(),
                prefix: config.prefix.clone(),
                pending_wire: Some(serde_json::to_string(&object).unwrap()),
                pending: Some(object),
                cursor,
                role: Role::Writer,
                own_writer_id: "test-writer".into(),
                leadership: Leadership::default(),
                promotion_intent: None,
                promotion_plan: None,
                promotion_slots_lost: 0,
                takeover_slot: None,
                applied_at_ms: 0,
                max_task_number: 0,
                requires_legacy_reconcile: false,
            }),
            confirmed: AtomicU64::new(0),
            writable: std::sync::atomic::AtomicBool::new(true),
            apply_gate: Arc::new(Mutex::new(())),
            read_frontier: Default::default(),
            probe_serial: Mutex::new(()),
            probe_request: tokio::sync::Notify::new(),
            probe_progress: tokio::sync::Notify::new(),
            probe_force: Default::default(),
            wake: tokio::sync::Notify::new(),
            committed_wake: tokio::sync::Notify::new(),
            stop_wake: tokio::sync::Notify::new(),
            held: std::sync::Mutex::new(None),
            superseded: std::sync::atomic::AtomicBool::new(false),
            held_wake: tokio::sync::Notify::new(),
            #[cfg(test)]
            idle_stages: Default::default(),
            #[cfg(test)]
            before_upload_wait: Default::default(),
            #[cfg(test)]
            on_committed_notification: Default::default(),
            before_probe_use: Default::default(),
            before_probe_read: Default::default(),
            verified_snapshot: std::sync::Mutex::new(None),
            snapshot_archive_size: Default::default(),
            task_progress: std::sync::Mutex::new(task_numbers::ReplayProgress::default()),
            admission_waiters: tokio::sync::Semaphore::new(pipeline::MAX_ADMISSION_WAITERS),
            retired: std::sync::atomic::AtomicBool::new(false),
            snapshot_lifetime: Arc::new(tokio::sync::RwLock::new(())),
            snapshot_capture: Arc::new(Mutex::new(())),
            snapshot_failures: Default::default(),
            last_confirmed: Default::default(),
            applied: AtomicU64::new(0),
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn slice2_takeover_fences_without_confirming_unlogged_local_source() {
        let _credentials = Credentials::local();
        let root = tempfile::tempdir().unwrap();
        let manager = Arc::new(IndexManager::new(root.path()));
        manager.create_tenant("docs").unwrap();
        let task = manager
            .add_documents_durable(
                "docs",
                vec![Document::from_json(
                    &serde_json::json!({"objectID":"local-only","marker":"unlogged"}),
                )
                .unwrap()],
            )
            .await
            .unwrap();
        manager.wait_for_write_durable(&task.id).await.unwrap();
        let config = config("http://127.0.0.1:9");
        let upload = pending_upload(&config);
        let mut takeover = LogObject::new(
            "docs",
            "unique-docs",
            &Cursor::default(),
            vec![],
            "new-writer",
            1,
        )
        .unwrap();
        takeover.record_type = "takeover".into();
        let wire = serde_json::to_vec(&takeover).unwrap();
        let journal = upload.journal.lock().await;
        let pending = journal.pending_wire.clone();
        assert!(fencing::fence_takeover(&manager, "docs", &upload, &journal, &wire).unwrap());
        assert_eq!(upload.confirmed.load(Ordering::Acquire), 0);
        assert_eq!(journal.cursor.source_seq, 0);
        assert_eq!(journal.pending_wire, pending);
        assert_eq!(
            manager
                .get_existing_oplog("docs")
                .unwrap()
                .unwrap()
                .committed_seq()
                .unwrap(),
            Some(1)
        );
        assert!(!upload.writable.load(Ordering::Acquire));
        assert!(upload.held.lock().unwrap().is_some());
        assert!(root.path().join(".ha-rebuild-docs.json").exists());
        drop(journal);
        manager.graceful_shutdown().await;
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
    async fn slice2_local_trim_respects_all_three_sequence_bounds_and_active_segment() {
        for (committed, uploaded, snapshot) in [(1, 3, 3), (3, 1, 3), (3, 3, 1)] {
            let tmp = tempfile::tempdir().unwrap();
            let manager = IndexManager::new(tmp.path());
            manager.create_tenant("docs").unwrap();
            for number in 1..=3 {
                manager
                    .add_documents_durable(
                        "docs",
                        vec![Document::from_json(
                            &serde_json::json!({"objectID": number.to_string()}),
                        )
                        .unwrap()],
                    )
                    .await
                    .unwrap();
                if number < 3 {
                    manager
                        .get_oplog("docs")
                        .unwrap()
                        .rotate_segment_for_test()
                        .unwrap();
                }
            }
            let upload = pending_upload(&config("http://127.0.0.1:1"));
            upload.journal.lock().await.cursor.source_seq = uploaded;
            upload.confirmed.store(uploaded, Ordering::Release);
            *upload.verified_snapshot.lock().unwrap() = Some((
                "verified".into(),
                SnapshotNote {
                    format: 1,
                    tenant_id: "docs".into(),
                    index_identity: "unique-docs".into(),
                    cursor: Cursor {
                        source_seq: snapshot,
                        ..Default::default()
                    },
                    floor: 0,
                    snapshot_key: String::new(),
                    snapshot_sha256: String::new(),
                    promotion_number: 0,
                    writer_id: String::new(),
                },
            ));
            crate::index::oplog::write_committed_seq(&tmp.path().join("docs"), committed).unwrap();
            local_trim::trim(&manager, "docs", &upload, trim_pin(&manager))
                .await
                .unwrap();
            let oplog = manager.get_oplog("docs").unwrap();
            assert_eq!(oplog.ha_trim_limit(), 1);
            let remaining: Vec<_> = std::fs::read_dir(tmp.path().join("docs/oplog"))
                .unwrap()
                .filter_map(|e| {
                    let p = e.unwrap().path();
                    (p.extension().is_some_and(|e| e == "jsonl")).then_some(p)
                })
                .collect();
            assert_eq!(remaining.len(), 2);
            crate::index::oplog::write_committed_seq(&tmp.path().join("docs"), 3).unwrap();
            upload.journal.lock().await.cursor.source_seq = 3;
            upload.confirmed.store(3, Ordering::Release);
            upload
                .verified_snapshot
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .1
                .cursor
                .source_seq = 3;
            local_trim::trim(&manager, "docs", &upload, trim_pin(&manager))
                .await
                .unwrap();
            assert_eq!(oplog.ha_trim_limit(), 3);
            assert_eq!(
                std::fs::read_dir(tmp.path().join("docs/oplog"))
                    .unwrap()
                    .filter(|e| e
                        .as_ref()
                        .unwrap()
                        .path()
                        .extension()
                        .is_some_and(|e| e == "jsonl"))
                    .count(),
                1
            );
            manager.graceful_shutdown().await;
        }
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
        let started = std::time::Instant::now();
        let outcome = upload_once(&manager, &cfg, "docs", &upload).await;
        let requests = server.received_requests().await.unwrap();
        assert!(
            !outcome.unwrap(),
            "elapsed={:?}, requests={requests:?}",
            started.elapsed()
        );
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
        let state_file = tmp.path().join("docs").join(STATE_FILE);
        let original = std::fs::read(&state_file).unwrap();
        cfg.prefix = "another-prefix".into();
        let log = HaLog::start(&manager, cfg).await.unwrap();
        let state = log.status("docs").await.unwrap();
        assert_eq!(state["state"], "needs_rebuild");
        assert_eq!(state["writable"], false);
        assert!(log.admit("docs").is_err());
        assert_eq!(std::fs::read(&state_file).unwrap(), original);
        assert!(server.received_requests().await.unwrap().is_empty());
        manager.graceful_shutdown().await;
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
                assert!(
                    !result.unwrap(),
                    "own={own}, requests={:?}",
                    server.received_requests().await
                );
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
            indexes: std::sync::RwLock::new(BTreeMap::from([("docs".into(), upload)])),
            registration_gate: Mutex::new(()),
            suppressed_bootstrap: std::sync::Mutex::new(BTreeSet::new()),
            retired_identities: std::sync::Mutex::new(BTreeSet::new()),
            snapshot_contexts: std::sync::Mutex::new(Vec::new()),
            retirements: std::sync::Mutex::new(BTreeMap::new()),
            remote_put_tracking_complete: true,
            workers: std::sync::Mutex::new(Vec::new()),
        };
        let mut bound = manager.get_task(&task.id).unwrap();
        bound.ha_registration_generation = Some(log.index_upload("docs").unwrap().generation);
        manager.insert_task_for_test(bound);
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
            indexes: std::sync::RwLock::new(BTreeMap::from([("docs".into(), upload.clone())])),
            registration_gate: Mutex::new(()),
            suppressed_bootstrap: std::sync::Mutex::new(BTreeSet::new()),
            retired_identities: std::sync::Mutex::new(BTreeSet::new()),
            snapshot_contexts: std::sync::Mutex::new(Vec::new()),
            retirements: std::sync::Mutex::new(BTreeMap::new()),
            remote_put_tracking_complete: true,
            workers: std::sync::Mutex::new(Vec::new()),
        };
        let mut bound = manager.get_task(&task.id).unwrap();
        bound.ha_registration_generation = Some(log.index_upload("docs").unwrap().generation);
        manager.insert_task_for_test(bound);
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
            let started = std::time::Instant::now();
            cfg.create("log/id/1", b"body")
                .await
                .unwrap_or_else(|error| {
                    panic!(
                        "rotation={key}, elapsed={:?}, error={error}",
                        started.elapsed()
                    )
                });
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
    #[serial_test::serial]
    async fn pipeline_ha_uploader_waits_for_published_ceiling_before_creating_slot() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let oplog = manager.get_or_create_oplog_result("docs").unwrap();
        oplog.enable_ha_append_checks().unwrap();
        oplog
            .append_batch(&[("delete".into(), serde_json::json!({"objectID":"one"}))])
            .unwrap();
        // Deterministically hold the exact interval after durable watermark
        // persistence and before advance_committed_seq publishes its ceiling.
        crate::index::oplog::write_committed_seq(&root.path().join("docs"), 1).unwrap();
        assert_eq!(oplog.ha_upload_ceiling(), 0);
        let cfg = config(&server.uri());
        let upload = pending_upload(&cfg);
        {
            let mut journal = upload.journal.lock().await;
            journal.pending = None;
            journal.pending_wire = None;
        }
        assert!(!upload_once(&manager, &cfg, "docs", &upload).await.unwrap());
        assert!(server.received_requests().await.unwrap().is_empty());
        assert_eq!(upload.confirmed.load(Ordering::Acquire), 0);
        assert!(upload.held.lock().unwrap().is_none());
        let mut permit = oplog.acquire_finalization().await.unwrap();
        permit.advance_committed_seq(1, [1]).unwrap();
        permit.mark_safe();
        drop(permit);
        assert!(!upload_once(&manager, &cfg, "docs", &upload).await.unwrap());
        assert_eq!(upload.confirmed.load(Ordering::Acquire), 1);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method.as_str(), "PUT");
        let stored: LogObject = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(stored.entries.len(), 1);
        assert_eq!(stored.entries[0].payload["objectID"], "one");
        manager.graceful_shutdown().await;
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
        std::fs::create_dir(&path).unwrap();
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

    #[tokio::test]
    #[serial_test::serial]
    async fn slice4_lock_recovery_survives_cancelled_http_waiter() {
        use crate::index::manager::publication;
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        mock_persistent_log(&server).await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(2);
        manager.enable_ha_log(cfg).await.unwrap();
        manager.get_or_load("docs").unwrap();
        let log = Arc::clone(manager.ha_log().unwrap());
        let context = log.index_context("docs").unwrap();
        let pin = context.pin(&manager, &log).unwrap();
        let generation = context.upload.generation;
        let owner = Arc::clone(&manager);
        let recover = Arc::clone(&log);
        let waiter = tokio::spawn(async move {
            recover
                .recover_client_writer_lock(&owner, "docs", generation)
                .await
        });
        let target = publication::PublicationTarget::new("docs").unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !publication::publication_admission_is_fenced(root.path(), &target) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(manager.loaded_tenant_ids(), vec!["docs"]);
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        drop(pin);
        tokio::time::timeout(Duration::from_secs(3), async {
            while !manager.loaded_tenant_ids().is_empty()
                || publication::publication_admission_is_fenced(root.path(), &target)
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        manager.get_or_load("docs").unwrap();
        assert_eq!(manager.loaded_tenant_ids(), vec!["docs"]);
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn slice4_lock_recovery_does_not_quiesce_a_different_generation() {
        use crate::index::manager::publication;
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        mock_persistent_log(&server).await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(2);
        manager.enable_ha_log(cfg).await.unwrap();
        manager.get_or_load("docs").unwrap();
        let log = manager.ha_log().unwrap();
        let context = log.index_context("docs").unwrap();
        let workers = context.upload.workers.lock().unwrap().len();
        assert!(matches!(
            log.recover_client_writer_lock(&manager, "docs", uuid::Uuid::new_v4())
                .await,
            Err(FlapjackError::WriteAckTimeout)
        ));
        assert_eq!(manager.loaded_tenant_ids(), vec!["docs"]);
        assert_eq!(context.upload.workers.lock().unwrap().len(), workers);
        let target = publication::PublicationTarget::new("docs").unwrap();
        assert!(!publication::publication_admission_is_fenced(
            root.path(),
            &target
        ));
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn slice4_lock_recovery_retires_completed_worker_handles() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        mock_persistent_log(&server).await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(2);
        manager.enable_ha_log(cfg).await.unwrap();
        let log = manager.ha_log().unwrap();
        let context = log.index_context("docs").unwrap();
        let original_workers = context.upload.workers.lock().unwrap().len();
        for _ in 0..3 {
            manager.get_or_load("docs").unwrap();
            assert!(matches!(
                log.recover_client_writer_lock(&manager, "docs", context.upload.generation)
                    .await,
                Err(FlapjackError::IndexPaused(_))
            ));
            tokio::task::yield_now().await;
        }
        assert!(
            context.upload.workers.lock().unwrap().len() <= original_workers + 1,
            "completed recovery handles must not accumulate on each failed write"
        );
        manager.graceful_shutdown().await;
    }
    #[tokio::test]
    #[serial_test::serial]
    async fn slice4_startup_replays_deferred_metadata_before_runtime_ha_installation() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        mock_persistent_log(&server).await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(2);
        manager.enable_ha_log(cfg).await.unwrap();
        assert!(manager
            .ha_log()
            .unwrap()
            .promote(&manager, "docs", 1)
            .await
            .unwrap());
        let receipt = manager.append_ha_metadata_row("docs","task_docs_unacknowledged","save_rule",
            serde_json::json!({"objectID":"deferred","consequence":{"userData":{"marker":"must-replay"}}}),None).await.unwrap();
        assert_eq!(
            manager
                .get_oplog("docs")
                .unwrap()
                .committed_seq()
                .unwrap()
                .unwrap_or(0),
            0
        );
        assert!(!root.path().join("docs/rules.json").exists());
        drop(receipt);
        manager.graceful_shutdown().await;
        drop(manager);
        let reopened = IndexManager::new(root.path());
        assert!(
            reopened.ha_log().is_none(),
            "reproduce the real startup before runtime installation"
        );
        reopened.get_or_load("docs").unwrap();
        assert_eq!(
            reopened.get_oplog("docs").unwrap().committed_seq().unwrap(),
            Some(1)
        );
        let rules =
            crate::index::rules::RuleStore::load(&root.path().join("docs/rules.json")).unwrap();
        assert_eq!(
            rules.get("deferred").unwrap().consequence.user_data,
            Some(serde_json::json!({"marker":"must-replay"}))
        );
        reopened.graceful_shutdown().await;
    }

    #[tokio::test]
    async fn slice4_evicted_committed_settings_task_cannot_be_reported_failed() {
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let settings = crate::index::settings::IndexSettings {
            hits_per_page: 7,
            ..Default::default()
        };
        let payload = serde_json::to_value(&settings).unwrap();
        let mut receipt = manager
            .append_ha_metadata_row(
                "docs",
                "task_docs_completed",
                "settings",
                payload.clone(),
                None,
            )
            .await
            .unwrap();
        let row = receipt.read_entry().unwrap();
        crate::index::ha_log::metadata::Plan::prepare(
            &root.path().join("docs"),
            "settings",
            &payload,
        )
        .unwrap()
        .apply(&manager, "docs")
        .unwrap();
        receipt.commit_effect().unwrap();
        drop(receipt);
        let mut completed = TaskInfo::new("task_docs_completed".into(), 100, 1);
        completed.status = TaskStatus::Succeeded;
        completed.committed_oplog_seqs = Some(Arc::from([row.seq]));
        manager.insert_task_for_test(completed.clone());
        let mut client = TaskInfo::new("task_docs_client".into(), 101, 1);
        client.status = TaskStatus::Processing;
        manager.insert_task_for_test(client.clone());
        manager
            .finish_ha_settings_locally(
                &completed.id,
                &client.id,
                std::future::ready(Err(FlapjackError::Io("later worker failure".into()))),
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            manager.get_task(&client.id).unwrap().committed_oplog_seqs,
            completed.committed_oplog_seqs,
            "a worker error cannot override a completed row certificate"
        );
        manager.insert_task_for_test(client.clone());
        manager.evict_old_tasks("docs", 0);
        assert!(
            manager.get_task(&completed.id).is_err(),
            "fixture must evict the terminal task"
        );
        assert_eq!(
            manager.get_oplog("docs").unwrap().committed_seq().unwrap(),
            Some(row.seq)
        );
        assert_eq!(
            crate::index::settings::IndexSettings::load(root.path().join("docs/settings.json"))
                .unwrap()
                .hits_per_page,
            7
        );
        assert!(manager.finish_ha_settings_locally(&completed.id,&client.id,std::future::pending(),None).await.is_ok(),
            "a missing terminal task after its committed row must not turn client completion into Failed");
        assert!(!matches!(
            manager.get_task(&client.id).unwrap().status,
            TaskStatus::Failed(_)
        ));
        manager.graceful_shutdown().await;
    }
    #[tokio::test]
    async fn slice4_processing_settings_worker_exit_holds_only_its_captured_generation() {
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        let cfg = config("http://127.0.0.1:1");
        let original = HaIndexContext {
            upload: Arc::new(pending_upload(&cfg)),
        };
        let replacement = HaIndexContext {
            upload: Arc::new(pending_upload(&cfg)),
        };
        for (numeric, context) in [(100, &replacement), (102, &original)] {
            let mut source = TaskInfo::new(format!("task_docs_source_{numeric}"), numeric, 1);
            source.status = TaskStatus::Processing;
            source.ha_registration_generation = Some(original.generation());
            let client = TaskInfo::new(format!("task_docs_client_{numeric}"), numeric + 1, 1);
            manager.insert_task_for_test(source.clone());
            manager.insert_task_for_test(client.clone());
            manager
                .finish_ha_settings_locally(
                    &source.id,
                    &client.id,
                    std::future::ready(Err(FlapjackError::Io("worker panicked".into()))),
                    Some(context),
                )
                .await
                .unwrap();
            let settled = manager.get_task(&source.id).unwrap();
            assert_eq!(settled.status, TaskStatus::Succeeded);
            assert!(settled.committed_oplog_seqs.is_none());
            assert!(manager
                .get_task(&client.id)
                .unwrap()
                .committed_oplog_seqs
                .is_none());
            assert!(replacement.upload.held.lock().unwrap().is_none());
        }
        assert!(original.upload.held.lock().unwrap().is_some());
        manager.graceful_shutdown().await;
    }
    #[tokio::test]
    #[serial_test::serial]
    async fn slice4_a4_deferred_clear_reopens_before_runtime_ha_installation() {
        let _credentials = Credentials::local();
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        manager
            .add_documents_durable(
                "docs",
                vec![Document::from_json(
                    &serde_json::json!({"objectID":"old","marker":"before-clear"}),
                )
                .unwrap()],
            )
            .await
            .unwrap();
        let settings = crate::index::settings::IndexSettings {
            hits_per_page: 7,
            ..Default::default()
        };
        settings
            .save(root.path().join("docs/settings.json"))
            .unwrap();
        metadata::Plan::prepare(
            &root.path().join("docs"),
            "save_rule",
            &serde_json::json!({"objectID":"kept-rule","consequence":{}}),
        )
        .unwrap()
        .apply(&manager, "docs")
        .unwrap();
        metadata::Plan::prepare(&root.path().join("docs"), "save_synonym",
            &serde_json::json!({"objectID":"kept-synonym","type":"synonym","synonyms":["oak","tree"]})).unwrap().apply(&manager,"docs").unwrap();
        std::fs::create_dir_all(root.path().join("docs/vectors")).unwrap();
        std::fs::write(
            root.path().join("docs/vectors/old-record-data"),
            b"must be cleared",
        )
        .unwrap();
        // This row has synced, but its effect/watermark has not. No clear was acknowledged.
        let mut receipt = manager
            .append_ha_metadata_row(
                "docs",
                "task_docs_unacknowledged",
                "clear_index",
                serde_json::json!({"index_name":"docs"}),
                None,
            )
            .await
            .unwrap();
        let sequence = receipt.read_entry().unwrap().seq;
        drop(receipt);
        // Startup has durable HA evidence before the runtime owner is installed.
        std::fs::write(root.path().join("docs").join(STATE_FILE), b"{}").unwrap();
        manager.graceful_shutdown().await;
        drop(manager);
        let reopened = IndexManager::new(root.path());
        assert!(reopened.ha_log().is_none());
        reopened.get_or_load("docs").unwrap();
        assert!(
            reopened.get_document("docs", "old").unwrap().is_none(),
            "a synced clear_index row must clear documents before advancing its watermark"
        );
        assert_eq!(
            reopened.get_oplog("docs").unwrap().committed_seq().unwrap(),
            Some(sequence)
        );
        assert_eq!(
            crate::index::settings::IndexSettings::load(root.path().join("docs/settings.json"))
                .unwrap()
                .hits_per_page,
            7
        );
        assert!(
            crate::index::rules::RuleStore::load(&root.path().join("docs/rules.json"))
                .unwrap()
                .get("kept-rule")
                .is_some()
        );
        assert!(root.path().join("docs/synonyms.json").is_file());
        assert!(!root.path().join("docs/vectors").exists());
        assert!(root.path().join("docs/oplog").is_dir());
        assert!(crate::index::version_store::VersionStore::database_path(
            &root.path().join("docs")
        )
        .is_file());
        reopened.graceful_shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn slice4_a4_resolved_partial_upsert_replays_twice_without_incrementing_again() {
        let _credentials = Credentials::local();
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let row = OpLogEntry {
            seq: 1,
            timestamp_ms: 1,
            node_id: "fixture".into(),
            tenant_id: "docs".into(),
            op_type: "upsert".into(),
            payload: serde_json::json!({"objectID":"one","body":{"_id":"one","counter":2}}),
        };
        manager
            .replay_ha_entries("docs", std::slice::from_ref(&row))
            .await
            .unwrap();
        manager
            .replay_ha_entries("docs", std::slice::from_ref(&row))
            .await
            .unwrap();
        assert_eq!(
            manager
                .get_document("docs", "one")
                .unwrap()
                .unwrap()
                .to_json()["counter"]
                .as_f64(),
            Some(2.0)
        );
        assert_eq!(
            manager
                .get_oplog("docs")
                .unwrap()
                .read_since(0)
                .unwrap()
                .len(),
            1
        );
        manager.graceful_shutdown().await;
    }
    #[cfg(feature = "vector-search")]
    #[tokio::test]
    #[serial_test::serial]
    async fn slice4_a4_live_clear_removes_vectors_and_later_write_reopens_cleanly() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        mock_persistent_log(&server).await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        // Manual vectors are indexed only for configured embedders. Provision
        // this userProvided schema before enabling HA; clear must preserve it.
        crate::index::settings::IndexSettings {
            embedders: Some(
                serde_json::from_value(serde_json::json!({
                    "default":{"source":"userProvided","dimensions":3}
                }))
                .unwrap(),
            ),
            ..Default::default()
        }
        .save(root.path().join("docs/settings.json"))
        .unwrap();
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(2);
        cfg.ack_timeout = Duration::from_secs(5);
        manager.enable_ha_log(cfg).await.unwrap();
        assert!(manager
            .ha_log()
            .unwrap()
            .promote(&manager, "docs", 1)
            .await
            .unwrap());
        manager
            .add_documents_durable(
                "docs",
                vec![Document::from_json(&serde_json::json!({
                    "objectID":"old","marker":"before-clear","_vectors":{"default":[1.0,0.0,0.0]}
                }))
                .unwrap()],
            )
            .await
            .unwrap();
        assert!(manager
            .get_vector_index("docs")
            .unwrap()
            .read()
            .unwrap()
            .get("old")
            .unwrap()
            .is_some());
        let clear = manager
            .enqueue_ha_metadata(
                "docs",
                "clear_index",
                serde_json::json!({"index_name":"docs"}),
                None,
            )
            .await
            .unwrap();
        manager.wait_for_write_durable(&clear.id).await.unwrap();
        assert!(manager.get_document("docs", "old").unwrap().is_none());
        assert!(manager.get_vector_index("docs").is_none());
        assert!(!root.path().join("docs/vectors").exists());
        manager
            .add_documents_durable(
                "docs",
                vec![Document::from_json(&serde_json::json!({
                    "objectID":"new","marker":"after-clear","_vectors":{"default":[0.0,1.0,0.0]}
                }))
                .unwrap()],
            )
            .await
            .unwrap();
        let vectors = manager.get_vector_index("docs").unwrap();
        assert!(vectors.read().unwrap().get("old").unwrap().is_none());
        assert!(vectors.read().unwrap().get("new").unwrap().is_some());
        manager.graceful_shutdown().await;
        drop(manager);
        let reopened = IndexManager::new(root.path());
        reopened.get_or_load("docs").unwrap();
        assert!(reopened.get_document("docs", "old").unwrap().is_none());
        assert!(reopened.get_document("docs", "new").unwrap().is_some());
        let vectors = reopened.get_vector_index("docs").unwrap();
        assert!(vectors.read().unwrap().get("old").unwrap().is_none());
        assert!(vectors.read().unwrap().get("new").unwrap().is_some());
        reopened.graceful_shutdown().await;
    }
    #[tokio::test]
    #[serial_test::serial]
    async fn slice4_a5_no_row_task_is_published_on_its_issuing_engine() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        mock_persistent_log(&server).await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(2);
        cfg.ack_timeout = Duration::from_secs(5);
        manager.enable_ha_log(cfg).await.unwrap();
        let log = manager.ha_log().unwrap();
        assert!(log.promote(&manager, "docs", 1).await.unwrap());
        let before = log
            .index_upload("docs")
            .unwrap()
            .journal
            .lock()
            .await
            .cursor
            .clone();
        let task = manager.make_noop_task("docs").unwrap();
        let client = manager
            .ha_client_task(Some("docs"), &task.numeric_id.to_string())
            .unwrap();
        assert!(log.task_published(&client).unwrap());
        assert_eq!(client.committed_oplog_seqs.as_deref(), Some(&[][..]));
        assert_eq!(
            log.index_upload("docs")
                .unwrap()
                .journal
                .lock()
                .await
                .cursor,
            before
        );
        manager.graceful_shutdown().await;
    }
    #[tokio::test]
    #[serial_test::serial]
    async fn slice4_a5_counter_after_replay_and_promotion_exceeds_observed_numbers() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        mock_persistent_log(&server).await;
        let original_root = tempfile::tempdir().unwrap();
        let original = IndexManager::new(original_root.path());
        original.create_tenant("docs").unwrap();
        let mut cfg = config(&server.uri());
        cfg.io_timeout = Duration::from_secs(2);
        cfg.ack_timeout = Duration::from_secs(5);
        original.enable_ha_log(cfg.clone()).await.unwrap();
        assert!(original
            .ha_log()
            .unwrap()
            .promote(&original, "docs", 1)
            .await
            .unwrap());
        let (cursor, writer) = {
            let upload = original.ha_log().unwrap().index_upload("docs").unwrap();
            let journal = upload.journal.lock().await;
            (journal.cursor.clone(), journal.leadership.writer_id.clone())
        };
        original.graceful_shutdown().await;
        drop(original);
        // A replayed number can exceed this process's start-time seed. The
        // encoded frame is tolerated by old readers, so the baseline test
        // exercises the real allocator defect instead of failing to compile.
        let observed = chrono::Utc::now().timestamp_millis() + 600_000;
        let entry = OpLogEntry {
            seq: 1,
            timestamp_ms: 1,
            node_id: "fixture".into(),
            tenant_id: "docs".into(),
            op_type: "upsert".into(),
            payload: serde_json::json!({
                "objectID":"future", "body":{"objectID":"future","marker":"replayed"},
                "_flapjack_ha_task":{"number":observed,"ordinal":0,"total":1,"eligible":true}
            }),
        };
        let object =
            LogObject::new("docs", "unique-docs", &cursor, vec![entry], &writer, 1).unwrap();
        cfg.create(
            &log_key("unique-docs", object.slot),
            &serde_json::to_vec(&object).unwrap(),
        )
        .await
        .unwrap();
        let next_root = tempfile::tempdir().unwrap();
        let next = IndexManager::new(next_root.path());
        next.create_tenant("docs").unwrap();
        next.enable_ha_log(cfg).await.unwrap();
        assert!(next
            .ha_log()
            .unwrap()
            .promote(&next, "docs", 2)
            .await
            .unwrap());
        let request_started = chrono::Utc::now().timestamp_millis();
        let task = next
            .add_documents_durable(
                "docs",
                vec![Document::from_json(&serde_json::json!({
                    "objectID":"after", "marker":"accepted"
                }))
                .unwrap()],
            )
            .await
            .unwrap();
        assert!(
            task.numeric_id > observed,
            "new writer reused the replayed numeric range: {} <= {}",
            task.numeric_id,
            observed
        );
        assert!(task.numeric_id >= request_started);
        assert!(next.get_document("docs", "future").unwrap().is_some());
        next.graceful_shutdown().await;
    }
    pub(crate) async fn capture_writer_fixture(
        root: &Path,
    ) -> (MockServer, Arc<IndexManager>, Arc<HaLog>) {
        capture_named_writer_fixture(root, "docs").await
    }

    pub(crate) async fn capture_named_writer_fixture(
        root: &Path,
        tenant: &str,
    ) -> (MockServer, Arc<IndexManager>, Arc<HaLog>) {
        let server = MockServer::start().await;
        mock_persistent_log(&server).await;
        let manager = IndexManager::new(root);
        manager.create_tenant(tenant).unwrap();
        let mut cfg = config(&server.uri());
        cfg.identities = BTreeMap::from([(tenant.into(), "unique-docs".into())]);
        cfg.io_timeout = Duration::from_secs(2);
        cfg.ack_timeout = Duration::from_secs(5);
        cfg.pipeline = pipeline_from_env().unwrap();
        manager.enable_ha_log(cfg).await.unwrap();
        let log = Arc::clone(manager.ha_log().unwrap());
        assert!(log.promote(&manager, tenant, 1).await.unwrap());
        manager
            .add_documents_durable(
                tenant,
                vec![
                    Document::from_json(&serde_json::json!({"objectID":"seed","marker":"kept"}))
                        .unwrap(),
                ],
            )
            .await
            .unwrap();
        assert!(manager.wait_for_pending_tasks(Duration::from_secs(5)).await);
        (server, manager, log)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn snapshot_capture_promotion_and_writer_refresh_wait_only_for_capture_hold() {
        let _credentials = Credentials::local();
        let source_root = tempfile::tempdir().unwrap();
        let (_server, source, source_log) = capture_writer_fixture(source_root.path()).await;
        let follower_root = tempfile::tempdir().unwrap();
        let follower = IndexManager::new(follower_root.path());
        follower.create_tenant("docs").unwrap();
        follower
            .enable_ha_log(source_log.config.clone())
            .await
            .unwrap();
        let follower_log = Arc::clone(follower.ha_log().unwrap());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while follower_log.status("docs").await.unwrap()["source_seq"]
            .as_u64()
            .unwrap()
            < 1
        {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for (manager, log, root, number) in [
            (&source, &source_log, source_root.path(), 2),
            (&follower, &follower_log, follower_root.path(), 3),
        ] {
            let context = log.index_context("docs").unwrap();
            let (entered, reached) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel();
            let released = std::sync::Mutex::new(released);
            let _hook = crate::index::snapshot::set_ha_copy_hook_for_test(
                root.join("docs"),
                Arc::new(move || {
                    entered.send(()).unwrap();
                    released
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(3))
                        .unwrap();
                }),
            );
            let capture = {
                let manager = Arc::clone(manager);
                let log = Arc::clone(log);
                let context = context.clone();
                tokio::spawn(async move {
                    let mut metrics = SnapshotMetrics::default();
                    log.capture_snapshot_context(&manager, &context, &mut metrics)
                        .await
                })
            };
            tokio::task::spawn_blocking(move || reached.recv_timeout(Duration::from_secs(3)))
                .await
                .unwrap()
                .unwrap();
            let started = std::time::Instant::now();
            let promotion = {
                let manager = Arc::clone(manager);
                let log = Arc::clone(log);
                tokio::spawn(async move { log.promote(&manager, "docs", number).await })
            };
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(
                !promotion.is_finished(),
                "promotion escaped capture pin/gate"
            );
            release.send(()).unwrap();
            assert!(tokio::time::timeout(Duration::from_secs(2), promotion)
                .await
                .unwrap()
                .unwrap()
                .unwrap());
            assert!(started.elapsed() < Duration::from_secs(2));
            drop(capture.await.unwrap().unwrap());
            assert!(manager.get_document("docs", "seed").unwrap().is_some());
        }
        source.graceful_shutdown().await;
        follower.graceful_shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn snapshot_capture_wait_allows_refresh_and_rejects_reloaded_oplog_owner() {
        let _credentials = Credentials::local();
        let root = tempfile::tempdir().unwrap();
        let (_server, manager, log) = capture_writer_fixture(root.path()).await;
        let context = log.index_context("docs").unwrap();
        let old = manager.get_oplog("docs").unwrap();
        let held = old.acquire_snapshot().await.unwrap();
        let mut capture = {
            let manager = Arc::clone(&manager);
            let log = Arc::clone(&log);
            let context = context.clone();
            Box::pin(async move {
                let mut metrics = SnapshotMetrics::default();
                log.capture_snapshot_context(&manager, &context, &mut metrics)
                    .await
            })
        };
        // Poll once into the held oplog permit. Probing the capture mutex
        // itself can win its try-lock race and make the capture refuse409.
        assert!(futures::poll!(&mut capture).is_pending());
        let capture = tokio::spawn(capture);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), log.promote(&manager, "docs", 2))
                .await
                .unwrap()
                .unwrap()
        );
        manager.get_or_load("docs").unwrap();
        assert!(!Arc::ptr_eq(&old, &manager.get_oplog("docs").unwrap()));
        drop(held);
        assert!(matches!(
            capture.await.unwrap(),
            Err(FlapjackError::IndexPaused(_))
        ));
        assert!(!old.recovery_required());
        let mut metrics = SnapshotMetrics::default();
        drop(
            log.capture_snapshot_context(&manager, &context, &mut metrics)
                .await
                .unwrap(),
        );
        assert!(manager.get_document("docs", "seed").unwrap().is_some());
        manager.graceful_shutdown().await;
    }

    async fn reset_pending_snapshot_fixture_to_empty_position(context: &HaIndexContext) {
        let mut journal = context.upload.journal.lock().await;
        journal.cursor = Cursor::default();
        journal.leadership = Leadership::default();
        context.upload.record_confirmed(&journal);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn snapshot_capture_staging_panic_releases_every_guard_and_stage() {
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let cfg = config("http://127.0.0.1:9");
        let log = membership_log(cfg.clone(), Arc::new(pending_upload(&cfg)));
        let context = log.index_context("docs").unwrap();
        reset_pending_snapshot_fixture_to_empty_position(&context).await;
        let _hook = crate::index::snapshot::set_ha_copy_hook_for_test(
            root.path().join("docs"),
            Arc::new(|| panic!("deliberate staging panic")),
        );
        let mut metrics = SnapshotMetrics::default();
        let result = log
            .capture_snapshot_context(&manager, &context, &mut metrics)
            .await;
        assert!(matches!(result, Err(FlapjackError::IndexPaused(_))));
        assert!(!manager.get_oplog("docs").unwrap().recovery_required());
        assert!(!std::fs::read_dir(root.path()).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".tmp-ha-export-tree-")));
        drop(
            log.capture_snapshot_context(&manager, &context, &mut metrics)
                .await
                .unwrap(),
        );
        manager.graceful_shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn snapshot_capture_wait_does_not_pin_an_index_against_retirement() {
        let _credentials = Credentials::local();
        let root = tempfile::tempdir().unwrap();
        let (_server, manager, log) = capture_writer_fixture(root.path()).await;
        let context = log.index_context("docs").unwrap();
        let oplog = manager.get_or_create_oplog_result("docs").unwrap();
        // A capture waiting behind a read-only permit owns no publication pin.
        let held = oplog.acquire_snapshot().await.unwrap();
        let lifetime = log.snapshot_lifetime(&context).await.unwrap();
        let mut capture = {
            let log = Arc::clone(&log);
            let manager = Arc::clone(&manager);
            let context = context.clone();
            Box::pin(async move {
                let _lifetime = lifetime;
                let mut metrics = SnapshotMetrics::default();
                log.capture_snapshot_context(&manager, &context, &mut metrics)
                    .await
            })
        };
        // Poll once into the held oplog permit. Probing the capture mutex
        // itself can win its try-lock race and make the capture refuse409.
        assert!(futures::poll!(&mut capture).is_pending());
        let capture = tokio::spawn(capture);
        let outcome = tokio::time::timeout(
            Duration::from_secs(3),
            log.retire_index(&manager, "docs", "unique-docs", ()),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(outcome, RemovalOutcome::Removed));
        assert!(matches!(
            capture.await.unwrap(),
            Err(FlapjackError::IndexPaused(_))
        ));
        drop(held);
        assert!(!root.path().join("docs").exists());
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn snapshot_capture_pending_follower_promotion_is_retryable() {
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let cfg = config("http://127.0.0.1:9");
        let upload = Arc::new(pending_upload(&cfg));
        upload.writable.store(false, Ordering::Release);
        {
            let mut journal = upload.journal.lock().await;
            journal.role = Role::Follower;
            journal.pending = None;
            journal.pending_wire = None;
            journal.promotion_intent = Some(2);
        }
        let log = membership_log(cfg, upload);
        let context = log.index_context("docs").unwrap();
        let result = log
            .capture_snapshot_context(&manager, &context, &mut SnapshotMetrics::default())
            .await;
        assert!(
            matches!(result, Err(FlapjackError::IndexPaused(_))),
            "pending promotion must give up with retryable503, not500"
        );
        assert!(context.upload.apply_gate.try_lock().is_ok());
        assert!(context.pin(&manager, &log).is_ok());
        assert!(!manager.get_oplog("docs").unwrap().recovery_required());
        manager.graceful_shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn snapshot_capture_follower_journal_deadline_releases_gate_and_pin() {
        let previous = std::env::var_os("FLAPJACK_HA_SNAPSHOT_HOLD_MS");
        let _restore = Credentials(vec![("FLAPJACK_HA_SNAPSHOT_HOLD_MS", previous)]);
        std::env::set_var("FLAPJACK_HA_SNAPSHOT_HOLD_MS", "25");
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let cfg = config("http://127.0.0.1:9");
        let upload = Arc::new(pending_upload(&cfg));
        upload.writable.store(false, Ordering::Release);
        let log = membership_log(cfg, Arc::clone(&upload));
        let context = log.index_context("docs").unwrap();
        let mut journal = upload.journal.lock().await;
        journal.pending = None;
        journal.pending_wire = None;
        let mut metrics = SnapshotMetrics::default();
        let result = log
            .capture_snapshot_context(&manager, &context, &mut metrics)
            .await;
        assert!(matches!(result, Err(FlapjackError::IndexPaused(_))));
        assert!(Arc::clone(&upload.apply_gate).try_lock_owned().is_ok());
        assert!(!manager.get_oplog("docs").unwrap().recovery_required());
        drop(journal);
        // The 25 ms budget forces the held-journal failure above; the healthy
        // retry proves cleanup under the normal configured capture budget.
        drop(_restore);
        drop(
            log.capture_snapshot_context(&manager, &context, &mut metrics)
                .await
                .unwrap(),
        );
        manager.graceful_shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn snapshot_capture_rejects_insufficient_space_without_archiving_sparse_vectors() {
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let cfg = config("http://127.0.0.1:9");
        let log = membership_log(cfg.clone(), Arc::new(pending_upload(&cfg)));
        let context = log.index_context("docs").unwrap();
        reset_pending_snapshot_fixture_to_empty_position(&context).await;
        let vectors = root.path().join("docs/vectors");
        std::fs::create_dir(&vectors).unwrap();
        let sparse = vectors.join("index.usearch");
        std::fs::File::create(&sparse)
            .unwrap()
            .set_len(fs2::available_space(root.path()).unwrap() + 2 * 1024 * 1024 * 1024)
            .unwrap();
        let mut metrics = SnapshotMetrics::default();
        let result = log
            .capture_snapshot_context(&manager, &context, &mut metrics)
            .await;
        assert!(
            matches!(&result, Err(FlapjackError::IndexPaused(reason)) if reason.contains("insufficient archive space"))
        );
        assert!(!std::fs::read_dir(root.path()).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".tmp-ha-export-tree-")));
        std::fs::remove_file(sparse).unwrap();
        drop(
            log.capture_snapshot_context(&manager, &context, &mut metrics)
                .await
                .unwrap(),
        );
        manager.graceful_shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    #[serial_test::serial]
    async fn snapshot_capture_permit_wait_is_bounded_without_poisoning_oplog() {
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let cfg = config("http://127.0.0.1:9");
        let upload = Arc::new(pending_upload(&cfg));
        let log = membership_log(cfg, upload);
        let context = log.index_context("docs").unwrap();
        reset_pending_snapshot_fixture_to_empty_position(&context).await;
        let oplog = manager.get_or_create_oplog_result("docs").unwrap();
        let held = oplog.acquire_snapshot().await.unwrap();
        let mut task = {
            let log = Arc::clone(&log);
            let manager = Arc::clone(&manager);
            let context = context.clone();
            Box::pin(async move {
                let mut metrics = SnapshotMetrics::default();
                log.capture_snapshot_context(&manager, &context, &mut metrics)
                    .await
            })
        };
        assert!(futures::poll!(&mut task).is_pending());
        let task = tokio::spawn(task);
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(matches!(
            task.await.unwrap(),
            Err(FlapjackError::IndexPaused(_))
        ));
        assert!(!oplog.recovery_required());
        drop(held);
        let mut metrics = SnapshotMetrics::default();
        let capture = log
            .capture_snapshot_context(&manager, &context, &mut metrics)
            .await
            .unwrap();
        let collision = log
            .capture_snapshot_context(&manager, &context, &mut metrics)
            .await;
        assert!(matches!(
            collision,
            Err(FlapjackError::SnapshotAlreadyRunning)
        ));
        log.finish_snapshot_attempt(
            &context,
            &metrics,
            &Err(FlapjackError::SnapshotAlreadyRunning),
        );
        assert_eq!(context.upload.snapshot_give_ups(), 0);
        drop(capture);
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn slice4_a6_staged_native_index_survives_writes_compaction_and_trim() {
        let _credentials = Credentials::local();
        let server = MockServer::start().await;
        mock_persistent_log(&server).await;
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let oplog = manager.get_or_create_oplog("docs").unwrap();
        oplog.set_segment_max_bytes_for_test(1);
        let mut cfg = config(&server.uri());
        cfg.ack_timeout = Duration::from_secs(5);
        cfg.io_timeout = Duration::from_secs(2);
        manager.enable_ha_log(cfg).await.unwrap();
        let log = manager.ha_log().unwrap();
        assert!(log.promote(&manager, "docs", 1).await.unwrap());
        manager
            .add_documents_durable(
                "docs",
                vec![
                    Document::from_json(&serde_json::json!({"objectID":"old","marker":"before"}))
                        .unwrap(),
                ],
            )
            .await
            .unwrap();
        let context = log.index_context("docs").unwrap();
        let mut metrics = SnapshotMetrics::default();
        let capture = log
            .capture_snapshot_context(&manager, &context, &mut metrics)
            .await
            .unwrap();
        let note = capture.note;
        let staged = capture.stage;
        let _capture_guard = capture.guard;
        assert_eq!(manager.loaded_tenant_ids(), vec!["docs".to_string()]);
        manager
            .add_documents_durable(
                "docs",
                vec![
                    Document::from_json(&serde_json::json!({"objectID":"old","marker":"after"}))
                        .unwrap(),
                    Document::from_json(&serde_json::json!({"objectID":"new","marker":"after"}))
                        .unwrap(),
                ],
            )
            .await
            .unwrap();
        manager.compact_index_sync("docs").await.unwrap();
        assert!(oplog.truncate_before(note.cursor.source_seq + 1).unwrap() > 0);
        let archive = staged.archive().unwrap();
        let fresh = root.path().join("restored");
        std::fs::create_dir(&fresh).unwrap();
        crate::index::snapshot::import_ha_from_file(archive.path(), &fresh.join("docs")).unwrap();
        let embedded: SnapshotNote =
            serde_json::from_slice(&std::fs::read(fresh.join("docs").join(SNAPSHOT_FILE)).unwrap())
                .unwrap();
        assert_eq!(embedded.cursor, note.cursor);
        assert_eq!(
            crate::index::oplog::read_committed_seq(&fresh.join("docs")),
            note.cursor.source_seq
        );
        let restored = IndexManager::new(&fresh);
        assert_eq!(
            restored
                .get_existing_oplog("docs")
                .unwrap()
                .unwrap()
                .current_seq(),
            note.cursor.source_seq
        );
        let old = restored.get_document("docs", "old").unwrap().unwrap();
        assert_eq!(
            old.fields.get("marker").and_then(|value| value.as_text()),
            Some("before")
        );
        assert!(restored.get_document("docs", "new").unwrap().is_none());
        restored.graceful_shutdown().await;
        manager.graceful_shutdown().await;
    }
}
