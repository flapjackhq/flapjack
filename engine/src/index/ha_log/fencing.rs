//! A superseded writer never applies foreign source coordinates to its own tasks.
use super::*;

pub(super) fn fence_takeover(
    manager: &IndexManager,
    tenant: &str,
    upload: &IndexUpload,
    journal: &Journal,
    bytes: &[u8],
) -> Result<bool> {
    let Ok((object, _)) =
        LogObject::decode_stored_after(bytes, tenant, &journal.identity, &journal.cursor)
    else {
        return Ok(false);
    };
    if object.record_type != "takeover" || journal.leadership.after(&object).is_err() {
        return Ok(false);
    }
    // Conservatively rebuild even a clean writer. An admission may be in flight
    // while we inspect the disk, so a dirty/clean classification cannot be trusted.
    // Leave cursor, pending bytes and confirmed source EXACTLY where they were.
    rebuild::mark(
        manager,
        tenant,
        upload,
        journal,
        "writer superseded by a confirmed takeover; rebuild on restart",
    )?;
    Ok(true)
}

pub(super) async fn observe_writer(
    manager: &IndexManager,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
    force_full: bool,
) -> Result<()> {
    let _gate = upload.apply_gate.lock().await;
    let journal = upload.journal.lock().await;
    if journal.role != Role::Writer || upload.held.lock().unwrap().is_some() {
        return Ok(());
    }
    // A transport failure is not absence and does not change any coordinates.
    match upload
        .probe_next(config, tenant, &journal, force_full)
        .await?
    {
        Some(NextLogObject::End) | None => {}
        Some(NextLogObject::RestoreRequired(_)) => rebuild::mark(
            manager,
            tenant,
            upload,
            &journal,
            "writer is below the snapshot floor; rebuild on restart",
        )?,
        Some(NextLogObject::Hole) => hold(upload, "log hole prevents writer progress"),
        Some(NextLogObject::Object(bytes)) => {
            if journal
                .pending_wire
                .as_ref()
                .is_some_and(|wire| wire.as_bytes() == bytes.as_slice())
            {
                // The existing uncertainty path must settle the exact own slot.
                return Ok(());
            }
            if !fence_takeover(manager, tenant, upload, &journal, &bytes)? {
                hold(upload, "unexpected next object; writer stopped and held");
            }
        }
    }
    Ok(())
}

pub(super) fn hold(upload: &IndexUpload, reason: &str) {
    upload.invalidate_end();
    upload.writable.store(false, Ordering::Release);
    *upload.held.lock().unwrap() = Some(reason.to_owned());
}
