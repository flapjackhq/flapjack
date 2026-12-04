//! Retirement owns every in-flight remote effect before local removal is done.
use super::*;

#[cfg(test)]
#[path = "retirement_tests.rs"]
mod tests;

type Pending =
    Arc<Mutex<Option<tokio::task::JoinHandle<std::result::Result<RemovalOutcome, String>>>>>;
pub(super) type Slots = std::sync::Mutex<BTreeMap<(String, String), Pending>>;

pub struct HaSnapshotLifetime {
    _guard: tokio::sync::OwnedRwLockReadGuard<()>,
}

impl HaIndexContext {
    pub fn check_not_retired(&self) -> Result<()> {
        if self.upload.retired.load(Ordering::Acquire) {
            return Err(invalid("HA identity is retired"));
        }
        Ok(())
    }
}

impl HaLog {
    pub async fn snapshot_lifetime(&self, context: &HaIndexContext) -> Result<HaSnapshotLifetime> {
        context.check_current(self)?;
        let guard = Arc::clone(&context.upload.snapshot_lifetime)
            .read_owned()
            .await;
        let mut active = self.snapshot_contexts.lock().unwrap();
        active.retain(|entry| entry.strong_count() != 0);
        let registration = context.registration();
        if self
            .retired_identities
            .lock()
            .unwrap()
            .contains(&(registration.tenant_id, registration.identity))
        {
            return Err(invalid("HA identity is retired"));
        }
        context.check_not_retired()?;
        if !active
            .iter()
            .any(|entry| entry.ptr_eq(&Arc::downgrade(&context.upload)))
        {
            active.push(Arc::downgrade(&context.upload));
        }
        Ok(HaSnapshotLifetime { _guard: guard })
    }

    /// Persist before any later response can claim that an identity is retired.
    async fn mark_retired(
        &self,
        manager: &IndexManager,
        tenant: &str,
        identity: &str,
    ) -> Result<Vec<HaIndexContext>> {
        let _serial = self.registration_gate.lock().await;
        self.retired_identities
            .lock()
            .unwrap()
            .insert((tenant.to_owned(), identity.to_owned()));
        self.registry_snapshot().save(&manager.base_path)?;
        let mut active = self.snapshot_contexts.lock().unwrap();
        active.retain(|entry| entry.strong_count() != 0);
        let mut contexts: Vec<_> = self
            .contexts()
            .into_iter()
            .filter_map(|(_, upload)| {
                let matches = {
                    let registration = upload.registration.read().unwrap();
                    registration.tenant_id == tenant && registration.identity == identity
                };
                matches.then_some(HaIndexContext { upload })
            })
            .collect();
        for upload in active.iter().filter_map(Weak::upgrade) {
            if {
                let registration = upload.registration.read().unwrap();
                registration.tenant_id == tenant && registration.identity == identity
            } && !contexts
                .iter()
                .any(|context| Arc::ptr_eq(&context.upload, &upload))
            {
                contexts.push(HaIndexContext { upload });
            }
        }
        for context in &contexts {
            context.upload.retired.store(true, Ordering::Release);
            context.upload.wake.notify_waiters();
        }
        Ok(contexts)
    }

    /// Repeated HTTP deadlines rejoin one owned operation, including for an old
    /// captured snapshot whose ordinary removal has already forgotten its entry.
    pub async fn retire_index<G: Send + 'static>(
        self: &Arc<Self>,
        manager: &Arc<IndexManager>,
        tenant: &str,
        identity: &str,
        permit: G,
    ) -> Result<RemovalOutcome> {
        if identity.is_empty()
            || identity.len() > 128
            || !identity
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
        {
            return Err(invalid("invalid retirement identity"));
        }
        let slot = self
            .retirements
            .lock()
            .unwrap()
            .entry((tenant.to_owned(), identity.to_owned()))
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone();
        let mut pending = slot.lock().await;
        if pending.is_none() {
            let log = Arc::clone(self);
            let manager = Arc::clone(manager);
            let tenant = tenant.to_owned();
            let identity = identity.to_owned();
            *pending = Some(tokio::spawn(async move {
                let _permit = permit;
                log.perform_retire(&manager, &tenant, &identity)
                    .await
                    .map_err(|error| error.to_string())
            }));
        }
        let result = pending.as_mut().unwrap().await;
        *pending = None;
        result
            .map_err(|error| invalid(error.to_string()))?
            .map_err(invalid)
    }

    async fn perform_retire(
        self: &Arc<Self>,
        manager: &Arc<IndexManager>,
        tenant: &str,
        identity: &str,
    ) -> Result<RemovalOutcome> {
        let contexts = self.mark_retired(manager, tenant, identity).await?;
        let current = self
            .index_context(tenant)
            .filter(|context| context.registration().identity == identity);
        // Ordinary removal has a different contract. Join any already-owned
        // operation before deciding whether this generation still owns the disk.
        let removal_context = current.clone();
        let mut removal = if let Some(context) = &removal_context {
            Some(context.upload.removal.lock().await)
        } else {
            None
        };
        if let Some(removal) = removal.as_mut() {
            if let Some(handle) = removal.as_mut() {
                let _ = handle.await;
                **removal = None;
            }
        }
        if let Some(context) = current
            .as_ref()
            .filter(|context| self.owns_context(context))
        {
            context.upload.stopped.store(true, Ordering::Release);
            context.upload.stop_wake.notify_one();
            context.upload.ready.store(false, Ordering::Release);
            context.upload.invalidate_end();
            context.upload.promotion_permit.lock().unwrap().take();
            context.upload.wake.notify_waiters();
            let handles: Vec<_> = context.upload.workers.lock().unwrap().drain(..).collect();
            // No abort: a PUT or multipart completion may still land if its
            // caller is cancelled. Workers observe stopped between calls.
            for handle in handles {
                let _ = handle.await;
            }
        }
        for context in &contexts {
            let _finished = Arc::clone(&context.upload.snapshot_lifetime)
                .write_owned()
                .await;
        }
        if !self.remote_put_tracking_complete {
            return Err(invalid(
                "history predates remote PUT attempt tracking; retirement is held",
            ));
        }
        if has_uncertain_remote_upload(&manager.base_path, tenant, identity)? {
            return Err(invalid(
                "remote upload outcome is uncertain; retirement is held",
            ));
        }
        let Some(context) = current.filter(|context| self.owns_context(context)) else {
            return Ok(if self.index_context(tenant).is_some() {
                RemovalOutcome::IdentityMismatch
            } else {
                RemovalOutcome::Unknown
            });
        };
        {
            let owner = Arc::clone(manager);
            let name = tenant.to_owned();
            let quiesce = tokio::task::spawn_blocking(move || {
                let runtime = tokio::runtime::Handle::current();
                runtime.block_on(owner.quiesce_tenant(&name))
            })
            .await
            .map_err(|error| invalid(error.to_string()))??;
            self.settle_retiring_pending(manager, tenant, &context.upload)
                .await?;
            // Settlement may itself time out a PUT before a later same-slot
            // resend is observed. Recheck while deletion is still fenced.
            if has_uncertain_remote_upload(&manager.base_path, tenant, identity)? {
                return Err(invalid(
                    "remote upload outcome is uncertain; retirement is held",
                ));
            }
            drop(quiesce);
        }
        let owner = Arc::clone(manager);
        let name = tenant.to_owned();
        let result = tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(owner.delete_tenant(&name))
        })
        .await
        .map_err(|error| invalid(error.to_string()))?;
        match result {
            Ok(()) | Err(FlapjackError::TenantNotFound(_)) => {}
            Err(error) => return Err(error),
        }
        finish_rebuild(&manager.base_path, tenant)?;
        self.forget_registration(manager, &context).await?;
        Ok(RemovalOutcome::Removed)
    }

    async fn settle_retiring_pending(
        &self,
        manager: &IndexManager,
        tenant: &str,
        upload: &IndexUpload,
    ) -> Result<()> {
        let journal = upload.journal.lock().await;
        let state = manager.base_path.join(tenant).join(STATE_FILE);
        let disk = Journal::load(&std::fs::read(&state).map_err(|_| {
            invalid("retired identity has no recoverable journal; retirement is held")
        })?)?;
        if disk.format != 1 || disk.identity != journal.identity || disk.prefix != journal.prefix {
            return Err(invalid("retiring journal namespace mismatch"));
        }
        let Some(pending) = &journal.pending else {
            return Ok(());
        };
        let wire = journal
            .pending_wire
            .as_ref()
            .ok_or_else(|| invalid("retiring pending record has no wire"))?;
        let key = log_key(&journal.identity, pending.slot);
        let (base, leadership) = journal
            .promotion_plan
            .as_ref()
            .map(|plan| plan.pending_base())
            .unwrap_or((&journal.cursor, &journal.leadership));
        // Revalidate before any retry. A promotion claim may be beyond the
        // locally applied cursor, but still owns its original recorded slot.
        let (recorded, _) =
            LogObject::decode_stored_after(wire.as_bytes(), tenant, &journal.identity, base)?;
        leadership.after(&recorded)?;
        loop {
            let bytes = match upload.config.get(&key).await {
                Ok(Some(bytes)) => Some(bytes),
                Ok(None) => {
                    journal.save(&state)?;
                    let _ = upload.config.create(&key, wire.as_bytes()).await;
                    // Even a clean resend transfers back to GET under rule7.
                    upload.config.get(&key).await.ok().flatten()
                }
                Err(_) => None,
            };
            if let Some(bytes) = bytes {
                if bytes == wire.as_bytes() {
                    return Ok(());
                }
                let (other, _) =
                    LogObject::decode_stored_after(&bytes, tenant, &journal.identity, base)?;
                if other.record_type == "takeover" && leadership.after(&other).is_ok() {
                    return Ok(());
                }
                return Err(invalid("foreign batch holds retirement"));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// A failed/cancelled snapshot PUT may arrive later. Preserve a local barrier
/// across restart and refuse to claim completed retirement in that uncertainty.
/// A clean create response removes only its own barrier; no S3 object is deleted.
pub fn begin_snapshot_upload(
    manager: &IndexManager,
    context: &HaIndexContext,
    key: &str,
) -> Result<PathBuf> {
    context.check_not_retired()?;
    let registration = context.registration();
    let path = manager.base_path.join(format!(
        ".ha-snapshot-upload-{}-{}.json",
        registration.identity,
        uuid::Uuid::new_v4()
    ));
    atomic_write(
        &path,
        &serde_json::to_vec(
            &serde_json::json!({"identity":registration.identity,"tenant":registration.tenant_id,"key":key}),
        )?,
    )?;
    Ok(path)
}

pub fn finish_snapshot_upload(manager: &IndexManager, barrier: &Path) -> Result<()> {
    std::fs::remove_file(barrier)?;
    std::fs::File::open(&manager.base_path)?.sync_all()?;
    Ok(())
}

fn has_uncertain_remote_upload(base: &Path, tenant: &str, identity: &str) -> Result<bool> {
    scan_uncertain_remote_upload(std::fs::read_dir(base)?, tenant, identity)
}

const UPLOAD_OUTCOME_GRACE_ENV: &str = "FLAPJACK_HA_UPLOAD_OUTCOME_GRACE_SECS";

pub(super) fn upload_outcome_grace() -> Result<Duration> {
    let seconds = match std::env::var(UPLOAD_OUTCOME_GRACE_ENV) {
        Ok(value) => value
            .parse::<u64>()
            .map_err(|_| invalid(format!("invalid {UPLOAD_OUTCOME_GRACE_ENV}")))?,
        Err(std::env::VarError::NotPresent) => 900,
        Err(_) => return Err(invalid(format!("invalid {UPLOAD_OUTCOME_GRACE_ENV}"))),
    };
    let minimum = if cfg!(any(test, feature = "fault-injection")) {
        1
    } else {
        60
    };
    if seconds < minimum {
        return Err(invalid(format!(
            "{UPLOAD_OUTCOME_GRACE_ENV} must be at least {minimum} seconds"
        )));
    }
    Ok(Duration::from_secs(seconds))
}

fn present<T>(result: std::io::Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn settle_upload_barrier(
    path: &Path,
    mut value: serde_json::Value,
    now: u64,
    grace_ms: u128,
) -> Result<bool> {
    let ended = value
        .get("ended_at_ms")
        .map(|value| {
            value
                .as_u64()
                .ok_or_else(|| invalid("invalid upload barrier ended_at_ms"))
        })
        .transpose()?;
    if ended.is_none_or(|ended| u128::from(ended) > u128::from(now) + grace_ms) {
        value["ended_at_ms"] = serde_json::json!(now);
        atomic_write(path, &serde_json::to_vec(&value)?)?;
        return Ok(true);
    }
    if u128::from(now.saturating_sub(ended.unwrap())) >= grace_ms {
        if present(std::fs::remove_file(path))?.is_some() {
            std::fs::File::open(
                path.parent()
                    .ok_or_else(|| invalid("upload barrier has no parent"))?,
            )?
            .sync_all()?;
        }
        return Ok(false);
    }
    Ok(true)
}

fn scan_uncertain_remote_upload(
    entries: impl Iterator<Item = std::io::Result<std::fs::DirEntry>>,
    tenant: &str,
    identity: &str,
) -> Result<bool> {
    let grace_ms = upload_outcome_grace()?.as_millis();
    let now = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| invalid(error.to_string()))?
            .as_millis(),
    )
    .map_err(|error| invalid(error.to_string()))?;
    let mut uncertain = false;
    for entry in entries {
        let Some(entry) = present(entry)? else {
            continue;
        };
        if entry.file_name().to_str().is_some_and(|name| {
            (name.starts_with(".ha-snapshot-upload-") || name.starts_with(".ha-log-put-"))
                && name.ends_with(".json")
        }) {
            let Some(kind) = present(entry.file_type())? else {
                continue;
            };
            if !kind.is_file() {
                return Err(invalid("invalid snapshot upload barrier"));
            }
            let Some(metadata) = present(entry.metadata())? else {
                continue;
            };
            if metadata.len() > 4096 {
                return Err(invalid("invalid snapshot upload barrier"));
            }
            let Some(bytes) = present(std::fs::read(entry.path()))? else {
                continue;
            };
            if bytes.len() > 4096 {
                return Err(invalid("invalid snapshot upload barrier"));
            }
            let value: serde_json::Value = serde_json::from_slice(&bytes)?;
            if value.get("tenant").and_then(|v| v.as_str()) == Some(tenant)
                && value.get("identity").and_then(|v| v.as_str()) == Some(identity)
            {
                // Always settle every matching attempt, even after finding a
                // held one, so many leftovers still consume just one grace.
                uncertain |= settle_upload_barrier(&entry.path(), value, now, grace_ms)?;
            }
        }
    }
    Ok(uncertain)
}

impl HaLogConfig {
    pub(super) fn begin_log_upload(&self, key: &str) -> Result<Option<PathBuf>> {
        let Some(rest) = key.strip_prefix("log/") else {
            return Ok(None);
        };
        let Some((identity, _slot)) = rest.split_once('/') else {
            return Err(invalid("invalid log PUT key"));
        };
        let Some(base) = &self.attempt_root else {
            // Isolated transport unit fixtures have no IndexManager. Serving
            // engines always initialize this root before activation or restore.
            #[cfg(test)]
            return Ok(None);
            #[cfg(not(test))]
            return Err(invalid("remote PUT attempt tracking is not initialized"));
        };
        let tenant = self
            .identities
            .iter()
            .find(|(_, value)| value.as_str() == identity)
            .map(|(tenant, _)| tenant)
            .ok_or_else(|| invalid("unregistered log PUT identity"))?;
        let path = base.join(format!(
            ".ha-log-put-{}-{}.json",
            identity,
            uuid::Uuid::new_v4()
        ));
        atomic_write(
            &path,
            &serde_json::to_vec(
                &serde_json::json!({"tenant":tenant,"identity":identity,"key":key}),
            )?,
        )?;
        Ok(Some(path))
    }

    pub(super) fn finish_log_upload(&self, barrier: Option<&Path>) -> Result<()> {
        if let Some(barrier) = barrier {
            std::fs::remove_file(barrier)?;
            std::fs::File::open(
                self.attempt_root
                    .as_ref()
                    .ok_or_else(|| invalid("missing attempt root"))?,
            )?
            .sync_all()?;
        }
        Ok(())
    }
}
