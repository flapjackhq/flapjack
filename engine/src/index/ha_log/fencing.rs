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
    if object.record_type != "takeover"
        || object.writer_id == journal.own_writer_id
        || journal.leadership.after(&object).is_err()
    {
        return Ok(false);
    }
    // Conservatively rebuild even a clean writer. An admission may be in flight
    // while we inspect the disk, so a dirty/clean classification cannot be trusted.
    // Leave cursor, pending bytes and confirmed source EXACTLY where they were.
    rebuild::mark_superseded(manager, tenant, upload, journal)?;
    Ok(true)
}

#[path = "running_probe.rs"]
mod running_probe;
pub(super) use running_probe::{observe_running_writer, run_observer};

pub(super) async fn observe_writer(
    manager: &IndexManager,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
    force_full: bool,
) -> Result<()> {
    let _serial = upload.probe_serial.lock().await;
    let _gate = upload.apply_gate.lock().await;
    let mut journal = upload.journal.lock().await;
    let mut force_full = force_full;
    loop {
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
                    // Reuse the exact settlement validation, with the bytes
                    // already read: no second GET of the own slot is needed.
                    super::confirm_observed_pending(manager, tenant, upload, &mut journal, &bytes)?;
                    force_full = true;
                    continue;
                }
                if !fence_takeover(manager, tenant, upload, &journal, &bytes)? {
                    hold(upload, "unexpected next object; writer stopped and held");
                }
            }
        }
        break;
    }
    Ok(())
}

pub(super) fn hold(upload: &IndexUpload, reason: &str) {
    upload.invalidate_end();
    upload.writable.store(false, Ordering::Release);
    upload.set_hold(reason.to_owned());
}

#[cfg(test)]
impl IndexUpload {
    pub(super) async fn before_probe_read(&self) {
        let hook = self.before_probe_read.lock().unwrap().take();
        if let Some((arrived, release)) = hook {
            arrived.notify_one();
            release.notified().await;
        }
    }
    pub(super) async fn before_probe_use(&self) {
        let hook = self.before_probe_use.lock().unwrap().take();
        if let Some((arrived, release)) = hook {
            arrived.notify_one();
            release.notified().await;
        }
    }
}
