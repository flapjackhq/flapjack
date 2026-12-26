//! Renewal observation may fence foreign evidence; it never owns settlement.
use super::*;

fn read_base(journal: &Journal, tenant: &str) -> Result<Journal> {
    let mut base = journal.clone();
    if let Some(plan) = journal.promotion_plan.as_ref() {
        if let Some(slot) = plan.claimed_slot() {
            // A pending proposal alone is not proof that our slot was stored.
            plan.validate(journal, tenant)?;
            let wire = journal
                .pending_wire
                .as_ref()
                .ok_or_else(|| invalid("stored claim has no bytes"))?;
            let (parent, leadership) = plan.pending_base();
            let (claim, cursor) =
                LogObject::decode_stored_after(wire.as_bytes(), tenant, &journal.identity, parent)?;
            if claim.record_type != "takeover"
                || claim.writer_id != journal.own_writer_id
                || cursor.slot != slot
            {
                return Err(invalid("renewal proof is not the stored own claim"));
            }
            if cursor.slot > base.cursor.slot {
                base.leadership = leadership.after(&claim)?;
                base.cursor = cursor;
            }
        }
    }
    Ok(base)
}

pub(super) async fn observe(
    manager: &IndexManager,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
    snapshot: Journal,
) -> Result<()> {
    let base = read_base(&snapshot, tenant)?;
    let next = base
        .cursor
        .slot
        .checked_add(1)
        .ok_or_else(|| invalid("slot exhausted"))?;
    let Some(bytes) = config.get(&log_key(&base.identity, next)).await? else {
        return Ok(());
    };
    let Ok((object, _)) =
        LogObject::decode_stored_after(&bytes, tenant, &base.identity, &base.cursor)
    else {
        return Ok(());
    };
    if object.record_type != "takeover"
        || object.writer_id == base.own_writer_id
        || base.leadership.after(&object).is_err()
    {
        return Ok(());
    }
    // No apply gate was needed to read the proof. Only its use competes with
    // renewal, and both bases are recomputed from the current live journal.
    let _gate = upload.apply_gate.lock().await;
    let journal = upload.journal.lock().await;
    if !writer_active(manager, tenant, upload, &journal) {
        return Ok(());
    }
    if fence_takeover(manager, tenant, upload, &journal, &bytes)? {
        return Ok(());
    }
    let current = read_base(&journal, tenant)?;
    if current.cursor != journal.cursor {
        fence_takeover(manager, tenant, upload, &current, &bytes)?;
    }
    Ok(())
}
