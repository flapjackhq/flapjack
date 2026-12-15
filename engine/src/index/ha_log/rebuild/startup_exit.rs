//! One durable classified exit for a rebuild first discovered before serving.
use super::*;
use std::io::Write;

/// Snapshot before activation. Runtime holds never call this startup-only seam.
pub struct StartupRebuildWatch {
    base: PathBuf,
    candidates: Vec<(String, String, String)>,
}

fn receipt_path(base: &Path, tenant: &str) -> PathBuf {
    base.join(format!(".ha-startup-rebuild-exit-{tenant}"))
}

impl StartupRebuildWatch {
    pub fn capture(base: &Path, config: &HaLogConfig) -> Self {
        let candidates = config
            .identities
            .iter()
            .filter_map(|(tenant, identity)| {
                let prefix = config.startup_index_config(tenant).ok()?.prefix;
                let path = marker_path(base, tenant).ok()?;
                // Unknown metadata/permissions conservatively suppress an exit.
                match std::fs::symlink_metadata(path) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        Some((tenant.clone(), identity.clone(), prefix))
                    }
                    _ => None,
                }
            })
            .collect();
        Self {
            base: base.to_owned(),
            candidates,
        }
    }

    /// Claim BEFORE returning the classified error. A crash after this claim
    /// consumes the one exit too; subsequent failure remains an ordinary HOLD.
    pub fn claim_restart(&self) -> bool {
        for (tenant, identity, prefix) in &self.candidates {
            match self.claim_one(tenant, identity, prefix) {
                Ok(true) => return true,
                Ok(false) => (),
                Err(error) => {
                    tracing::warn!(tenant, %error, "startup rebuild exit not claimed; keeping the index held")
                }
            }
        }
        false
    }

    fn claim_one(&self, tenant: &str, identity: &str, prefix: &str) -> Result<bool> {
        let bytes = match std::fs::read(marker_path(&self.base, tenant)?) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let mark: RebuildMark = serde_json::from_slice(&bytes)?;
        if mark.format != 1 || mark.identity != identity || mark.prefix != prefix {
            return Ok(false);
        }
        let mut receipt = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(receipt_path(&self.base, tenant))
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        // A partial receipt also suppresses further exits. Never erase it on a
        // failed write/sync, which would turn a disk failure into a restart loop.
        receipt.write_all(&bytes)?;
        receipt.sync_all()?;
        std::fs::File::open(&self.base)?.sync_all()?;
        Ok(true)
    }
}

pub(super) fn finish_receipt(base: &Path, tenant: &str) -> Result<()> {
    match std::fs::remove_file(receipt_path(base, tenant)) {
        Ok(()) => std::fs::File::open(base)?.sync_all()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn mark(base: &Path, config: &HaLogConfig) {
        let value = RebuildMark {
            format: 1,
            identity: config.identities["docs"].clone(),
            prefix: config.prefix.clone(),
            reason: "confirmed takeover".into(),
        };
        atomic_write(
            &marker_path(base, "docs").unwrap(),
            &serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
    }
    #[test]
    fn startup_exit_claim_is_durable_once_per_marker() {
        let root = tempfile::tempdir().unwrap();
        let mut config = crate::index::ha_log::tests::config("http://127.0.0.1:1");
        config.prepare_registrations(root.path()).unwrap();
        let watch = StartupRebuildWatch::capture(root.path(), &config);
        mark(root.path(), &config);
        assert!(watch.claim_restart());
        assert!(!watch.claim_restart());
        assert!(!StartupRebuildWatch::capture(root.path(), &config).claim_restart());
        assert!(!std::fs::read(receipt_path(root.path(), "docs"))
            .unwrap()
            .is_empty());
        finish_rebuild(root.path(), "docs").unwrap();
        let next = StartupRebuildWatch::capture(root.path(), &config);
        mark(root.path(), &config);
        assert!(
            next.claim_restart(),
            "a later marker may request its own one restart"
        );
    }
    #[test]
    fn startup_exit_uses_persisted_index_prefix_instead_of_engine_default() {
        for (marker_uses_registered_prefix, expected_exit) in [(true, true), (false, false)] {
            let root = tempfile::tempdir().unwrap();
            let mut persisted = crate::index::ha_log::tests::config("http://127.0.0.1:1");
            persisted.prefix = "registered-separate-namespace".into();
            persisted.prepare_registrations(root.path()).unwrap();
            // A new activation loads the on-disk registration, not just a
            // hand-built startup registry or the engine's default prefix.
            let mut config = crate::index::ha_log::tests::config("http://127.0.0.1:1");
            config.prepare_registrations(root.path()).unwrap();
            let registered = config.startup_index_config("docs").unwrap();
            assert_ne!(registered.prefix, config.prefix);
            let watch = StartupRebuildWatch::capture(root.path(), &config);
            mark(
                root.path(),
                if marker_uses_registered_prefix {
                    &registered
                } else {
                    &config
                },
            );
            assert_eq!(
                watch.claim_restart(),
                expected_exit,
                "only the persisted index namespace may claim a restart"
            );
            assert_eq!(receipt_path(root.path(), "docs").exists(), expected_exit);
            assert!(
                !watch.claim_restart(),
                "a receipt must prevent another exit"
            );
        }
    }
    #[test]
    fn startup_exit_receipt_failure_keeps_hold_without_exit_loop() {
        let root = tempfile::tempdir().unwrap();
        let mut config = crate::index::ha_log::tests::config("http://127.0.0.1:1");
        config.prepare_registrations(root.path()).unwrap();
        let watch = StartupRebuildWatch::capture(root.path(), &config);
        mark(root.path(), &config);
        std::fs::create_dir(receipt_path(root.path(), "docs")).unwrap();
        assert!(!watch.claim_restart());
        assert!(!watch.claim_restart());
        assert!(marker_path(root.path(), "docs").unwrap().exists());
    }
}
