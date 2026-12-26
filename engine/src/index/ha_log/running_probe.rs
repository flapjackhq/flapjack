//! One observer owns store reads; the uploader never waits for those reads.
use super::*;
#[path = "renewal_probe.rs"]
mod renewal;
const RENEWAL_CHECK_INTERVAL: Duration = Duration::from_secs(1);

pub(in crate::index::ha_log) async fn run_observer(
    manager: Weak<IndexManager>,
    log: Weak<HaLog>,
    context: HaIndexContext,
) {
    let upload = &context.upload;
    loop {
        let request = upload.probe_request.notified();
        let stop = upload.stop_wake.notified();
        let held = upload.held_wake.notified();
        tokio::pin!(request, stop, held);
        request.as_mut().enable();
        stop.as_mut().enable();
        held.as_mut().enable();
        if upload.stopped.load(Ordering::Acquire)
            || upload.retired.load(Ordering::Acquire)
            || upload.held.lock().unwrap().is_some()
        {
            return;
        }
        tokio::select! {
            biased;
            _ = &mut stop => return,
            _ = &mut held => return,
            _ = &mut request => {},
            _ = tokio::time::sleep(RENEWAL_CHECK_INTERVAL) => {
                let journal = upload.journal.lock().await;
                if journal.role != Role::Writer || !is_renewing(&journal) { continue; }
            }
        }
        let (Some(manager), Some(log)) = (manager.upgrade(), log.upgrade()) else {
            return;
        };
        if context.check_current(&log).is_err() {
            return;
        }
        let tenant = context.registration().tenant_id;
        let force = upload.probe_force.swap(false, Ordering::AcqRel);
        // These are only reads: retirement may cancel them safely, unlike PUTs.
        let result = tokio::select! {
            result = observe_running_writer(&manager, &upload.config, &tenant, upload, force) => result,
            _ = &mut stop => return,
            _ = &mut held => return,
        };
        if let Err(error) = result {
            upload.invalidate_end();
            tracing::warn!(tenant,%error,"HA idle writer probe did not establish an outcome");
        }
    }
}

fn writer_active(
    manager: &IndexManager,
    tenant: &str,
    upload: &IndexUpload,
    journal: &Journal,
) -> bool {
    // Activation can precede manager.ha_log publication. Once published,
    // require the registry generation too; retirement invalidates either case.
    !upload.stopped.load(Ordering::Acquire)
        && !upload.retired.load(Ordering::Acquire)
        && manager.ha_log().is_none_or(|log| {
            log.index_context(tenant)
                .is_some_and(|context| context.generation() == upload.generation)
        })
        && journal.role == Role::Writer
        && upload.held.lock().unwrap().is_none()
}

fn is_renewing(journal: &Journal) -> bool {
    journal.promotion_intent.is_some() || journal.promotion_plan.is_some()
}
fn active(manager: &IndexManager, tenant: &str, upload: &IndexUpload, journal: &Journal) -> bool {
    writer_active(manager, tenant, upload, journal) && !is_renewing(journal)
}

// A renewal can start after the phase capture. Do not wait behind its I/O
// before switching to the foreign-only read, including at normal proof use.
async fn normal_gate(upload: &IndexUpload) -> Option<tokio::sync::MutexGuard<'_, ()>> {
    let gate = upload.apply_gate.lock();
    tokio::pin!(gate);
    loop {
        tokio::select! {
            acquired = &mut gate => return Some(acquired),
            _ = tokio::time::sleep(RENEWAL_CHECK_INTERVAL) => {
                if is_renewing(&*upload.journal.lock().await) {
                    upload.probe_request.notify_one();
                    return None;
                }
            }
        }
    }
}

fn floor(upload: &IndexUpload) -> Option<u64> {
    upload
        .verified_snapshot
        .lock()
        .unwrap()
        .as_ref()
        .map(|(_, note)| note.floor)
}

fn own_progress(before: &Journal, now: &Journal, target: u64) -> bool {
    now.identity == before.identity
        && now.own_writer_id == before.own_writer_id
        && now.leadership == before.leadership
        && now.cursor.slot >= target
}

pub(in crate::index::ha_log) async fn observe_running_writer(
    manager: &IndexManager,
    config: &HaLogConfig,
    tenant: &str,
    upload: &IndexUpload,
    mut force_full: bool,
) -> Result<()> {
    let _serial = upload.probe_serial.lock().await;
    let renewal = {
        let journal = upload.journal.lock().await;
        (writer_active(manager, tenant, upload, &journal) && is_renewing(&journal))
            .then(|| journal.clone())
    };
    if let Some(snapshot) = renewal {
        return renewal::observe(manager, config, tenant, upload, snapshot).await;
    }
    // Keep this goal across retries: do not chase a moving busy cursor.
    let mut target = None;
    loop {
        let progress = upload.probe_progress.notified();
        tokio::pin!(progress);
        progress.as_mut().enable();
        let (before, known_floor) = {
            let Some(_gate) = normal_gate(upload).await else {
                return Ok(());
            };
            let journal = upload.journal.lock().await;
            if !active(manager, tenant, upload, &journal) {
                if is_renewing(&journal) {
                    upload.probe_request.notify_one();
                }
                return Ok(());
            }
            (journal.clone(), floor(upload))
        };
        let target = *target.get_or_insert(
            before
                .pending
                .as_ref()
                .map_or(before.cursor.slot, |p| p.slot)
                .checked_add(1)
                .ok_or_else(|| invalid("slot exhausted"))?,
        );
        #[cfg(test)]
        upload.before_probe_read().await;
        let read_full = force_full;
        let read = async {
            let mut position = before.clone();
            let mut result = upload.read_next(config, tenant, &position, read_full).await;
            let mut settled = None;
            if let Ok(Some(NextLogObject::Object(bytes))) = &result {
                if position.pending_wire.as_deref().map(str::as_bytes) == Some(bytes.as_slice()) {
                    position.cursor = checked_pending(&position, tenant, bytes)?;
                    position.pending = None;
                    position.pending_wire = None;
                    settled = Some(bytes.clone());
                    result = upload.read_next(config, tenant, &position, true).await;
                }
            }
            Ok::<_, FlapjackError>((settled, result))
        };
        tokio::pin!(read);
        let (settled, result) = loop {
            tokio::select! {
                biased;
                answer = &mut read => break answer?,
                _ = tokio::time::sleep(RENEWAL_CHECK_INTERVAL) => {
                    let journal = upload.journal.lock().await;
                    if is_renewing(&journal) { upload.probe_request.notify_one(); return Ok(()); }
                }
                _ = &mut progress => {
                    {
                        let journal = upload.journal.lock().await;
                        if is_renewing(&journal) { upload.probe_request.notify_one(); return Ok(()); }
                    }
                    let Some(_gate) = normal_gate(upload).await else { return Ok(()); };
                    let journal = upload.journal.lock().await;
                    if !active(manager, tenant, upload, &journal) { return Ok(()); }
                    // Successful immutable own slots through target supersede
                    // this read, without publishing its stale End. A writer
                    // cannot successfully PUT through an occupied foreign slot.
                    if own_progress(&before, &journal, target) { upload.invalidate_end(); return Ok(()); }
                    progress.set(upload.probe_progress.notified());
                    progress.as_mut().enable();
                }
            }
        };
        #[cfg(test)]
        upload.before_probe_use().await;
        let Some(_gate) = normal_gate(upload).await else {
            return Ok(());
        };
        let mut journal = upload.journal.lock().await;
        if !active(manager, tenant, upload, &journal) {
            if is_renewing(&journal) {
                upload.probe_request.notify_one();
            }
            return Ok(());
        }
        let unchanged = journal.cursor == before.cursor
            && journal.pending_wire == before.pending_wire
            && journal.leadership == before.leadership
            && journal.own_writer_id == before.own_writer_id
            && journal.identity == before.identity
            && floor(upload) == known_floor;
        if !unchanged {
            upload.invalidate_end();
            // A takeover is final only if its immutable hash chain and newer
            // leadership also validate against the CURRENT cursor. This covers
            // own S settling while its successor S+1 was being read.
            if let Ok(Some(NextLogObject::Object(bytes))) = &result {
                if fence_takeover(manager, tenant, upload, &journal, bytes)? {
                    return Ok(());
                }
            }
            if own_progress(&before, &journal, target) {
                return Ok(());
            }
            // A concurrent settlement must not let cached End hide the tail.
            force_full = true;
            continue;
        }
        if let Some(bytes) = settled {
            confirm_observed_pending(manager, tenant, upload, &mut journal, &bytes)?;
        }
        upload.record_probe(&result);
        match result? {
            Some(NextLogObject::RestoreRequired(_)) => rebuild::mark(
                manager,
                tenant,
                upload,
                &journal,
                "writer is below the snapshot floor; rebuild on restart",
            )?,
            Some(NextLogObject::Hole) => hold(upload, "log hole prevents writer progress"),
            Some(NextLogObject::Object(bytes)) => {
                if !fence_takeover(manager, tenant, upload, &journal, &bytes)? {
                    hold(upload, "unexpected next object; writer stopped and held");
                }
            }
            Some(NextLogObject::End) | None => {}
        }
        return Ok(());
    }
}
