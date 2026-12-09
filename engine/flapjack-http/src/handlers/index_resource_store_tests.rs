use super::*;
use crate::test_helpers::TestStateBuilder;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Mutex,
};
use std::time::Duration;

fn item(rules: bool, id: &str) -> serde_json::Value {
    if rules {
        serde_json::json!({"objectID":id,"consequence":{}})
    } else {
        serde_json::json!({"objectID":id,"type":"synonym","synonyms":["pine","tree"]})
    }
}

fn fixture() -> (tempfile::TempDir, Arc<AppState>) {
    let root = tempfile::TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).build_shared();
    for name in ["source", "destination"] {
        state.manager.create_tenant(name).unwrap();
        IndexSettings {
            hits_per_page: if name == "source" { 37 } else { 7 },
            ..Default::default()
        }
        .save(root.path().join(name).join("settings.json"))
        .unwrap();
        for (rules, file) in [(true, "rules.json"), (false, "synonyms.json")] {
            let id = if name == "source" { "copied" } else { "old" };
            std::fs::write(
                root.path().join(name).join(file),
                serde_json::to_vec(&vec![item(rules, id), item(rules, "remove")]).unwrap(),
            )
            .unwrap();
        }
    }
    (root, state)
}

fn mutate<S: IndexResourceStore>(
    manager: &IndexManager,
    operation: &str,
    value: S::Item,
) -> Result<(), FlapjackError> {
    match operation {
        "single" => save_resource_item::<S>(manager, "destination", value),
        "batch" => save_resource_batch::<S, _>(manager, "destination", [value], false).map(|_| ()),
        _ => delete_resource_item::<S>(manager, "destination", "remove").map(|_| ()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resource_read_modify_write_serializes_with_scoped_copy() {
    for rules in [true, false] {
        for operation in ["single", "batch", "delete"] {
            let (root, state) = fixture();
            let (reached_tx, reached_rx) = mpsc::channel();
            let (resume_tx, resume_rx) = mpsc::channel();
            let resume_rx = Mutex::new(resume_rx);
            let (prepared_tx, prepared_rx) = mpsc::channel();
            let started = Arc::new(AtomicBool::new(false));
            let hook_started = Arc::clone(&started);
            let _hook = state.manager.set_configuration_load_hook_for_test(Arc::new(
                move |tenant, phase| {
                    if tenant != "destination" {
                        return;
                    }
                    if phase == "settings.json" {
                        reached_tx.send(()).unwrap();
                        resume_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(10))
                            .unwrap();
                    } else if phase == "configuration-before-load"
                        && hook_started.load(Ordering::SeqCst)
                    {
                        prepared_tx.send(()).unwrap();
                    }
                },
            ));
            let copying = Arc::clone(&state);
            let copy = tokio::spawn(async move {
                copying
                    .manager
                    .copy_index_from_request(
                        "source",
                        "destination",
                        Some(&["settings".into(), "rules".into(), "synonyms".into()]),
                        None,
                    )
                    .await
            });
            reached_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let saving = Arc::clone(&state);
            started.store(true, Ordering::SeqCst);
            let save = tokio::spawn(async move {
                if rules {
                    mutate::<RuleStore>(
                        &saving.manager,
                        operation,
                        serde_json::from_value(item(true, "added")).unwrap(),
                    )
                } else {
                    mutate::<SynonymStore>(
                        &saving.manager,
                        operation,
                        serde_json::from_value(item(false, "added")).unwrap(),
                    )
                }
            });
            // Broken RMW reaches publication with a store read before COPY;
            // repaired RMW may wait behind COPY before reading its store.
            prepared_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            resume_tx.send(()).unwrap();
            let task = copy.await.unwrap().unwrap();
            assert!(matches!(task.status, flapjack::TaskStatus::Succeeded));
            save.await.unwrap().unwrap();
            let file = if rules { "rules.json" } else { "synonyms.json" };
            let values: Vec<serde_json::Value> = serde_json::from_slice(
                &std::fs::read(root.path().join("destination").join(file)).unwrap(),
            )
            .unwrap();
            let mut ids = values
                .iter()
                .map(|value| value["objectID"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>();
            ids.sort();
            let expected = if operation == "delete" {
                vec!["copied"]
            } else {
                vec!["added", "copied", "remove"]
            };
            state.manager.graceful_shutdown().await;
            assert_eq!(
                ids, expected,
                "{file} {operation} used a store read before COPY"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn canceled_scoped_copy_retains_global_mutation_admission_until_finished() {
    use crate::handlers::indices::{operation_index, OperationIndexRequest};
    use axum::{
        extract::{Path, State},
        Json,
    };
    for cut in ["settings.json", "rules.json"] {
        let (root, state) = fixture();
        let (reached_tx, reached_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let resume_rx = Mutex::new(resume_rx);
        let (finished_tx, finished_rx) = mpsc::channel();
        let _hook =
            state
                .manager
                .set_configuration_load_hook_for_test(Arc::new(move |tenant, phase| {
                    if tenant != "destination" {
                        return;
                    }
                    if phase == cut {
                        reached_tx.send(()).unwrap();
                        resume_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(10))
                            .unwrap();
                    } else if phase == "configuration-copy-finished" {
                        finished_tx.send(()).unwrap();
                    }
                }));
        let permit = state.global_mutation_fence.admit_mutation().await.unwrap();
        let copying = Arc::clone(&state);
        let caller = tokio::spawn(async move {
            crate::pause_registry::scope_request_mutation(
                permit,
                operation_index(
                    State(copying),
                    Path("source".into()),
                    crate::auth::RequestKey::default(),
                    Json(OperationIndexRequest {
                        operation: "copy".into(),
                        destination: "destination".into(),
                        scope: Some(vec!["settings".into(), "rules".into(), "synonyms".into()]),
                        require_source: None,
                        request_id: None,
                    }),
                ),
            )
            .await
        });
        reached_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        caller.abort();
        tokio::task::yield_now().await;
        let fence = state.global_mutation_fence.clone();
        let mut acquiring = tokio::spawn(async move { fence.acquire("scoped-copy-cancel").await });
        let early = tokio::time::timeout(Duration::from_millis(200), &mut acquiring)
            .await
            .ok();
        let waited = early.is_none();
        resume_tx.send(()).unwrap();
        finished_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let _ = caller.await;
        match early {
            Some(result) => result,
            None => acquiring.await,
        }
        .unwrap()
        .unwrap();
        state
            .global_mutation_fence
            .release("scoped-copy-cancel")
            .await
            .unwrap();
        for file in ["settings.json", "rules.json", "synonyms.json"] {
            assert!(
                std::fs::read(root.path().join("source").join(file)).unwrap()
                    == std::fs::read(root.path().join("destination").join(file)).unwrap(),
                "canceled COPY split {file}"
            );
        }
        let drained = tokio::time::timeout(
            Duration::from_secs(5),
            state.manager.quiesce_tenant(&"destination".to_owned()),
        )
        .await
        .unwrap()
        .unwrap();
        drop(drained);
        state.manager.graceful_shutdown().await;
        assert!(
            waited,
            "release completed while canceled COPY still published configuration"
        );
    }
}
