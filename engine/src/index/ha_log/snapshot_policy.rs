//! Scheduled checkpoints and keep-two retention; log objects are never deleted.
use super::*;

#[derive(Clone)]
pub(super) struct Policy {
    objects: u64,
    bytes: u64,
    log_ratio: f64,
    age: Duration,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            objects: 5000,
            bytes: 64 * 1024 * 1024,
            log_ratio: 1.0,
            age: Duration::from_secs(6 * 3600),
        }
    }
}
impl Policy {
    pub(super) fn from_env() -> Result<Self> {
        fn positive(name: &str, default: u64) -> Result<u64> {
            std::env::var(name).map_or(Ok(default), |raw| {
                raw.parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| invalid(format!("{name} must be positive")))
            })
        }
        let default = Self::default();
        let log_ratio = std::env::var("FLAPJACK_HA_SNAPSHOT_LOG_RATIO").map_or(
            Ok(default.log_ratio),
            |raw| {
                raw.parse::<f64>()
                    .ok()
                    .filter(|ratio| ratio.is_finite() && *ratio > 0.0)
                    .ok_or_else(|| {
                        invalid("FLAPJACK_HA_SNAPSHOT_LOG_RATIO must be positive and finite")
                    })
            },
        )?;
        Ok(Self {
            objects: positive("FLAPJACK_HA_SNAPSHOT_MAX_OBJECTS", default.objects)?,
            bytes: positive("FLAPJACK_HA_SNAPSHOT_MAX_BYTES", default.bytes)?,
            log_ratio,
            age: Duration::from_secs(positive(
                "FLAPJACK_HA_SNAPSHOT_MAX_AGE_SECS",
                default.age.as_secs(),
            )?),
        })
    }
}

impl HaLog {
    pub async fn scheduled_snapshot_due(&self, context: &HaIndexContext) -> Result<bool> {
        context.check_current(self)?;
        let upload = &context.upload;
        if !context.registration().snapshots
            || !upload.ready.load(Ordering::Acquire)
            || upload.held.lock().unwrap().is_some()
        {
            return Ok(false);
        }
        let registration = context.registration();
        let config = context.config();
        let note = config
            .latest_snapshot_note(&registration.tenant_id, &registration.identity)
            .await?;
        let applied = upload.journal.lock().await.cursor.slot;
        let floor = note.as_ref().map_or(0, |note| note.cursor.slot);
        if applied <= floor {
            return Ok(false);
        }
        let policy = &config.snapshot_policy;
        if applied - floor > policy.objects {
            return Ok(true);
        }
        let since = match &note {
            Some(note) => snapshot_time(&note.snapshot_key)?,
            None => upload.registered_at_ms.load(Ordering::Relaxed),
        };
        if chrono::Utc::now().timestamp_millis().saturating_sub(since)
            >= i64::try_from(policy.age.as_millis()).unwrap_or(i64::MAX)
        {
            return Ok(true);
        }
        let prefix = format!("log/{}/", registration.identity);
        let mut bytes = 0u64;
        for (key, size) in config
            .list_objects_after(&prefix, Some(&log_key(&registration.identity, floor)))
            .await?
        {
            let suffix = key.strip_prefix(&prefix).unwrap_or("");
            if suffix.len() == 20 && suffix.bytes().all(|b| b.is_ascii_digit()) {
                let slot = suffix
                    .parse::<u64>()
                    .map_err(|_| invalid("invalid snapshot tail slot"))?;
                if slot > floor && slot <= applied {
                    bytes = bytes.saturating_add(size);
                }
            }
        }
        if bytes < policy.bytes {
            return Ok(false);
        }
        let threshold = archive_byte_threshold(upload, note.as_ref()).await?;
        Ok(bytes >= threshold)
    }
}

async fn archive_byte_threshold(upload: &IndexUpload, note: Option<&SnapshotNote>) -> Result<u64> {
    let config = &upload.config;
    let policy = &config.snapshot_policy;
    let Some(note) = note else {
        return Ok(policy.bytes);
    };
    let cached = upload
        .snapshot_archive_size
        .lock()
        .unwrap()
        .as_ref()
        .filter(|(key, _)| key == &note.snapshot_key)
        .map(|(_, size)| *size);
    let size = match cached {
        Some(size) => size,
        None => {
            let prefix = format!("snapshots/{}/", note.index_identity);
            let size = config
                .list_objects_after(&prefix, None)
                .await?
                .into_iter()
                .find(|(key, _)| key == &note.snapshot_key)
                .map(|(_, size)| size);
            let Some(size) = size else {
                return Ok(policy.bytes);
            };
            // One immutable key per index, replaced when the latest note changes.
            *upload.snapshot_archive_size.lock().unwrap() = Some((note.snapshot_key.clone(), size));
            size
        }
    };
    // Float-to-integer conversion saturates, including an overflowing product.
    Ok(policy
        .bytes
        .max((size as f64 * policy.log_ratio).ceil() as u64))
}

fn snapshot_time(key: &str) -> Result<i64> {
    let name = key.rsplit('/').next().unwrap_or("");
    let nanos = name
        .split('-')
        .nth(1)
        .and_then(|value| value.parse::<i64>().ok())
        .ok_or_else(|| invalid("snapshot key has no valid publication time"))?;
    Ok(nanos / 1_000_000)
}

impl HaLogConfig {
    /// Only validated note/archive pairs below the second newest are eligible.
    /// Unnoted archives may belong to an upload in flight and remain untouched.
    pub async fn retain_two_snapshots(&self, tenant: &str, identity: &str) -> Result<()> {
        let keys = self.snapshot_notes(identity).await?;
        for key in keys.iter().take(keys.len().saturating_sub(2)) {
            let Some(bytes) = self.get(key).await? else {
                continue;
            };
            let note: SnapshotNote = serde_json::from_slice(&bytes)?;
            note.validate_identity(tenant, identity)?;
            if *key != format!("{}.json", note.snapshot_key) {
                return Err(invalid("snapshot cleanup note key mismatch"));
            }
            self.delete_snapshot_key(identity, &note.snapshot_key)
                .await?;
            self.delete_snapshot_key(identity, key).await?;
        }
        Ok(())
    }

    async fn delete_snapshot_key(&self, identity: &str, key: &str) -> Result<()> {
        if !key.starts_with(&format!("snapshots/{identity}/")) {
            return Err(invalid("snapshot deletion escaped identity"));
        }
        let bucket = self.bucket()?;
        let scoped_key = self.scoped_key(key);
        let deadline = transport::deadline(self.io_timeout);
        transport::run(
            "snapshot DELETE",
            transport::identity(self),
            deadline,
            true,
            || async {
                use transport::AttemptError;
                let request = ReqwestRequest::new(&bucket, &scoped_key, Command::DeleteObject)
                    .await
                    .map_err(AttemptError::Wire)?;
                self.traffic.delete.fetch_add(1, Ordering::Relaxed);
                let response = request.response().await.map_err(AttemptError::Wire)?;
                let status = response.status().as_u16();
                if !matches!(status, 200 | 204 | 404) {
                    let _ = self.measured_wire_body(response).await;
                    return Err(AttemptError::Status(status));
                }
                self.measured_wire_body(response).await.map_err(|error| {
                    if status == 404 {
                        AttemptError::Terminal(storage_error(format!(
                            "snapshot DELETE body: {}",
                            traffic::request_error(error)
                        )))
                    } else {
                        AttemptError::Wire(error)
                    }
                })?;
                Ok(())
            },
        )
        .await
    }
}

#[cfg(test)]
mod transport_retry_tests {
    use crate::index::ha_log::tests::Credentials;
    use crate::index::ha_log::transport_tests::{drive, read_config, Failure, RawStore};

    #[tokio::test]
    #[serial_test::serial]
    async fn snapshot_delete_retries_the_same_owned_immutable_key() {
        drive(async {
            let _credentials = Credentials::local();
            let server = RawStore::start(2, Failure::Drop, true).await;
            let config = read_config(&server.endpoint);
            config
                .delete_snapshot_key("unique-docs", "snapshots/unique-docs/owned.tar.gz")
                .await
                .unwrap();
            assert_eq!(server.count(), 3);
            let fingerprints = server.fingerprints();
            assert_eq!(fingerprints.len(), 3);
            assert!(fingerprints.iter().all(|value| value == &fingerprints[0]));
            assert!(config
                .delete_snapshot_key("different", "snapshots/unique-docs/owned.tar.gz")
                .await
                .is_err());
            assert_eq!(server.count(), 3, "namespace refusal must send nothing");
        })
        .await;
    }
}
