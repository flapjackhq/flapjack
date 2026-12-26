//! Persisted writer intent and ordered follower application.
use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    #[default]
    Follower,
    Writer,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Leadership {
    pub promotion_number: u64,
    pub writer_id: String,
}

impl Leadership {
    pub fn after(&self, object: &LogObject) -> Result<Self> {
        match object.record_type.as_str() {
            "takeover" => {
                if object.promotion_number <= self.promotion_number || object.writer_id.is_empty() {
                    return Err(invalid(
                        "takeover intent is not newer than the applied intent",
                    ));
                }
                Ok(Self {
                    promotion_number: object.promotion_number,
                    writer_id: object.writer_id.clone(),
                })
            }
            "batch" => {
                if object.promotion_number != self.promotion_number
                    || (self.promotion_number > 0 && object.writer_id != self.writer_id)
                {
                    return Err(invalid(
                        "batch does not belong to the current writer intent",
                    ));
                }
                // Promotion zero is the read-only compatibility format from
                // slice 1, where process restarts used different writer UUIDs.
                Ok(Self {
                    promotion_number: self.promotion_number,
                    writer_id: object.writer_id.clone(),
                })
            }
            _ => Err(invalid("unsupported log record type")),
        }
    }
}

pub enum NextLogObject {
    Object(Vec<u8>),
    End,
    RestoreRequired(SnapshotNote),
    Hole,
}

impl HaLogConfig {
    /// Fresh LIST precedes snapshot evidence to catch racing trims; neither is cached.
    pub(super) async fn next_read_log_object(
        &self,
        tenant: &str,
        identity: &str,
        cursor: &Cursor,
    ) -> Result<NextLogObject> {
        self.next_log_object_with_listing(tenant, identity, cursor, true)
            .await
    }

    /// A 404 alone never establishes the end of a log. Both metadata and every
    /// page of higher slots are checked before a reader or candidate can stop.
    pub async fn next_log_object(
        &self,
        tenant: &str,
        identity: &str,
        cursor: &Cursor,
    ) -> Result<NextLogObject> {
        self.next_log_object_with_listing(tenant, identity, cursor, false)
            .await
    }

    async fn next_log_object_with_listing(
        &self,
        tenant: &str,
        identity: &str,
        cursor: &Cursor,
        list_first: bool,
    ) -> Result<NextLogObject> {
        let next = cursor
            .slot
            .checked_add(1)
            .ok_or_else(|| invalid("slot exhausted"))?;
        let mut listed = if list_first {
            Some(self.log_slots_after(identity, cursor.slot).await?)
        } else {
            None
        };
        for _ in 0..3 {
            if listed.as_ref().is_none_or(|slots| slots.contains(&next)) {
                if let Some(bytes) = self.get(&log_key(identity, next)).await? {
                    return Ok(NextLogObject::Object(bytes));
                }
            }
            let advertised = if let Some(note) = self.latest_snapshot_note(tenant, identity).await?
            {
                if next <= note.floor {
                    return Ok(NextLogObject::RestoreRequired(note));
                }
                note.cursor.slot
            } else {
                0
            };
            let slots = match listed.take() {
                Some(slots) => slots,
                None => self.log_slots_after(identity, cursor.slot).await?,
            };
            if slots.contains(&next) {
                if list_first {
                    return Err(invalid(
                        "listed log slot disappeared during fresh read proof",
                    ));
                }
                // A racing conditional create appeared after our GET. Read it
                // before treating another higher slot as evidence of a hole.
                continue;
            }
            if slots.iter().any(|slot| *slot > next) {
                return Ok(NextLogObject::Hole);
            }
            if advertised >= next {
                return Ok(NextLogObject::Hole);
            }
            return Ok(NextLogObject::End);
        }
        Err(invalid(
            "log end changed while being checked; retry catch-up",
        ))
    }

    pub async fn latest_snapshot_note(
        &self,
        tenant: &str,
        identity: &str,
    ) -> Result<Option<SnapshotNote>> {
        let keys = self.snapshot_notes(identity).await?;
        let Some(key) = keys.last() else {
            return Ok(None);
        };
        let bytes =
            self.get(key)
                .await?
                .ok_or_else(|| FlapjackError::HaSnapshotReadUnavailable {
                    cause: crate::error::SnapshotReadFailure::MissingNote,
                    message: "listed snapshot note disappeared".into(),
                })?;
        let note: SnapshotNote = serde_json::from_slice(&bytes)?;
        note.validate_identity(tenant, identity)?;
        if *key != format!("{}.json", note.snapshot_key) {
            return Err(invalid("snapshot note key mismatch"));
        }
        Ok(Some(note))
    }
}

impl HaLog {
    pub async fn status(&self, tenant: &str) -> Result<serde_json::Value> {
        let upload = self.index_upload(tenant)?;
        self.status_upload(&upload).await
    }

    /// Capture complete registry membership before awaiting per-copy status.
    /// Do not infer membership from loaded tenants or local data directories.
    pub async fn statuses(&self) -> Result<Vec<serde_json::Value>> {
        let contexts = self.contexts();
        let mut statuses = Vec::with_capacity(contexts.len());
        for (tenant, upload) in contexts {
            let mut status = self.status_upload(&upload).await?;
            status["tenant_id"] = tenant.into();
            statuses.push(status);
        }
        Ok(statuses)
    }

    async fn status_upload(&self, upload: &IndexUpload) -> Result<serde_json::Value> {
        let journal = upload.journal.lock().await;
        let held = upload.held.lock().unwrap().clone();
        let registration = upload.registration.read().unwrap().clone();
        let ready = upload.ready.load(Ordering::Acquire);
        let writable =
            upload.writable.load(Ordering::Acquire) && !upload.retired.load(Ordering::Acquire);
        let state = if held.is_some()
            || upload.stopped.load(Ordering::Acquire)
            || (ready
                && journal.role == Role::Writer
                && !writable
                && journal.promotion_intent.is_none())
        {
            "needs_rebuild"
        } else if !ready {
            "restoring"
        } else if writable {
            "writer"
        } else {
            "following"
        };
        let value = serde_json::json!({
            "identity":registration.identity,"state":state,"snapshots":registration.snapshots,
            "takeover_slot":journal.takeover_slot,
            "role":journal.role,"writable":writable,
            "promotion_number":journal.leadership.promotion_number,"own_writer_id":journal.own_writer_id,
            "writer_id":journal.leadership.writer_id,"last_applied_slot":journal.cursor.slot,
            "source_seq":journal.cursor.source_seq,
            "last_applied_age_ms":chrono::Utc::now().timestamp_millis().saturating_sub(journal.applied_at_ms).max(0),
            "snapshot_give_ups":upload.snapshot_give_ups(),
            "held":held,"promotion_intent":journal.promotion_intent,
            "end_confirmed_at_ms":upload.end_confirmed_at_ms(),"s3":self.config.traffic.snapshot()
        });
        #[cfg(any(test, feature = "fault-injection"))]
        {
            let mut value = value;
            value["test_read_frontier_requested"] =
                serde_json::json!(upload.read_frontier.requested.load(Ordering::Acquire));
            Ok(value)
        }
        #[cfg(not(any(test, feature = "fault-injection")))]
        Ok(value)
    }

    /// Admission persists the intent; the per-index worker owns its effects.
    pub async fn promote(
        &self,
        manager: &Arc<IndexManager>,
        tenant: &str,
        number: u64,
    ) -> Result<bool> {
        self.promote_admitted(manager, tenant, number, None).await
    }

    pub async fn promote_with_permit<G: Send + Sync + 'static>(
        &self,
        manager: &Arc<IndexManager>,
        tenant: &str,
        number: u64,
        permit: G,
    ) -> Result<bool> {
        self.promote_admitted(manager, tenant, number, Some(Box::new(permit)))
            .await
    }

    async fn promote_admitted(
        &self,
        manager: &Arc<IndexManager>,
        tenant: &str,
        number: u64,
        mut permit: Option<Box<dyn Send + Sync>>,
    ) -> Result<bool> {
        if number == 0 {
            return Ok(false);
        }
        let upload = self.index_upload(tenant)?;
        let context = HaIndexContext {
            upload: Arc::clone(&upload),
        };
        context.check_not_retired()?;
        context.check_current(self)?;
        if !upload.ready.load(Ordering::Acquire) {
            return Err(invalid("index is not ready for promotion"));
        }
        let attempt = upload.promotion_attempts.load(Ordering::Acquire);
        let recorded = {
            let journal = upload.journal.lock().await;
            context.check_current(self)?;
            if upload.held.lock().unwrap().is_some() {
                return Ok(false);
            }
            if let Some(intent) = journal.promotion_intent {
                if intent != number {
                    return Ok(false);
                }
                let mut owner = upload.promotion_permit.lock().unwrap();
                if owner.is_none() {
                    *owner = permit.take();
                }
                true
            } else {
                if upload.writable.load(Ordering::Acquire)
                    && journal.leadership.promotion_number == number
                    && journal.leadership.writer_id == journal.own_writer_id
                {
                    return Ok(true);
                }
                if number <= journal.leadership.promotion_number {
                    return Ok(false);
                }
                false
            }
        };
        if !recorded {
            let _gate = upload.apply_gate.lock().await;
            context.check_current(self)?;
            let mut journal = upload.journal.lock().await;
            if upload.held.lock().unwrap().is_some() {
                return Ok(false);
            }
            if let Some(intent) = journal.promotion_intent {
                if intent != number {
                    return Ok(false);
                }
            } else {
                if upload.writable.load(Ordering::Acquire)
                    && journal.leadership.promotion_number == number
                    && journal.leadership.writer_id == journal.own_writer_id
                {
                    return Ok(true);
                }
                if number <= journal.leadership.promotion_number {
                    return Ok(false);
                }
                // Fail closed even if persisting the freeze fails. No S3 effect
                // is allowed until the worker syncs its plan and exact claim.
                upload.writable.store(false, Ordering::Release);
                journal.promotion_intent = Some(number);
                journal.promotion_slots_lost = 0;
                journal.takeover_slot = None;
                if let Err(error) = journal.save(&manager.base_path.join(tenant).join(STATE_FILE)) {
                    fencing::hold(&upload, "local promotion intent persistence failed");
                    return Err(error);
                }
            }
            let mut owner = upload.promotion_permit.lock().unwrap();
            if owner.is_none() {
                *owner = permit.take();
            }
        }
        upload.wake.notify_one();
        loop {
            context.check_current(self)?;
            let journal = upload.journal.lock().await;
            if journal.promotion_intent.is_none() {
                return Ok(journal.role == Role::Writer
                    && journal.leadership.promotion_number == number
                    && journal.leadership.writer_id == journal.own_writer_id
                    && upload.writable.load(Ordering::Acquire));
            }
            if journal.promotion_intent != Some(number) || upload.held.lock().unwrap().is_some() {
                return Ok(false);
            }
            drop(journal);
            if upload.promotion_attempts.load(Ordering::Acquire) != attempt {
                return Err(invalid("promotion has not settled; repeat the same intent"));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

#[cfg(test)]
async fn apply_object(
    manager: &Arc<IndexManager>,
    tenant: &str,
    upload: &IndexUpload,
    journal: &mut Journal,
    bytes: &[u8],
) -> Result<()> {
    let mut group = ReplayGroup::new(journal.cursor.clone(), journal.leadership.clone());
    group.push(tenant, &journal.identity, bytes)?;
    super::replay::apply_group(manager, tenant, upload, journal, group).await
}

pub(super) async fn follow_once(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
) -> Result<bool> {
    follow_group(manager, config, tenant, upload, false, false)
        .await
        .map(|(advanced, _, _)| advanced)
}

/// A read miss needs a fresh rule-9 End, not the periodic cheap probe cache.
pub(super) async fn follow_read_once(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
) -> Result<(bool, bool)> {
    follow_group(manager, config, tenant, upload, true, true)
        .await
        .map(|(advanced, _, checked_end)| (advanced, checked_end))
}

/// Return this group's first-missing observation, independently of later arrivals.
async fn follow_group(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
    startup: bool,
    read_frontier: bool,
) -> Result<(bool, bool, bool)> {
    let _gate = upload.apply_gate.lock().await;
    let mut journal = upload.journal.lock().await.clone();
    if journal.role != Role::Follower
        || journal.pending.is_some()
        || journal.promotion_intent.is_some()
    {
        return Ok((false, false, false));
    }
    let probe = if read_frontier {
        upload.probe_read_frontier(config, tenant, &journal).await?
    } else {
        upload.probe_next(config, tenant, &journal, startup).await?
    };
    let bytes = match probe {
        Some(NextLogObject::Object(bytes)) => bytes,
        Some(NextLogObject::End) => {
            super::replay::require_committed_end(manager, tenant, upload, &journal)?;
            return Ok((false, true, true));
        }
        None => return Ok((false, false, false)),
        Some(NextLogObject::Hole) => return Err(invalid("log hole prevents follower catch-up")),
        Some(NextLogObject::RestoreRequired(_)) => {
            super::rebuild::mark(
                manager,
                tenant,
                upload,
                &journal,
                "missing log slot requires snapshot restore on restart",
            )?;
            return Err(invalid("snapshot restore required on restart"));
        }
    };
    let group = if startup {
        config
            .read_startup_replay_group(
                tenant,
                &journal.identity,
                &journal.cursor,
                &journal.leadership,
                &bytes,
            )
            .await?
    } else {
        config
            .read_replay_group(
                tenant,
                &journal.identity,
                &journal.cursor,
                &journal.leadership,
                &bytes,
            )
            .await?
    };
    let end_evidence = if group.reached_missing_slot && (startup || upload.full_check_due()) {
        // The prefix is checked before its commit; otherwise continuous new
        // arrivals can keep a follower from ever observing its own post-commit
        // cursor at End. Never refresh this evidence from a cheap prefetch miss.
        let probe = if read_frontier {
            config
                .next_read_log_object(tenant, &journal.identity, &group.cursor)
                .await?
        } else {
            config
                .next_log_object(tenant, &journal.identity, &group.cursor)
                .await?
        };
        match probe {
            NextLogObject::End => Some((
                std::time::Instant::now(),
                chrono::Utc::now().timestamp_millis(),
            )),
            NextLogObject::Object(_) => None,
            NextLogObject::Hole => {
                upload.invalidate_end();
                return Err(invalid("log hole prevents follower catch-up"));
            }
            NextLogObject::RestoreRequired(_) => {
                super::rebuild::mark(
                    manager,
                    tenant,
                    upload,
                    &journal,
                    "follower is below its snapshot floor",
                )?;
                return Err(invalid("snapshot restore required on restart"));
            }
        }
    } else {
        None
    };
    let reached_missing = group.reached_missing_slot;
    // A validated consecutive group justifies pending task replies while APPLY
    // runs, including callers arriving during it. It grants no absence proof.
    let _pending_tasks = upload.read_frontier.apply_started();
    super::replay::apply_group(manager, tenant, upload, &mut journal, group).await?;
    let checked_end = end_evidence.is_some();
    if let Some((checked, at_ms)) = end_evidence {
        super::replay::require_committed_end(manager, tenant, upload, &journal)?;
        upload.confirm_applied_end(checked, at_ms);
    }
    Ok((true, reached_missing, checked_end))
}

pub(super) async fn validate_confirmed_cursor(
    manager: &IndexManager,
    config: &HaLogConfig,
    tenant: &str,
    identity: &str,
    journal: &mut Journal,
    legacy: bool,
) -> Result<()> {
    if journal.cursor.slot > 0 {
        match config.get(&log_key(identity, journal.cursor.slot)).await? {
            Some(bytes) => {
                if sha256(&bytes) != journal.cursor.hash {
                    return Err(invalid("confirmed local slot has different bytes"));
                }
                let object: LogObject = serde_json::from_slice(&bytes)?;
                let source_matches = match object.record_type.as_str() {
                    "batch" => {
                        object.entries.last().map(|entry| entry.seq)
                            == Some(journal.cursor.source_seq)
                    }
                    "takeover" => object.entries.is_empty() && object.digest == sha256(b"[]"),
                    _ => false,
                };
                if !source_matches
                    || object.slot != journal.cursor.slot
                    || object.tenant_id != *tenant
                    || object.index_identity != *identity
                {
                    return Err(invalid(
                        "local cursor does not describe its confirmed object",
                    ));
                }
                if legacy
                    || (journal.leadership.promotion_number == 0
                        && journal.leadership.writer_id.is_empty()
                        && object.promotion_number == 0)
                {
                    journal.leadership = Leadership {
                        promotion_number: object.promotion_number,
                        writer_id: object.writer_id,
                    };
                } else if journal.leadership.promotion_number != object.promotion_number
                    || journal.leadership.writer_id != object.writer_id
                {
                    return Err(invalid(
                        "local cursor intent differs from its confirmed object",
                    ));
                }
            }
            None => {
                // A verified imported image can cover a batch whose slot
                // has legitimately been removed at the inclusive floor.
                let embedded: SnapshotNote = serde_json::from_slice(&std::fs::read(
                    manager.base_path.join(tenant).join(SNAPSHOT_FILE),
                )?)?;
                if embedded.tenant_id != *tenant
                    || embedded.index_identity != *identity
                    || embedded.cursor != journal.cursor
                    || embedded.floor < journal.cursor.slot
                    || embedded.leadership() != journal.leadership
                {
                    return Err(invalid(
                        "confirmed local slot is missing outside its snapshot floor",
                    ));
                }
            }
        }
    }
    Ok(())
}

pub(super) async fn reconcile_legacy(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
    path: &Path,
) -> Result<()> {
    manager.get_or_load(tenant)?;
    manager.drain_target_write_queue(&tenant.to_owned()).await?;
    tokio::time::timeout(config.snapshot_timeout, async {
        while upload.journal.lock().await.pending.is_some() {
            if !upload_once(manager, config, tenant, upload).await? {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok::<_, FlapjackError>(())
    })
    .await
    .map_err(|_| invalid("legacy pending settlement deadline"))??;
    let cursor = upload.journal.lock().await.cursor.source_seq;
    if manager
        .get_existing_oplog(tenant)?
        .is_some_and(|log| log.current_seq() > cursor)
    {
        return Err(invalid(
            "legacy unuploaded local suffix requires snapshot restore",
        ));
    }
    let mut journal = upload.journal.lock().await;
    journal.requires_legacy_reconcile = false;
    journal.save(path)?;
    Ok(())
}

pub(super) async fn catch_up_on_start(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
) -> Result<()> {
    let started = std::time::Instant::now();
    let start_slot = upload.journal.lock().await.cursor.slot;
    STARTUP_REPLAY_READS
        .scope(std::cell::Cell::new(0), async {
            manager.get_or_load(tenant)?;
            manager.drain_target_write_queue(&tenant.to_owned()).await?;
            if upload.journal.lock().await.promotion_intent.is_some() {
                if let Err(error) = super::promotion::drive(manager, config, tenant, upload).await {
                    upload.invalidate_end();
                    if error.is_ha_storage_unavailable() {
                        return Err(error);
                    }
                    tracing::warn!(tenant,%error,"pending promotion awaits authoritative settlement");
                }
            }
            // Cross byte-boundary groups, then stop at the first observed
            // miss. A writer arriving after it belongs to the running follower.
            loop {
                if upload.stopped.load(Ordering::Acquire) {
                    return Err(invalid("startup replay stopped"));
                }
                let (advanced, missing, _) = follow_group(manager, config, tenant, upload, true, false).await?;
                if upload.stopped.load(Ordering::Acquire) {
                    return Err(invalid("startup replay stopped"));
                }
                if missing || !advanced { break; }
            }
            let slots_applied = upload.journal.lock().await.cursor.slot.saturating_sub(start_slot);
            let reads_made = STARTUP_REPLAY_READS.with(std::cell::Cell::get);
            tracing::info!(tenant, slots_applied, reads_made, seconds = started.elapsed().as_secs_f64(),
                "HA startup replay complete");
            Ok(())
        })
        .await
}

impl HaLog {
    /// A native lock failure terminates the local worker. Drain its exact
    /// generation before reopening on retry. The owned task survives HTTP expiry.
    pub(crate) async fn recover_client_writer_lock(
        self: &Arc<Self>,
        manager: &Arc<IndexManager>,
        tenant: &str,
        generation: uuid::Uuid,
    ) -> Result<()> {
        let context = self
            .index_context(tenant)
            .ok_or(FlapjackError::WriteAckTimeout)?;
        if context.upload.generation != generation {
            return Err(FlapjackError::WriteAckTimeout);
        }
        let (send, receive) = tokio::sync::oneshot::channel();
        let log = Arc::clone(self);
        let manager = Arc::clone(manager);
        let name = tenant.to_owned();
        let current = context.clone();
        let worker = tokio::spawn(async move {
            let drained = std::sync::Mutex::new(None);
            let result = manager
                .quiesce_tenant_checked(&name, || {
                    current.check_current(&log)?;
                    *drained.lock().unwrap() = manager
                        .write_task_handles
                        .get(&name)
                        .map(|owner| owner.value().clone());
                    Ok(())
                })
                .await;
            if let Err(error) = &result {
                if error
                    .to_string()
                    .contains("Failed to acquire Lockfile: LockBusy")
                {
                    // The canonical drain has joined this failed worker. Retire
                    // only that observed owner; a newer queue keeps its handle.
                    if let Some(handle) = drained.into_inner().unwrap() {
                        manager
                            .write_task_handles
                            .remove_if(&name, |_, owner| owner.same_handle(&handle));
                    }
                } else if current.check_current(&log).is_ok() {
                    current.fail(error);
                }
            }
            drop(result);
            let _ = send.send(Err(FlapjackError::IndexPaused(name)));
        });
        self.track_index_worker(&context, worker);
        receive.await.map_err(|_| FlapjackError::WriteAckTimeout)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[serial_test::serial]
    async fn running_follow_once_uses_two_serial_log_gets_at_the_tail() {
        let _credentials = super::super::tests::Credentials::local();
        let server = wiremock::MockServer::start().await;
        super::super::tests::mock_persistent_log(&server).await;
        let config = super::super::tests::config(&server.uri());
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let upload = IndexUpload::new(
            &config,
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
        // Establish real End evidence, then model the writer adding one object.
        assert!(!follow_once(&manager, &config, "docs", &upload)
            .await
            .unwrap());
        assert!(!upload.full_check_due());
        let object = LogObject::new(
            "docs",
            "unique-docs",
            &Cursor::default(),
            vec![OpLogEntry {
                seq: 1,
                timestamp_ms: 1,
                node_id: "source".into(),
                tenant_id: "docs".into(),
                op_type: "upsert".into(),
                payload: serde_json::json!({
                    "objectID":"tail", "body":{"objectID":"tail", "title":"accepted"}
                }),
            }],
            "source",
            0,
        )
        .unwrap();
        config
            .create(
                &log_key("unique-docs", 1),
                &serde_json::to_vec(&object).unwrap(),
            )
            .await
            .unwrap();
        let before = server.received_requests().await.unwrap().len();
        let advanced = follow_once(&manager, &config, "docs", &upload)
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let gets: Vec<_> = requests[before..]
            .iter()
            .filter(|request| {
                request.method.as_str() == "GET" && request.url.path().contains("/log/unique-docs/")
            })
            .map(|request| request.url.path().to_owned())
            .collect();
        let record = manager.get_document("docs", "tail").unwrap().unwrap();
        manager.graceful_shutdown().await;
        assert!(advanced);
        assert_eq!(record.fields["title"].as_text(), Some("accepted"));
        assert_eq!(
            gets.len(),
            2,
            "running follower used startup speculation: {gets:?}"
        );
        assert!(gets[0].ends_with("/00000000000000000001"));
        assert!(gets[1].ends_with("/00000000000000000002"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn startup_replay_checks_stop_before_starting_its_next_group() {
        let _credentials = super::super::tests::Credentials::local();
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let server = wiremock::MockServer::start().await;
        super::super::tests::mock_persistent_log(&server).await;
        let config = super::super::tests::config(&server.uri());
        // Isolate the loop's stopped flag from the serving manager's entry
        // health guard, which already refuses a stopped registered index.
        let upload = IndexUpload::new(
            &config,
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
        upload.stopped.store(true, Ordering::Release);
        let result = catch_up_on_start(&manager, &config, "docs", &upload).await;
        let requests = server.received_requests().await.unwrap();
        assert!(
            result.is_err(),
            "stopped startup replay began another group"
        );
        assert!(
            requests.is_empty(),
            "stopped replay performed another storage request"
        );
        upload.stopped.store(false, Ordering::Release); // Resume into three byte-bounded groups.
        let mut cursor = Cursor::default();
        for seq in 1..=64 {
            let row = serde_json::from_value(serde_json::json!({"seq":seq,"timestamp_ms":1,
                "node_id":"source","tenant_id":"docs","op_type":"upsert",
                "payload":{"objectID":seq.to_string(),"body":{"_id":seq.to_string(),"padding":"x".repeat(MAX_ENTRIES_BYTES/32)}}})).unwrap();
            let obj =
                LogObject::new("docs", "unique-docs", &cursor, vec![row], "source", 0).unwrap();
            let bytes = serde_json::to_vec(&obj).unwrap();
            cursor = LogObject::decode_stored_after(&bytes, "docs", "unique-docs", &cursor)
                .unwrap()
                .1;
            let key = log_key("unique-docs", seq);
            config.create(&key, &bytes).await.unwrap();
        }
        let before = server.received_requests().await.unwrap().len();
        let replay = catch_up_on_start(&manager, &config, "docs", &upload);
        replay.await.unwrap();
        let requests = server.received_requests().await.unwrap();
        let reads = &requests[before..];
        assert_eq!(reads[0].method.as_str(), "GET");
        assert!(reads[0].url.path().ends_with("00000000000000000001"));
        let lists = reads.iter().filter(|r| r.url.query().is_some()).count();
        let gets = |seq| {
            reads
                .iter()
                .filter(|r| r.url.path().ends_with(&log_key("unique-docs", seq)))
                .count()
        };
        // All slots, only End LISTs, and eight-way lookahead across the byte boundary.
        let slot = upload.journal.lock().await.cursor.slot;
        assert_eq!((slot, lists, gets(33), gets(65)), (64, 2, 2, 2));
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    async fn slice3_replay_skips_whole_objects_covered_by_a_committed_group() {
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        let config = super::super::tests::config("http://127.0.0.1:9");
        let upload = IndexUpload::new(
            &config,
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
        let rows: Vec<_> = (1..=3)
            .map(|seq| OpLogEntry {
                seq,
                timestamp_ms: 1,
                node_id: "source".into(),
                tenant_id: "docs".into(),
                op_type: "upsert".into(),
                payload: serde_json::json!({"body":{"_id":format!("row-{seq}"),"marker":seq}}),
            })
            .collect();
        // Crash after a multi-object queue commit but before its journal save.
        // No actual HTTP document acknowledgement is involved in this fixture.
        manager.replay_ha_entries("docs", &rows[..2]).await.unwrap();
        let mut journal = Journal::fresh("unique-docs", "");
        let mut cursor = Cursor::default();
        for row in rows {
            let object =
                LogObject::new("docs", "unique-docs", &cursor, vec![row], "source", 0).unwrap();
            let wire = serde_json::to_vec(&object).unwrap();
            let (_, next) =
                LogObject::decode_stored_after(&wire, "docs", "unique-docs", &cursor).unwrap();
            apply_object(&manager, "docs", &upload, &mut journal, &wire)
                .await
                .unwrap();
            assert_eq!(journal.cursor, next);
            cursor = next;
        }
        assert_eq!(
            manager.get_oplog("docs").unwrap().committed_seq().unwrap(),
            Some(3)
        );
        for seq in 1..=3 {
            assert_eq!(
                manager
                    .get_document("docs", &format!("row-{seq}"))
                    .unwrap()
                    .unwrap()
                    .to_json()["marker"],
                seq
            );
        }
        manager.graceful_shutdown().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn slice3_end_check_scopes_start_after_on_every_list_page() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let _credentials = super::super::tests::Credentials::local();
        let server = MockServer::start().await;
        Mock::given(method("GET")).respond_with(|request: &wiremock::Request| {
            let query: BTreeMap<_, _> = request.url.query_pairs().into_owned().collect();
            let Some(prefix) = query.get("prefix") else { return ResponseTemplate::new(404) };
            let log = prefix.contains("/log/");
            let second = query.contains_key("continuation-token");
            let contents = if log { format!("<Contents><Key>{prefix}{:020}</Key><Size>1</Size><LastModified>2026-11-30T00:00:00Z</LastModified></Contents>", if second {2002} else {1002}) } else { String::new() };
            let token = if log && !second {"<NextContinuationToken>page-two</NextContinuationToken>"} else {""};
            ResponseTemplate::new(200).set_body_string(format!("<ListBucketResult><Name>test</Name><Prefix>{prefix}</Prefix><IsTruncated>{}</IsTruncated>{token}{contents}</ListBucketResult>", log && !second))
        }).mount(&server).await;
        let mut config = super::super::tests::config(&server.uri());
        config.prefix = "scoped/run".into();
        let cursor = Cursor {
            slot: 1000,
            source_seq: 0,
            hash: "prior".into(),
        };
        assert!(matches!(
            config
                .next_log_object("docs", "unique-docs", &cursor)
                .await
                .unwrap(),
            NextLogObject::Hole
        ));
        let requests = server.received_requests().await.unwrap();
        let lists: Vec<_> = requests
            .iter()
            .filter(|r| {
                r.url
                    .query_pairs()
                    .any(|(key, value)| key == "prefix" && value == "scoped/run/log/unique-docs/")
            })
            .collect();
        assert_eq!(lists.len(), 2, "not all continuation pages were read");
        for request in lists {
            assert!(
                request
                    .url
                    .query_pairs()
                    .any(|(key, value)| key == "start-after"
                        && value == "scoped/run/log/unique-docs/00000000000000001000"),
                "LIST did not exclude the already-applied scoped prefix: {}",
                request.url
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn slice3_end_check_racing_next_and_higher_are_read_before_hole() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let _credentials = super::super::tests::Credentials::local();
        let server = MockServer::start().await;
        let gets = Arc::new(AtomicU64::new(0));
        let observed = Arc::clone(&gets);
        Mock::given(method("GET")).respond_with(move |request: &wiremock::Request| {
            let query: BTreeMap<_, _> = request.url.query_pairs().into_owned().collect();
            if let Some(prefix) = query.get("prefix") {
                let contents = if prefix.starts_with("log/") { format!("<Contents><Key>{prefix}{:020}</Key><Size>1</Size><LastModified>2026-11-30T00:00:00Z</LastModified></Contents><Contents><Key>{prefix}{:020}</Key><Size>1</Size><LastModified>2026-11-30T00:00:00Z</LastModified></Contents>",1,2) } else {String::new()};
                return ResponseTemplate::new(200).set_body_string(format!("<ListBucketResult><Name>test</Name><Prefix>{prefix}</Prefix><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"));
            }
            if request.url.path().ends_with("00000000000000000001") && observed.fetch_add(1, Ordering::Relaxed) > 0 {
                return ResponseTemplate::new(200).set_body_bytes(b"racing-slot".to_vec());
            }
            ResponseTemplate::new(404)
        }).mount(&server).await;
        let config = super::super::tests::config(&server.uri());
        match config
            .next_log_object("docs", "unique-docs", &Cursor::default())
            .await
            .unwrap()
        {
            NextLogObject::Object(bytes) => assert_eq!(bytes, b"racing-slot"),
            _ => panic!("a listed next slot was incorrectly classified as a hole"),
        }
        assert_eq!(gets.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn slice2_takeovers_preserve_source_and_fence_the_previous_writer() {
        let mut intent = LogObject::new(
            "docs",
            "identity",
            &Cursor::default(),
            vec![],
            "writer-a",
            1,
        )
        .unwrap();
        intent.record_type = "takeover".into();
        let wire = serde_json::to_vec(&intent).unwrap();
        let (_, cursor) =
            LogObject::decode_stored_after(&wire, "docs", "identity", &Cursor::default()).unwrap();
        assert_eq!((cursor.slot, cursor.source_seq), (1, 0));
        let leadership = Leadership::default().after(&intent).unwrap();
        let row = OpLogEntry {
            seq: 1,
            timestamp_ms: 1,
            node_id: "node".into(),
            tenant_id: "docs".into(),
            op_type: "delete".into(),
            payload: serde_json::json!({"objectID":"one"}),
        };
        let mut batch =
            LogObject::new("docs", "identity", &cursor, vec![row], "writer-a", 1).unwrap();
        assert!(leadership.after(&batch).is_ok());
        batch.writer_id = "writer-b".into();
        assert!(leadership.after(&batch).is_err());
        let mut newer = LogObject::new("docs", "identity", &cursor, vec![], "writer-b", 2).unwrap();
        newer.record_type = "takeover".into();
        let next = newer.validate_after("docs", "identity", &cursor).unwrap();
        assert_eq!((next.slot, next.source_seq), (2, 0));
        let highest = leadership.after(&newer).unwrap();
        assert!(highest.after(&intent).is_err());
        assert!(highest.after(&batch).is_err());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn slice2_end_check_reads_every_list_page_and_counts_bounded_error_attempts() {
        use wiremock::{
            matchers::{method, query_param},
            Mock, MockServer, ResponseTemplate,
        };
        let _credentials = super::super::tests::Credentials::local();
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(query_param("list-type","2")).respond_with(|request:&wiremock::Request| {
            let prefix=request.url.query_pairs().find(|(key,_)|key=="prefix").unwrap().1.into_owned();
            let log=prefix.starts_with("log/");
            let second=request.url.query_pairs().any(|(key,value)|key=="continuation-token" && value=="next");
            let suffix=if log {format!("<Contents><Key>log/unique-docs/{:020}</Key><LastModified>2026-11-29T00:00:00Z</LastModified><Size>1</Size></Contents>",if second {1002}else{1})}else{String::new()};
            let continuation=if log && !second {"<NextContinuationToken>next</NextContinuationToken>"}else{""};
            ResponseTemplate::new(200).set_body_string(format!("<ListBucketResult><Name>test</Name><Prefix>{prefix}</Prefix><IsTruncated>{}</IsTruncated>{continuation}{suffix}</ListBucketResult>",log && !second))
        }).mount(&server).await;
        let mut config = super::super::tests::config(&server.uri());
        config.io_timeout = Duration::from_secs(2);
        let cursor = Cursor {
            slot: 1,
            source_seq: 0,
            hash: "prior".into(),
        };
        assert!(matches!(
            config
                .next_log_object("docs", "unique-docs", &cursor)
                .await
                .unwrap(),
            NextLogObject::Hole
        ));
        let stats = config.traffic.snapshot();
        assert_eq!(stats["get_requests"], 1);
        assert_eq!(stats["list_requests"], 3);
        assert!(stats["response_payload_bytes"].as_u64().unwrap() > 0);
        Mock::given(method("GET"))
            .and(wiremock::matchers::path("/test/failure"))
            .respond_with(ResponseTemplate::new(503).set_body_bytes(b"failure".to_vec()))
            .mount(&server)
            .await;
        let before = server.received_requests().await.unwrap().len();
        assert!(config.get("failure").await.is_err());
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            before + 3,
            "one failed logical GET makes exactly three transport attempts"
        );
        let after = config.traffic.snapshot();
        assert_eq!(after["get_requests"], 4);
        assert_eq!(
            after["response_payload_bytes"].as_u64().unwrap(),
            stats["response_payload_bytes"].as_u64().unwrap() + 3 * b"failure".len() as u64
        );
    }
}
