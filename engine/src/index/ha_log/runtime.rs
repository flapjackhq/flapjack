//! One generation owns each local index and its background work.
use super::*;
use crate::index::manager::publication;

#[derive(Clone)]
pub struct HaIndexWorkGuard {
    pub(super) _admission: Arc<publication::PublicationEpochAdmissionGuard>,
}

#[derive(Clone, Copy)]
pub enum RemovalOutcome {
    Removed,
    Writer,
    Unknown,
    IdentityMismatch,
}

impl IndexUpload {
    pub(super) fn new(
        base: &HaLogConfig,
        registration: IndexRegistration,
        generation: uuid::Uuid,
    ) -> Self {
        let config = base.for_registration(&registration);
        Self {
            journal: Mutex::new(Journal::fresh(&registration.identity, &config.prefix)),
            config,
            registration: std::sync::RwLock::new(registration),
            generation,
            registered_at_ms: std::sync::atomic::AtomicI64::new(
                chrono::Utc::now().timestamp_millis(),
            ),
            ready: std::sync::atomic::AtomicBool::new(false),
            stopped: std::sync::atomic::AtomicBool::new(false),
            workers: std::sync::Mutex::new(Vec::new()),
            removal: Mutex::new(None),
            replay_pending: Mutex::new(None),
            promotion_attempts: AtomicU64::new(0),
            promotion_permit: std::sync::Mutex::new(None),
            confirmed: AtomicU64::new(0),
            writable: std::sync::atomic::AtomicBool::new(false),
            held: std::sync::Mutex::new(None),
            verified_snapshot: std::sync::Mutex::new(None),
            snapshot_archive_size: Default::default(),
            apply_gate: Arc::new(Mutex::new(())),
            wake: tokio::sync::Notify::new(),
            stop_wake: tokio::sync::Notify::new(),
            end_check: std::sync::Mutex::new(end_check::EndCheck::default()),
            task_progress: std::sync::Mutex::new(task_numbers::ReplayProgress::default()),
            retired: std::sync::atomic::AtomicBool::new(false),
            snapshot_lifetime: Arc::new(tokio::sync::RwLock::new(())),
            snapshot_capture: Arc::new(Mutex::new(())),
            snapshot_failures: Default::default(),
            last_confirmed: Default::default(),
        }
    }
}

impl Journal {
    pub(super) fn fresh(identity: &str, prefix: &str) -> Self {
        Self {
            format: 1,
            identity: identity.into(),
            prefix: prefix.into(),
            cursor: Cursor::default(),
            pending: None,
            pending_wire: None,
            role: Role::Follower,
            own_writer_id: uuid::Uuid::new_v4().to_string(),
            leadership: Leadership::default(),
            promotion_intent: None,
            promotion_plan: None,
            promotion_slots_lost: 0,
            takeover_slot: None,
            requires_legacy_reconcile: false,
            applied_at_ms: chrono::Utc::now().timestamp_millis(),
            max_task_number: 0,
        }
    }
}

impl HaIndexContext {
    pub fn check_current(&self, log: &HaLog) -> Result<()> {
        if self.stopped() || !log.owns_context(self) {
            return Err(invalid("local registration generation is no longer active"));
        }
        Ok(())
    }

    /// Reuse publication admission ownership. Check membership again UNDER the
    /// pin, so a delayed old operation cannot enter a replacement generation.
    pub fn pin(&self, manager: &IndexManager, log: &HaLog) -> Result<HaIndexWorkGuard> {
        self.check_not_retired()?;
        self.check_current(log)?;
        let name = self.registration().tenant_id;
        let target = publication::PublicationTarget::new(&name)?;
        let observed = publication::capture_publication_epoch(&manager.base_path, &target)
            .map_err(|e| IndexManager::admission_epoch_error(&name, e))?;
        let guard = publication::try_validate_publication_epoch_admission(
            &manager.base_path,
            &target,
            observed,
        )
        .map_err(|e| IndexManager::admission_epoch_error(&name, e))?;
        self.check_current(log)?;
        Ok(HaIndexWorkGuard {
            _admission: Arc::new(guard),
        })
    }
}

impl HaLog {
    pub fn track_index_worker(
        &self,
        context: &HaIndexContext,
        handle: tokio::task::JoinHandle<()>,
    ) {
        let mut handles = context.upload.workers.lock().unwrap();
        if context.stopped() {
            handle.abort();
            return;
        }
        handles.retain(|worker| !worker.is_finished());
        self.track_abort(handle.abort_handle());
        handles.push(handle);
    }

    fn track_abort(&self, handle: tokio::task::AbortHandle) {
        let mut workers = self.workers.lock().unwrap();
        workers.retain(|worker| !worker.is_finished());
        workers.push(handle);
    }

    pub async fn activate_index(
        self: &Arc<Self>,
        manager: &Arc<IndexManager>,
        context: &HaIndexContext,
    ) -> Result<()> {
        context.check_current(self)?;
        let upload = &context.upload;
        let registration = context.registration();
        let tenant = &registration.tenant_id;
        let path = manager.base_path.join(tenant).join(STATE_FILE);
        let (journal, legacy) =
            open_journal(manager, &upload.config, tenant, &registration.identity).await?;
        let mut task_floor = journal.max_task_number;
        if let Some(pending) = &journal.pending {
            task_floor = task_floor.max(task_numbers::max_number(&pending.entries)?);
        }
        // A previous boot may have committed local recovery and died before
        // remote confirmation raised the journal's task maximum. Those rows
        // remain beyond the confirmed cursor until upload/snapshot retention.
        if let Some(oplog) = manager.get_existing_oplog(tenant)? {
            oplog.enable_ha_append_checks()?;
            let mut through = journal.cursor.source_seq;
            while through < oplog.current_seq() {
                let entries = oplog.read_recovery_bounded(through, MAX_ENTRIES_BYTES)?;
                let last = entries
                    .last()
                    .ok_or_else(|| invalid("local task-floor suffix is missing"))?;
                task_floor = task_floor.max(task_numbers::max_number(&entries)?);
                through = last.seq;
            }
        }
        manager.raise_ha_task_floor(task_floor)?;
        upload.record_confirmed(&journal);
        upload.writable.store(
            journal.role == Role::Writer
                && journal.promotion_intent.is_none()
                && journal.promotion_plan.is_none(),
            Ordering::Release,
        );
        *upload.journal.lock().await = journal;
        if legacy {
            roles::reconcile_legacy(manager, &upload.config, tenant, upload, &path).await?;
        }
        roles::catch_up_on_start(manager, &upload.config, tenant, upload).await?;
        let writer_ready = {
            let journal = upload.journal.lock().await;
            journal.role == Role::Writer && journal.promotion_intent.is_none()
        };
        if writer_ready {
            fencing::observe_writer(manager, &upload.config, tenant, upload, true).await?;
        }
        context.check_current(self)?;
        upload.ready.store(true, Ordering::Release);
        self.track_index_worker(
            context,
            tokio::spawn(local_trim::observe(
                Arc::downgrade(manager),
                Arc::downgrade(self),
                context.clone(),
            )),
        );
        self.track_index_worker(
            context,
            tokio::spawn(run_uploader(
                Arc::downgrade(manager),
                Arc::downgrade(self),
                tenant.clone(),
                Arc::clone(upload),
            )),
        );
        Ok(())
    }

    /// The handle remains stored while a caller awaits it. Dropping that caller
    /// cancels only its wait; the admitted local removal still owns its permit.
    pub async fn remove_index<G: Send + 'static>(
        self: &Arc<Self>,
        manager: &Arc<IndexManager>,
        tenant: &str,
        identity: &str,
        permit: G,
    ) -> Result<RemovalOutcome> {
        let Some(context) = self.index_context(tenant) else {
            return Ok(RemovalOutcome::Unknown);
        };
        if context.registration().identity != identity {
            return Ok(RemovalOutcome::IdentityMismatch);
        }
        let mut pending = context.upload.removal.lock().await;
        // A waiter may have captured the old entry before a prior removal and
        // re-registration. Never apply that old request to its replacement.
        if !self.owns_context(&context) {
            return Ok(RemovalOutcome::Unknown);
        }
        if pending.is_none() {
            let log = Arc::clone(self);
            let manager = Arc::clone(manager);
            let context = context.clone();
            let handle = tokio::spawn(async move {
                let _permit = permit;
                log.perform_remove(&manager, &context)
                    .await
                    .map_err(|e| e.to_string())
            });
            self.track_abort(handle.abort_handle());
            *pending = Some(handle);
        }
        let result = pending.as_mut().unwrap().await;
        *pending = None;
        result.map_err(|e| invalid(e.to_string()))?.map_err(invalid)
    }

    pub(super) async fn perform_remove(
        &self,
        manager: &Arc<IndexManager>,
        context: &HaIndexContext,
    ) -> Result<RemovalOutcome> {
        let upload = &context.upload;
        let registration = context.registration();
        let tenant = &registration.tenant_id;
        {
            let _gate = upload.apply_gate.lock().await;
            // A stopped CURRENT entry may retry a failed local deletion. The
            // map pointer, rather than the stopped bit, owns this permission.
            if !self.owns_context(context) {
                return Ok(RemovalOutcome::Unknown);
            }
            let journal = upload.journal.lock().await;
            let next = upload
                .probe_next(&upload.config, tenant, &journal, true)
                .await?
                .ok_or_else(|| invalid("full removal probe returned a cheap miss"))?;
            match next {
                NextLogObject::Object(bytes) if upload.writable.load(Ordering::Acquire) => {
                    let own = journal
                        .pending_wire
                        .as_ref()
                        .is_some_and(|wire| wire.as_bytes() == bytes);
                    if !own && !fencing::fence_takeover(manager, tenant, upload, &journal, &bytes)?
                    {
                        fencing::hold(upload, "unexpected next object during local removal");
                    }
                }
                NextLogObject::Hole => fencing::hold(upload, "log hole during local removal"),
                NextLogObject::RestoreRequired(_) => rebuild::mark(
                    manager,
                    tenant,
                    upload,
                    &journal,
                    "local index is below its snapshot floor",
                )?,
                _ => {}
            }
            if upload.writable.load(Ordering::Acquire) {
                return Ok(RemovalOutcome::Writer);
            }
            upload.stopped.store(true, Ordering::Release);
            upload.promotion_permit.lock().unwrap().take();
            upload.ready.store(false, Ordering::Release);
            upload.invalidate_end();
        }
        let handles: Vec<_> = upload.workers.lock().unwrap().drain(..).collect();
        for handle in &handles {
            handle.abort();
        }
        for handle in handles {
            let _ = handle.await;
        }
        // The canonical deletion path may wait on a noncancelable publication
        // owner. Keep that wait off the shared async runtime.
        let target = tenant.clone();
        let owner = Arc::clone(manager);
        let runtime = tokio::runtime::Handle::current();
        let result =
            tokio::task::spawn_blocking(move || runtime.block_on(owner.delete_tenant(&target)))
                .await
                .map_err(|e| invalid(e.to_string()))?;
        match result {
            Ok(()) | Err(FlapjackError::TenantNotFound(_)) => {}
            Err(e) => return Err(e),
        }
        finish_rebuild(&manager.base_path, tenant)?;
        self.forget_registration(manager, context).await?;
        Ok(RemovalOutcome::Removed)
    }
}

pub(super) async fn start(
    manager: &Arc<IndexManager>,
    mut config: HaLogConfig,
) -> Result<Arc<HaLog>> {
    config.prepare_registrations(&manager.base_path)?;
    let registry = config.startup_registry.take().unwrap();
    let mut indexes = BTreeMap::new();
    for (name, stored) in registry.indexes {
        let generation =
            uuid::Uuid::parse_str(&stored.generation).map_err(|e| invalid(e.to_string()))?;
        let retired = registry.retired_identities.contains(&(
            stored.configuration.tenant_id.clone(),
            stored.configuration.identity.clone(),
        ));
        let upload = IndexUpload::new(&config, stored.configuration, generation);
        upload.retired.store(retired, Ordering::Relaxed);
        upload
            .registered_at_ms
            .store(stored.registered_at_ms, Ordering::Relaxed);
        indexes.insert(name, Arc::new(upload));
    }
    let log = Arc::new(HaLog {
        config,
        indexes: std::sync::RwLock::new(indexes),
        workers: std::sync::Mutex::new(Vec::new()),
        registration_gate: Mutex::new(()),
        suppressed_bootstrap: std::sync::Mutex::new(registry.suppressed_bootstrap),
        retired_identities: std::sync::Mutex::new(registry.retired_identities),
        snapshot_contexts: std::sync::Mutex::new(Vec::new()),
        retirements: std::sync::Mutex::new(BTreeMap::new()),
        remote_put_tracking_complete: registry.remote_put_tracking_complete,
    });
    for (tenant, upload) in log.contexts() {
        let context = HaIndexContext { upload };
        if context.upload.retired.load(Ordering::Acquire) {
            // An unfinished retirement must not reopen a writer, chase the log,
            // or restore an absent tree. A repeated retire settles its raw journal.
            context.upload.stopped.store(true, Ordering::Release);
            let path = manager.base_path.join(&tenant).join(STATE_FILE);
            let loaded = std::fs::read(&path)
                .map_err(FlapjackError::from)
                .and_then(|bytes| Journal::load(&bytes));
            match loaded {
                Ok(journal)
                    if journal.format == 1
                        && journal.identity == context.registration().identity
                        && journal.prefix == context.upload.config.prefix =>
                {
                    manager.raise_ha_task_floor(journal.max_task_number)?;
                    *context.upload.journal.lock().await = journal;
                }
                _ => context.fail(invalid(
                    "retired identity has no recoverable journal; retirement is held",
                )),
            }
            continue;
        }
        log.activate_index(manager, &context)
            .await
            .map_err(|error| invalid(format!("activate {tenant}: {error}")))?;
    }
    Ok(log)
}

async fn open_journal(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    identity: &str,
) -> Result<(Journal, bool)> {
    let path = manager.base_path.join(tenant).join(STATE_FILE);
    let mut journal = match std::fs::read(&path) {
        Ok(bytes) => Journal::load(&bytes)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if manager
                .get_existing_oplog(tenant)?
                .is_some_and(|log| log.current_seq() != 0)
                || manager.tenant_durable_doc_count(tenant)? != 0
            {
                return Err(invalid("enable HA on an empty index or a restored HA tree"));
            }
            Journal::fresh(identity, &config.prefix)
        }
        Err(e) => return Err(e.into()),
    };
    if journal.format != 1 || journal.identity != identity || journal.prefix != config.prefix {
        return Err(invalid("local journal identity mismatch"));
    }
    let legacy = journal.requires_legacy_reconcile || journal.own_writer_id.is_empty();
    if legacy {
        if journal.own_writer_id.is_empty() {
            journal.own_writer_id = uuid::Uuid::new_v4().to_string();
        }
        journal.role = Role::Follower;
        journal.requires_legacy_reconcile = true;
    }
    roles::validate_confirmed_cursor(manager, config, tenant, identity, &mut journal, legacy)
        .await?;
    if journal.role == Role::Writer
        && (journal.leadership.promotion_number == 0
            || journal.leadership.writer_id != journal.own_writer_id)
    {
        return Err(invalid(
            "writer journal has no own confirmed promotion intent",
        ));
    }
    if let Some(plan) = &journal.promotion_plan {
        plan.validate(&journal, tenant)?;
    }
    if let Some(pending) = &journal.pending {
        let (base, leadership) = journal
            .promotion_plan
            .as_ref()
            .map(|plan| plan.pending_base())
            .unwrap_or((&journal.cursor, &journal.leadership));
        let (decoded, _) = LogObject::decode_stored_after(
            journal.pending_wire.as_ref().unwrap().as_bytes(),
            tenant,
            identity,
            base,
        )?;
        leadership.after(&decoded)?;
        if !pending.same_batch_header(&decoded) {
            return Err(invalid("pending wire header mismatch"));
        }
    }
    if journal.role == Role::Writer
        && journal.promotion_intent.is_none()
        && journal.takeover_slot.is_none()
    {
        journal.takeover_slot = Some(discover_takeover(config, tenant, identity, &journal).await?);
    }
    if journal.takeover_slot.is_some_and(|slot| {
        slot == 0
            || (slot > journal.cursor.slot
                && journal
                    .promotion_plan
                    .as_ref()
                    .is_none_or(|plan| plan.claimed_slot() != Some(slot)))
    }) {
        return Err(invalid("own takeover slot is outside the applied journal"));
    }
    journal.save(&path)?;
    Ok((journal, legacy))
}

async fn discover_takeover(
    config: &HaLogConfig,
    tenant: &str,
    identity: &str,
    journal: &Journal,
) -> Result<u64> {
    // Descriptive migration only: authority was validated from the existing
    // journal above. Permanent takeovers remain discoverable below a floor.
    let mut slots = vec![journal.cursor.slot, 1];
    slots.extend(config.log_slots(identity).await?.into_iter().rev());
    let mut seen = BTreeSet::new();
    for slot in slots {
        if slot == 0 || slot > journal.cursor.slot || !seen.insert(slot) {
            continue;
        }
        let Some(bytes) = config.get(&log_key(identity, slot)).await? else {
            continue;
        };
        let object: LogObject = serde_json::from_slice(&bytes)?;
        if object.record_type == "takeover"
            && object.tenant_id == tenant
            && object.index_identity == identity
            && object.promotion_number == journal.leadership.promotion_number
            && object.writer_id == journal.own_writer_id
            && object.entries.is_empty()
            && object.digest == sha256(b"[]")
            && object.slot == slot
        {
            return Ok(slot);
        }
    }
    Err(invalid("own permanent takeover was not found"))
}
