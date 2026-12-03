//! A durable claim is distinct from the locally applied position.
use super::replay::{apply_group, committed_position, save_progress};
use super::*;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PromotionPlan {
    base: Cursor,
    base_leadership: Leadership,
    checked: Vec<Cursor>,
    leadership: Leadership,
    claim: Option<Cursor>,
    abandoned: bool,
    writer_refresh: bool,
}

impl PromotionPlan {
    fn new(journal: &Journal) -> Self {
        Self {
            base: journal.cursor.clone(),
            base_leadership: journal.leadership.clone(),
            checked: Vec::new(),
            leadership: journal.leadership.clone(),
            claim: None,
            abandoned: false,
            writer_refresh: journal.role == Role::Writer,
        }
    }
    fn end(&self) -> &Cursor {
        self.checked.last().unwrap_or(&self.base)
    }
    fn goal(&self) -> &Cursor {
        self.claim.as_ref().unwrap_or_else(|| self.end())
    }
    fn expected(&self, slot: u64) -> Option<&Cursor> {
        let index = usize::try_from(slot.checked_sub(self.base.slot)?.checked_sub(1)?).ok()?;
        self.checked
            .get(index)
            .or_else(|| self.claim.as_ref().filter(|cursor| cursor.slot == slot))
    }
    pub(super) fn claimed_slot(&self) -> Option<u64> {
        self.claim.as_ref().map(|cursor| cursor.slot)
    }
    pub(super) fn pending_base(&self) -> (&Cursor, &Leadership) {
        (self.end(), &self.leadership)
    }

    pub(super) fn validate(&self, journal: &Journal, tenant: &str) -> Result<()> {
        let number = journal
            .promotion_intent
            .ok_or_else(|| invalid("plan has no recorded promotion intent"))?;
        let mut previous = &self.base;
        for cursor in &self.checked {
            if previous.slot.checked_add(1) != Some(cursor.slot)
                || cursor.source_seq < previous.source_seq
                || cursor.hash.len() != 64
                || !cursor.hash.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(invalid("invalid checked promotion chain"));
            }
            previous = cursor;
        }
        if journal.cursor != self.base
            && self.expected(journal.cursor.slot) != Some(&journal.cursor)
        {
            return Err(invalid("applied cursor is outside the promotion plan"));
        }
        if journal.cursor == self.base && journal.leadership != self.base_leadership {
            return Err(invalid("promotion base intent differs from applied intent"));
        }
        if self.abandoned
            && (self.claim.is_some()
                || journal.pending.is_some()
                || self.leadership.promotion_number < number)
        {
            return Err(invalid("invalid abandoned promotion plan"));
        }
        if let Some(pending) = &journal.pending {
            let wire = journal
                .pending_wire
                .as_ref()
                .ok_or_else(|| invalid("claim has no immutable bytes"))?;
            let (object, cursor) = LogObject::decode_stored_after(
                wire.as_bytes(),
                tenant,
                &journal.identity,
                self.end(),
            )?;
            if object.record_type != "takeover"
                || object.writer_id != journal.own_writer_id
                || object.promotion_number != number
                || !pending.same_batch_header(&object)
            {
                return Err(invalid("claim does not match its recorded promotion"));
            }
            self.leadership.after(&object)?;
            if self.claim.as_ref().is_some_and(|claim| *claim != cursor)
                || (self.claim.is_some() && journal.takeover_slot != Some(cursor.slot))
            {
                return Err(invalid(
                    "claimed slot differs from immutable takeover bytes",
                ));
            }
        } else if self.claim.is_some() {
            return Err(invalid("claimed promotion has no pending takeover"));
        }
        Ok(())
    }
}

/// The existing per-index worker owns this future, independent of HTTP waits.
pub(super) async fn drive(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
) -> Result<bool> {
    let _gate = upload.apply_gate.lock().await;
    if upload.stopped.load(Ordering::Acquire) || upload.held.lock().unwrap().is_some() {
        return Ok(false);
    }
    let result = drive_locked(manager, config, tenant, upload).await;
    // Release a request's global mutation permit only at a terminal boundary,
    // while the same apply gate still prevents a subsequent intent entering.
    if upload.journal.lock().await.promotion_intent.is_none()
        || upload.held.lock().unwrap().is_some()
    {
        upload.promotion_permit.lock().unwrap().take();
    }
    result
}

async fn drive_locked(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
) -> Result<bool> {
    let mut journal = upload.journal.lock().await.clone();
    let Some(number) = journal.promotion_intent else {
        return Ok(false);
    };
    upload.writable.store(false, Ordering::Release);
    if journal.promotion_plan.is_none() && journal.role == Role::Writer {
        journal = settle_writer(manager, config, tenant, upload).await?;
    }
    if journal.promotion_plan.is_none()
        && !prepare_plan(manager, config, tenant, upload, &mut journal, number).await?
    {
        return Ok(false);
    }
    if !settle_claim(manager, config, tenant, upload, &mut journal, number).await? {
        return Ok(false);
    }
    apply_plan(manager, config, tenant, upload, &mut journal).await
}

async fn settle_writer(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
) -> Result<Journal> {
    // A writer snapshot may already hold quiesce and still need this apply
    // gate. Yield rather than waiting on its fence while retaining the gate.
    // A snapshot starting after our freeze cannot pass writer confirmation.
    use crate::index::manager::publication;
    let target = publication::PublicationTarget::new(tenant)?;
    if publication::publication_admission_is_fenced(&manager.base_path, &target) {
        return Err(invalid(
            "writer refresh is waiting for an existing publication fence",
        ));
    }
    // Freeze first, then drain admissions already holding the canonical
    // publication pin. An unpaced producer cannot extend this suffix.
    let _quiesce = manager.quiesce_tenant(&tenant.to_owned()).await?;
    loop {
        if upload.stopped.load(Ordering::Acquire) || upload.retired.load(Ordering::Acquire) {
            return Err(invalid("identity retired during promotion"));
        }
        match upload_once(manager, config, tenant, upload).await {
            Ok(true) => return Err(invalid("previous writer batch is not settled")),
            Ok(false) => {}
            Err(error) => {
                fencing::hold(upload, "previous writer suffix could not be settled");
                return Err(error);
            }
        }
        let journal = upload.journal.lock().await.clone();
        if committed_position(manager, tenant)? == journal.cursor.source_seq
            && journal.pending.is_none()
        {
            return Ok(journal);
        }
    }
}

async fn prepare_plan(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
    journal: &mut Journal,
    number: u64,
) -> Result<bool> {
    let mut plan = PromotionPlan::new(journal);
    if journal.pending.is_none() {
        if journal.leadership.promotion_number >= number {
            journal.promotion_intent = None;
            save_progress(manager, tenant, upload, journal).await?;
            return Ok(false);
        }
        loop {
            if upload.stopped.load(Ordering::Acquire) || upload.retired.load(Ordering::Acquire) {
                return Err(invalid("identity retired during promotion"));
            }
            match config
                .next_log_object(tenant, &journal.identity, plan.end())
                .await?
            {
                NextLogObject::Object(bytes) => {
                    if plan.writer_refresh {
                        if !fencing::fence_takeover(manager, tenant, upload, journal, &bytes)? {
                            fencing::hold(upload, "foreign next object during writer refresh");
                        }
                        return Ok(false);
                    }
                    let (object, cursor) = LogObject::decode_stored_after(
                        &bytes,
                        tenant,
                        &journal.identity,
                        plan.end(),
                    )?;
                    plan.leadership = plan.leadership.after(&object)?;
                    plan.checked.push(cursor);
                    if plan.leadership.promotion_number >= number {
                        plan.abandoned = true;
                        break;
                    }
                }
                NextLogObject::End => break,
                NextLogObject::Hole => {
                    upload.invalidate_end();
                    if plan.writer_refresh {
                        fencing::hold(upload, "log hole during writer refresh");
                    }
                    journal.promotion_intent = None;
                    save_progress(manager, tenant, upload, journal).await?;
                    return Ok(false);
                }
                NextLogObject::RestoreRequired(_) => {
                    rebuild::mark(
                        manager,
                        tenant,
                        upload,
                        journal,
                        "promotion is below the snapshot floor",
                    )?;
                    journal.promotion_intent = None;
                    save_progress(manager, tenant, upload, journal).await?;
                    return Ok(false);
                }
            }
        }
    }
    // A legacy pending claim already had a full End check before its exact
    // bytes were synced. Upgrade it without changing its bytes or slot.
    journal.promotion_plan = Some(plan);
    save_progress(manager, tenant, upload, journal).await?;
    Ok(true)
}

async fn settle_claim(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
    journal: &mut Journal,
    number: u64,
) -> Result<bool> {
    while !journal.promotion_plan.as_ref().unwrap().abandoned
        && journal.promotion_plan.as_ref().unwrap().claim.is_none()
    {
        if upload.stopped.load(Ordering::Acquire) || upload.retired.load(Ordering::Acquire) {
            return Err(invalid("identity retired during promotion"));
        }
        let fresh = journal.pending.is_none();
        if fresh {
            let plan = journal.promotion_plan.as_ref().unwrap();
            let mut object = LogObject::new(
                tenant,
                &journal.identity,
                plan.end(),
                vec![],
                &journal.own_writer_id,
                number,
            )?;
            object.record_type = "takeover".into();
            object.validate_after(tenant, &journal.identity, plan.end())?;
            journal.pending_wire = Some(serde_json::to_string(&object)?);
            journal.pending = Some(object);
            save_progress(manager, tenant, upload, journal).await?;
        }
        journal
            .promotion_plan
            .as_ref()
            .unwrap()
            .validate(journal, tenant)?;
        let pending = journal.pending.as_ref().unwrap();
        let key = log_key(&journal.identity, pending.slot);
        let wire = journal.pending_wire.as_ref().unwrap().as_bytes();
        let bytes = if fresh && config.create(&key, wire).await.is_ok() {
            wire.to_vec()
        } else {
            match config.get(&key).await? {
                Some(bytes) => bytes,
                None => {
                    save_progress(manager, tenant, upload, journal).await?;
                    let _ = config.create(&key, wire).await;
                    config.get(&key).await?.ok_or_else(|| {
                        invalid("pending takeover still missing after same-slot resend")
                    })?
                }
            }
        };
        let plan = journal.promotion_plan.as_ref().unwrap();
        let (object, cursor) =
            LogObject::decode_stored_after(&bytes, tenant, &journal.identity, plan.end())?;
        let leadership = plan.leadership.after(&object)?;
        if bytes == wire {
            journal.takeover_slot = Some(cursor.slot);
            journal.promotion_plan.as_mut().unwrap().claim = Some(cursor);
        } else {
            if plan.writer_refresh {
                if !fencing::fence_takeover(manager, tenant, upload, journal, &bytes)? {
                    fencing::hold(upload, "writer refresh slot belongs to another object");
                }
                return Ok(false);
            }
            journal.pending = None;
            journal.pending_wire = None;
            journal.promotion_slots_lost = journal.promotion_slots_lost.saturating_add(1);
            let plan = journal.promotion_plan.as_mut().unwrap();
            plan.checked.push(cursor);
            plan.leadership = leadership;
            plan.abandoned = plan.leadership.promotion_number >= number;
        }
        save_progress(manager, tenant, upload, journal).await?;
    }
    Ok(true)
}

async fn apply_plan(
    manager: &Arc<IndexManager>,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
    journal: &mut Journal,
) -> Result<bool> {
    #[cfg(any(test, feature = "fault-injection"))]
    if journal.promotion_plan.as_ref().unwrap().claim.is_some() {
        while std::env::var_os("FLAPJACK_HA_TEST_HOLD_PROMOTION_APPLY_FILE")
            .is_some_and(|path| Path::new(&path).exists())
        {
            if upload.stopped.load(Ordering::Acquire) || upload.retired.load(Ordering::Acquire) {
                return Err(invalid("identity retired during promotion"));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    while journal.cursor != *journal.promotion_plan.as_ref().unwrap().goal() {
        let mut group = ReplayGroup::new(journal.cursor.clone(), journal.leadership.clone());
        loop {
            if upload.stopped.load(Ordering::Acquire) || upload.retired.load(Ordering::Acquire) {
                return Err(invalid("identity retired during promotion"));
            }
            let plan = journal.promotion_plan.as_ref().unwrap();
            let next = group
                .cursor
                .slot
                .checked_add(1)
                .ok_or_else(|| invalid("slot exhausted"))?;
            let expected = plan
                .expected(next)
                .ok_or_else(|| invalid("promotion apply left its checked plan"))?;
            let bytes = config
                .get(&log_key(&journal.identity, next))
                .await?
                .ok_or_else(|| invalid("checked promotion object is missing"))?;
            if sha256(&bytes) != expected.hash {
                fencing::hold(upload, "checked promotion object changed bytes");
                return Err(invalid("checked promotion object changed bytes"));
            }
            if group.objects > 0
                && group.encoded_bytes.saturating_add(bytes.len()) > MAX_ENTRIES_BYTES
            {
                break;
            }
            group.push(tenant, &journal.identity, &bytes)?;
            if group.cursor != *expected {
                return Err(invalid("checked promotion source coordinates changed"));
            }
            if group.cursor == *plan.goal() || group.encoded_bytes >= MAX_ENTRIES_BYTES {
                break;
            }
        }
        apply_group(manager, tenant, upload, journal, group).await?;
    }
    super::replay::require_committed_end(manager, tenant, upload, journal)?;
    let won = !journal.promotion_plan.as_ref().unwrap().abandoned;
    journal.role = if won { Role::Writer } else { Role::Follower };
    journal.pending = None;
    journal.pending_wire = None;
    journal.promotion_intent = None;
    journal.promotion_plan = None;
    if let Err(error) = journal.save(&manager.base_path.join(tenant).join(STATE_FILE)) {
        fencing::hold(upload, "settled promotion journal persistence failed");
        return Err(error);
    }
    {
        // HTTP waiters must see intent clearance and readiness together.
        // A visible Writer/None with writable=false otherwise reports a
        // spurious refusal after this engine has already won the slot.
        let mut live = upload.journal.lock().await;
        *live = journal.clone();
        upload
            .confirmed
            .store(journal.cursor.source_seq, Ordering::Release);
        upload.writable.store(won, Ordering::Release);
    }
    upload.note_object();
    Ok(won)
}
