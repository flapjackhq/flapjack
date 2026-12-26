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
    pub(crate) fn retiring_superseded(&self) -> bool {
        self.upload.retired.load(Ordering::Acquire)
            && self.upload.superseded.load(Ordering::Acquire)
    }

    pub fn check_not_retired(&self) -> Result<()> {
        if self.upload.retired.load(Ordering::Acquire) {
            return Err(self.inactive_error("HA identity is retired"));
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

    /// Persist only after journal/remote preflight settles, before local deletion.
    async fn mark_retired(
        &self,
        manager: &IndexManager,
        tenant: &str,
        identity: &str,
    ) -> Result<()> {
        let _serial = self.registration_gate.lock().await;
        let mut registry = self.registry_snapshot();
        registry
            .retired_identities
            .insert((tenant.to_owned(), identity.to_owned()));
        registry.save(&manager.base_path)?;
        self.retired_identities
            .lock()
            .unwrap()
            .insert((tenant.to_owned(), identity.to_owned()));
        Ok(())
    }

    /// Fence live effects while preflight may still refuse without marking the
    /// registry. A retry rejoins these same contexts; no worker is aborted.
    fn fence_retiring_contexts(&self, tenant: &str, identity: &str) -> Vec<HaIndexContext> {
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
        contexts
    }

    /// The existing owned operation excludes registration while its caller or
    /// retained task is active, even when an HTTP timeout released the mutex.
    pub(super) fn retirement_in_progress(&self, tenant: &str, identity: &str) -> bool {
        let slot = self
            .retirements
            .lock()
            .unwrap()
            .get(&(tenant.to_owned(), identity.to_owned()))
            .cloned();
        let Some(slot) = slot else {
            return false;
        };
        let busy = slot.try_lock().map_or(true, |pending| {
            pending.as_ref().is_some_and(|handle| !handle.is_finished())
        });
        busy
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
        let (current, contexts) = {
            // Registration checks the active retirement slot under this same
            // gate. A registration that won first must be captured and fenced;
            // any later one refuses. Never hold this gate across remote waits.
            let _serial = self.registration_gate.lock().await;
            let current = self
                .index_context(tenant)
                .filter(|context| context.registration().identity == identity);
            if let Some(context) = &current {
                read_retiring_journal(manager, tenant, &context.upload)?;
            }
            (current, self.fence_retiring_contexts(tenant, identity))
        };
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
            // Broadcast to both observers; retain trim's pre-subscribe permit.
            context.upload.stop_wake.notify_waiters();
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
        let untracked = !self.remote_put_tracking_complete
            && has_untracked_remote_upload(&manager.base_path, tenant, identity)?;
        // Stamp tracked attempts on this first observation too, so a mixed
        // history waits one shared grace rather than two successive graces.
        let uncertain = has_uncertain_remote_upload(&manager.base_path, tenant, identity)?;
        if untracked || uncertain {
            return Err(invalid(
                "remote upload outcome is uncertain; retirement is held",
            ));
        }
        let Some(context) = current.filter(|context| self.owns_context(context)) else {
            self.mark_retired(manager, tenant, identity).await?;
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
        #[cfg(any(test, feature = "fault-injection"))]
        retirement_checkpoint(tenant, "before_mark").await?;
        self.mark_retired(manager, tenant, identity).await?;
        #[cfg(any(test, feature = "fault-injection"))]
        retirement_checkpoint(tenant, "after_mark").await?;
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
        #[cfg(any(test, feature = "fault-injection"))]
        retirement_checkpoint(tenant, "after_delete").await?;
        finish_rebuild(&manager.base_path, tenant)?;
        self.forget_registration(manager, &context).await?;
        #[cfg(any(test, feature = "fault-injection"))]
        retirement_checkpoint(tenant, "after_forget").await?;
        Ok(RemovalOutcome::Removed)
    }

    async fn settle_retiring_pending(
        &self,
        manager: &IndexManager,
        tenant: &str,
        upload: &IndexUpload,
    ) -> Result<()> {
        // Startup may retain only a fresh diagnostic in-memory journal after
        // validation failed. The disk owns the immutable pending bytes/slot.
        let Some(journal) = read_retiring_journal(manager, tenant, upload)? else {
            return Ok(());
        };
        let state = manager.base_path.join(tenant).join(STATE_FILE);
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
        // One owned attempt ends here. A failed read or unresolved resend
        // leaves the exact journaled bytes and slot for the next controller
        // retry, rather than keeping a hidden retry loop alive after its503.
        let _occupied = match upload.config.get(&key).await? {
            Some(bytes) => Some(bytes),
            None => {
                journal.save(&state)?;
                let _ = upload.config.create(&key, wire.as_bytes()).await;
                // Every resend, including200/412 and uncertain replies, is
                // settled by reading this same slot before deletion can finish.
                upload.config.get(&key).await?
            }
        }
        .ok_or_else(|| invalid("retiring pending slot is still missing; retirement is held"))?;
        // Retirement removes only local state, after workers/lifetimes and
        // remote-uncertainty barriers ended. Any occupied slot prevents a late
        // conditional PUT from changing its bytes. This grants no write ACK or
        // log application, including when another batch occupies the slot.
        Ok(())
    }
}

/// Test-only process-stop boundaries; no remote effect or production wait.
#[cfg(any(test, feature = "fault-injection"))]
async fn retirement_checkpoint(tenant: &str, phase: &str) -> Result<()> {
    let Some(path) = std::env::var_os("FLAPJACK_HA_TEST_RETIRE_GATE") else {
        return Ok(());
    };
    if std::env::var("FLAPJACK_HA_TEST_RETIRE_TENANT").as_deref() != Ok(tenant)
        || std::env::var("FLAPJACK_HA_TEST_RETIRE_PHASE").as_deref() != Ok(phase)
    {
        return Ok(());
    }
    let path = PathBuf::from(path);
    std::fs::write(path.with_extension("reached"), phase)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    while !path.with_extension("release").exists() {
        if tokio::time::Instant::now() >= deadline {
            return Err(invalid("retirement checkpoint was not released"));
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Ok(())
}

/// Retiring a held or already-retired copy may discard unreadable local state after
/// workers/snapshot lifetimes and remote-uncertainty barriers finish. Never
/// reconstruct a pending upload; readable same-namespace bytes are authoritative.
fn read_retiring_journal(
    manager: &IndexManager,
    tenant: &str,
    upload: &IndexUpload,
) -> Result<Option<Journal>> {
    let discard_invalid = upload
        .held
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
        || upload.retired.load(Ordering::Acquire);
    let state = manager.base_path.join(tenant).join(STATE_FILE);
    let bytes = match std::fs::read(state) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) if discard_invalid => {
            tracing::warn!(tenant, %error, "retiring held copy without unreadable local journal");
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    // Even damaged journal payloads cannot authorize deleting another namespace.
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
        let registration = upload.registration.read().unwrap();
        if value
            .get("identity")
            .and_then(|v| v.as_str())
            .is_some_and(|id| id != registration.identity)
            || value
                .get("prefix")
                .and_then(|v| v.as_str())
                .is_some_and(|prefix| prefix != upload.config.prefix)
        {
            return Err(invalid("retiring journal namespace mismatch"));
        }
    }
    let journal = match Journal::load(&bytes) {
        Ok(journal) => journal,
        Err(error) if discard_invalid => {
            tracing::warn!(tenant, %error, "retiring held copy without unparseable local journal");
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let registration = upload.registration.read().unwrap();
    if journal.identity != registration.identity || journal.prefix != upload.config.prefix {
        return Err(invalid("retiring journal namespace mismatch"));
    }
    drop(registration);
    if journal.format != 1 {
        if discard_invalid {
            return Ok(None);
        }
        return Err(invalid("unknown retiring journal format"));
    }
    if let Some(wire) = &journal.pending_wire {
        let validation = (|| -> Result<()> {
            let (base, leadership) = journal
                .promotion_plan
                .as_ref()
                .map(|plan| plan.pending_base())
                .unwrap_or((&journal.cursor, &journal.leadership));
            let registration = upload.registration.read().unwrap();
            let (recorded, _) = LogObject::decode_stored_after(
                wire.as_bytes(),
                tenant,
                &registration.identity,
                base,
            )?;
            leadership.after(&recorded)?;
            Ok(())
        })();
        if let Err(error) = validation {
            if !discard_invalid {
                return Err(error);
            }
            tracing::warn!(tenant, %error, "retiring held copy without resending invalid pending bytes");
            return Ok(None);
        }
    }
    Ok(Some(journal))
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
    retain_settled: bool,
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
        if !retain_settled && present(std::fs::remove_file(path))?.is_some() {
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

// A registry without complete tracking needs one conservative grace for this
// exact identity after all local senders have ended. Keep the settled proof:
// deleting it would restart quarantine on every idempotent Retire or restart.
fn has_untracked_remote_upload(base: &Path, tenant: &str, identity: &str) -> Result<bool> {
    let name = sha256(&serde_json::to_vec(&(tenant, identity))?);
    let path = base.join(format!(".ha-retirement-quarantine-{name}.json"));
    let value = match present(std::fs::symlink_metadata(&path))? {
        Some(metadata) => {
            if !metadata.is_file() || metadata.len() > 4096 {
                return Err(invalid("invalid retirement quarantine"));
            }
            let bytes = std::fs::read(&path)?;
            if bytes.len() > 4096 {
                return Err(invalid("invalid retirement quarantine"));
            }
            let value: serde_json::Value = serde_json::from_slice(&bytes)?;
            if value.get("tenant").and_then(|v| v.as_str()) != Some(tenant)
                || value.get("identity").and_then(|v| v.as_str()) != Some(identity)
            {
                return Err(invalid("retirement quarantine namespace mismatch"));
            }
            value
        }
        None => serde_json::json!({"tenant":tenant,"identity":identity}),
    };
    let now = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| invalid(error.to_string()))?
            .as_millis(),
    )
    .map_err(|error| invalid(error.to_string()))?;
    settle_upload_barrier(&path, value, now, upload_outcome_grace()?.as_millis(), true)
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
                uncertain |= settle_upload_barrier(&entry.path(), value, now, grace_ms, false)?;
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
