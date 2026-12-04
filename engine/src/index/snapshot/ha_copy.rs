//! HA frozen-tree copy boundary, shared with local retention across reopens.
use super::*;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

type WeakCopyGate = Weak<Mutex<()>>;
static COPY_GATES: once_cell::sync::Lazy<Mutex<BTreeMap<PathBuf, WeakCopyGate>>> =
    once_cell::sync::Lazy::new(|| Mutex::new(BTreeMap::new()));

pub(crate) fn gate_for(oplog_dir: &Path) -> Result<Arc<Mutex<()>>> {
    // Empty indexes need not have an oplog yet. Resolve the existing parent so
    // their first open and their first snapshot still use the identical key.
    let key = match std::fs::canonicalize(oplog_dir) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = oplog_dir
                .parent()
                .ok_or_else(|| FlapjackError::Io("oplog has no parent".into()))?;
            let name = oplog_dir
                .file_name()
                .ok_or_else(|| FlapjackError::Io("oplog has no name".into()))?;
            std::fs::canonicalize(parent)?.join(name)
        }
        Err(error) => return Err(error.into()),
    };
    let mut gates = COPY_GATES.lock().unwrap();
    gates.retain(|_, gate| gate.strong_count() > 0);
    if let Some(gate) = gates.get(&key).and_then(Weak::upgrade) {
        return Ok(gate);
    }
    let gate = Arc::new(Mutex::new(()));
    gates.insert(key, Arc::downgrade(&gate));
    Ok(gate)
}

#[cfg(any(test, feature = "test-support", feature = "fault-injection"))]
type CopyHook = Arc<dyn Fn() + Send + Sync>;
#[cfg(any(test, feature = "test-support", feature = "fault-injection"))]
static COPY_HOOKS: once_cell::sync::Lazy<Mutex<BTreeMap<PathBuf, CopyHook>>> =
    once_cell::sync::Lazy::new(|| Mutex::new(BTreeMap::new()));

#[cfg(any(test, feature = "test-support", feature = "fault-injection"))]
pub struct HaCopyHookGuard(PathBuf);
#[cfg(any(test, feature = "test-support", feature = "fault-injection"))]
impl Drop for HaCopyHookGuard {
    fn drop(&mut self) {
        COPY_HOOKS.lock().unwrap().remove(&self.0);
    }
}
#[cfg(any(test, feature = "test-support", feature = "fault-injection"))]
pub fn set_ha_copy_hook_for_test(path: PathBuf, hook: CopyHook) -> HaCopyHookGuard {
    COPY_HOOKS.lock().unwrap().insert(path.clone(), hook);
    HaCopyHookGuard(path)
}

#[cfg(any(test, feature = "test-support", feature = "fault-injection"))]
pub(super) fn invoke_copy_hook(index_path: &Path) {
    let hook = COPY_HOOKS.lock().unwrap().remove(index_path);
    if let Some(hook) = hook {
        hook();
    }
}

/// Hold the HA retention boundary while copying mutable checkpoint metadata and
/// sealed log files into a frozen tree. Compression may run after it is released.
pub fn with_ha_snapshot_copy<T>(index_path: &Path, copy: impl FnOnce() -> Result<T>) -> Result<T> {
    let gate = gate_for(&index_path.join("oplog"))?;
    let _guard = gate.lock().unwrap_or_else(|poison| poison.into_inner());
    #[cfg(any(test, feature = "test-support", feature = "fault-injection"))]
    invoke_copy_hook(index_path);
    copy()
}

#[cfg(all(test, feature = "s3-snapshots"))]
mod tests {
    use super::*;
    use crate::index::oplog::OpLog;
    use crate::{Document, IndexManager};
    use std::sync::mpsc;
    use std::time::Duration;

    struct RestoreEnv(Option<std::ffi::OsString>);
    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            if let Some(value) = self.0.take() {
                std::env::set_var("FLAPJACK_HA_S3_LOG", value);
            } else {
                std::env::remove_var("FLAPJACK_HA_S3_LOG");
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn slice2_snapshot_copy_pins_trim_across_oplog_reopen_and_replays_tail() {
        let _env = RestoreEnv(std::env::var_os("FLAPJACK_HA_S3_LOG"));
        std::env::set_var("FLAPJACK_HA_S3_LOG", "1");
        let root = tempfile::tempdir().unwrap();
        let manager = IndexManager::new(root.path());
        manager.create_tenant("docs").unwrap();
        drop(OpLog::open(&root.path().join("docs/oplog"), "docs", "initial").unwrap());
        let old = manager.get_existing_oplog("docs").unwrap().unwrap();
        old.set_segment_max_bytes_for_test(1);
        manager.add_documents_durable("docs",(0..3).map(|number|
            Document::from_json(&serde_json::json!({"objectID":format!("before-{number}"),"value":number})).unwrap()).collect()).await.unwrap();
        let mut tail = old.read_since(0).unwrap().last().unwrap().clone();
        tail.seq = 4;
        tail.payload = serde_json::json!({"objectID":"tail","body":{"_id":"tail","value":"after"}});
        let boundary = manager.quiesce_tenant(&"docs".to_string()).await.unwrap();
        let path = root.path().join("docs");
        let reopened = Arc::new(OpLog::open(&path.join("oplog"), "docs", "reopened").unwrap());
        assert!(std::fs::read_dir(path.join("oplog")).unwrap().any(|e| e
            .unwrap()
            .metadata()
            .unwrap()
            .len()
            == 0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let _hook = set_ha_copy_hook_for_test(
            path.clone(),
            Arc::new(move || {
                entered_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
            }),
        );
        let exporting = std::thread::spawn(move || {
            let _boundary = boundary;
            export_ha_to_file(&path)
        });
        entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let (trim_tx, trim_rx) = mpsc::channel();
        let trimming = std::thread::spawn(move || {
            trim_tx.send(reopened.truncate_before(4)).unwrap();
        });
        let early = trim_rx.recv_timeout(Duration::from_millis(100));
        // Always release/join before asserting, including on the deliberately red path.
        release_tx.send(()).unwrap();
        let archive = exporting.join().unwrap().unwrap();
        let removed = early.as_ref().ok().map(|r| *r.as_ref().unwrap());
        let blocked = early.is_err();
        if blocked {
            assert_eq!(
                trim_rx
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap()
                    .unwrap(),
                1
            );
        }
        trimming.join().unwrap();
        assert!(
            blocked,
            "trim removed {removed:?} while the frozen-tree copy was held"
        );
        let fresh = root.path().join("fresh");
        import_ha_from_file(archive.path(), &fresh.join("docs")).unwrap();
        let restored = IndexManager::new(&fresh);
        assert_eq!(
            restored
                .get_existing_oplog("docs")
                .unwrap()
                .unwrap()
                .current_seq(),
            3
        );
        restored.replay_ha_entries("docs", &[tail]).await.unwrap();
        assert_eq!(restored.get_oplog("docs").unwrap().current_seq(), 4);
        assert!(restored.get_document("docs", "tail").unwrap().is_some());
        restored.graceful_shutdown().await;
        manager.graceful_shutdown().await;
    }
}

/// A local fault-build checkpoint; it never runs in an ordinary release build.
#[cfg(any(test, feature = "test-support", feature = "fault-injection"))]
pub fn ha_snapshot_checkpoint_for_test(point: &str) -> Result<()> {
    let key = format!("FLAPJACK_HA_TEST_SNAPSHOT_{point}_GATE");
    let Some(path) = std::env::var_os(key) else {
        return Ok(());
    };
    let path = PathBuf::from(path);
    std::fs::write(path.with_extension("reached"), point)?;
    while !path.with_extension("release").exists() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Ok(())
}
