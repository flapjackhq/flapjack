//! Classified pre-listener exit; no runtime hold is converted into an exit.
use std::error::Error;

pub const STARTUP_REBUILD_EXIT_CODE: i32 = 75;

#[derive(Debug)]
pub(crate) struct StartupRebuildRestart;

impl std::fmt::Display for StartupRebuildRestart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("startup discovered a durable HA rebuild marker; restart once to quarantine and restore")
    }
}
impl Error for StartupRebuildRestart {}

/// Inspect types, never an error message. IO wrappers retain the typed cause.
pub fn exit_code(error: &(dyn Error + 'static)) -> Option<i32> {
    if error.is::<StartupRebuildRestart>() {
        return Some(STARTUP_REBUILD_EXIT_CODE);
    }
    if let Some(io) = error.downcast_ref::<std::io::Error>() {
        return io.get_ref().and_then(|inner| exit_code(inner));
    }
    error.source().and_then(exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn startup_exit_classification_survives_io_but_rejects_lookalike_text() {
        let classified = std::io::Error::other(StartupRebuildRestart);
        assert_eq!(exit_code(&classified), Some(75));
        let ordinary = std::io::Error::other(StartupRebuildRestart.to_string());
        assert_eq!(exit_code(&ordinary), None);
    }
}
