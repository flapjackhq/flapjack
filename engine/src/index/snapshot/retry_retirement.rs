use super::*;
use crate::index::ha_log::task_numbers::retry_results::{
    now_ms, Ledger, ProjectionOwner, FILE, RETENTION_MS,
};
pub(super) fn enabled() -> bool {
    std::env::var("FLAPJACK_HA_RETRY_RESULTS").as_deref() == Ok("1")
}
fn retire(source: &Path) -> Result<bool> {
    crate::index::utils::durable_remove_file(&source.join(FILE))?;
    Ok(false)
}
/// The permit and the runtime caller's lifetime pin survive blocking IO.
pub(super) fn keep(
    owner: &ProjectionOwner,
    oplog: &crate::index::oplog::OpLog,
    source: &Path,
) -> Result<bool> {
    if enabled() {
        return Ok(true);
    }
    let metadata = match std::fs::symlink_metadata(source.join(FILE)) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let loaded = metadata
        .is_file()
        .then(|| Ledger::load(oplog, source, oplog.committed_seq()?.unwrap_or(0)));
    let mut ledger = match loaded {
        Some(Ok(ledger)) => ledger,
        _ => {
            tracing::warn!(
                file = FILE,
                "damaged retry history ignored while protection is OFF"
            );
            return retire(source);
        }
    };
    // Only protected receipts/row marks own retry retention. Generic task
    // frames also describe ordinary saves and cannot establish an OFF cutoff.
    let actual = ledger
        .entries
        .values()
        .map(|(_, record)| record.expires)
        .chain(ledger.progress.values().map(|(expiry, _)| *expiry))
        .max()
        .unwrap_or(0);
    let old = ledger.off_until;
    let now = now_ms();
    let ceiling = now.saturating_add(RETENTION_MS);
    if actual > ceiling || old.is_some_and(|until| until == 0 || until > ceiling) {
        tracing::warn!(file = FILE, "invalid OFF retry retirement deadline ignored");
        return retire(source);
    }
    let until = old.unwrap_or(0).max(actual);
    if until <= now {
        // Directory sync makes absence durable; interrupted retirement can
        // leave the old ledger to retry, never a newly published empty owner.
        return retire(source);
    }
    if old != Some(until) {
        ledger.off_until = Some(until);
        owner.persist_retirement(&ledger)?;
    }
    Ok(true)
}

pub(super) fn best_effort<T>(result: Result<T>, fallback: T) -> Result<T> {
    match result {
        Err(error) if !enabled() => {
            tracing::warn!(file = FILE, %error, "retry history error ignored while protection is OFF");
            Ok(fallback)
        }
        result => result,
    }
}
