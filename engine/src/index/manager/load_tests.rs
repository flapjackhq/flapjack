use super::*;
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Mutex, OnceLock,
};
use std::time::Duration;

type Hook = Arc<dyn Fn(&str, &str) + Send + Sync>;
static HOOKS: OnceLock<Mutex<HashMap<PathBuf, Hook>>> = OnceLock::new();

impl IndexManager {
    pub(super) fn cache_load_checkpoint(&self, tenant: &str, kind: &str) {
        let hook = HOOKS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .get(&self.base_path)
            .cloned();
        if let Some(hook) = hook {
            hook(tenant, kind);
        }
    }
}

struct HookGuard(PathBuf);
impl Drop for HookGuard {
    fn drop(&mut self) {
        HOOKS.get().unwrap().lock().unwrap().remove(&self.0);
    }
}

async fn cold_load_finishes_after_move(kind: &'static str) {
    let root = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(root.path());
    manager.create_tenant("source").unwrap();
    manager
        .add_documents_sync(
            "source",
            vec![
                Document::from_json(&serde_json::json!({"objectID":"kept","title":"accepted"}))
                    .unwrap(),
            ],
        )
        .await
        .unwrap();
    let path = root.path().join("source");
    std::fs::write(path.join("settings.json"), r#"{"hitsPerPage":7}"#).unwrap();
    #[cfg(feature = "s3-snapshots")]
    {
        use crate::index::ha_log::metadata::Plan;
        Plan::prepare(&path, "save_rules", &serde_json::json!({"clearExisting":true,"rules":[{"objectID":"old","consequence":{}}]})).unwrap().apply(&manager, "source").unwrap();
        Plan::prepare(&path, "save_synonyms", &serde_json::json!({"replace":true,"synonyms":[{"objectID":"old","type":"synonym","synonyms":["oak","tree"]}]})).unwrap().apply(&manager, "source").unwrap();
    }
    let armed = Arc::new(AtomicBool::new(false));
    let fired = Arc::new(AtomicBool::new(false));
    let (reached_tx, reached_rx) = mpsc::channel();
    let reached_rx = Mutex::new(reached_rx);
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let hook_armed = Arc::clone(&armed);
    let hook_fired = Arc::clone(&fired);
    HOOKS.get_or_init(Default::default).lock().unwrap().insert(
        root.path().to_owned(),
        Arc::new(move |tenant, loaded_kind| {
            if tenant == "source"
                && loaded_kind == kind
                && hook_armed.load(Ordering::SeqCst)
                && !hook_fired.swap(true, Ordering::SeqCst)
            {
                reached_tx.send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .expect("move must release paused reader");
            }
        }),
    );
    let _load_hook = HookGuard(root.path().to_owned());
    let reader_handle = Arc::new(Mutex::new(None));
    let hook_reader_handle = Arc::clone(&reader_handle);
    let reader_manager = Arc::clone(&manager);
    let runtime = tokio::runtime::Handle::current();
    let owned_root = root.path().to_owned();
    let _move_hook =
        IndexManager::set_replacement_reopen_proof_hook_for_test(move |manager, target, _| {
            if manager.base_path != owned_root || target != "destination" {
                return;
            }
            armed.store(true, Ordering::SeqCst);
            let reader = Arc::clone(&reader_manager);
            let runtime = runtime.clone();
            *hook_reader_handle.lock().unwrap() = Some(std::thread::spawn(move || {
                let _entered = runtime.enter();
                match kind {
                    "index" => {
                        reader.get_or_load("source").unwrap();
                    }
                    "settings" => {
                        assert_eq!(reader.get_settings("source").unwrap().hits_per_page, 7);
                    }
                    "rules" => {
                        assert!(reader.get_rules("source").is_some());
                    }
                    "synonyms" => {
                        assert!(reader.get_synonyms("source").is_some());
                    }
                    _ => unreachable!(),
                }
            }));
            reached_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(2))
                .expect("cold reader must pause before cache publication");
        });
    let moved = manager.move_index("source", "destination").await;
    release_tx.send(()).unwrap();
    reader_handle
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .join()
        .unwrap();
    moved.unwrap();
    assert!(fired.load(Ordering::SeqCst));
    assert_eq!(
        manager
            .search("destination", "", None, None, 10)
            .unwrap()
            .total,
        1,
        "accepted record must reach destination"
    );
    assert!(!path.exists());
    assert!(
        matches!(
            manager.get_or_load("source"),
            Err(FlapjackError::TenantNotFound(_))
        ),
        "late reader must not revive the removed source"
    );
    assert!(!manager.write_queues.contains_key("source"));
    manager.create_tenant("source").unwrap();
    assert_eq!(
        manager.get_settings("source").unwrap().hits_per_page,
        IndexSettings::default().hits_per_page
    );
    assert!(manager.get_rules("source").is_none());
    assert!(manager.get_synonyms("source").is_none());
    manager.graceful_shutdown().await;
}

#[tokio::test]
#[serial_test::serial(replacement_reopen_proof_hook)]
async fn cold_index_load_finishing_after_move_cannot_revive_source() {
    cold_load_finishes_after_move("index").await;
}
#[tokio::test]
#[serial_test::serial(replacement_reopen_proof_hook)]
async fn cold_settings_load_finishing_after_move_cannot_revive_source() {
    cold_load_finishes_after_move("settings").await;
}
#[cfg(feature = "s3-snapshots")]
#[tokio::test]
#[serial_test::serial(replacement_reopen_proof_hook)]
async fn cold_rules_load_finishing_after_move_cannot_revive_source() {
    cold_load_finishes_after_move("rules").await;
}
#[cfg(feature = "s3-snapshots")]
#[tokio::test]
#[serial_test::serial(replacement_reopen_proof_hook)]
async fn cold_synonyms_load_finishing_after_move_cannot_revive_source() {
    cold_load_finishes_after_move("synonyms").await;
}
