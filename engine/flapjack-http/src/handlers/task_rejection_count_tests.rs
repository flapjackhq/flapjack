//! A confirmed task never erases commit rejection evidence.
use super::*;
use flapjack::types::{DocFailure, Document, TaskStatus};

#[tokio::test]
async fn task_rejection_count_real_partial_commit_is_visible_on_both_task_routes() {
    let root = TempDir::new().unwrap();
    let state = make_write_guard_state(&root);
    state.manager.create_tenant("counts").unwrap();
    let _reject = flapjack::index::document::panic_on_conversion_for_test("task-count-rejected");
    let task = state
        .manager
        .admit_documents_durable(
            "counts",
            vec![
                Document::from_json(&json!({"objectID":"task-count-rejected"})).unwrap(),
                Document::from_json(&json!({"objectID":"accepted-peer"})).unwrap(),
            ],
        )
        .unwrap();
    assert!(state
        .manager
        .wait_for_write_durable(&task.id)
        .await
        .is_err());
    let current = state.manager.get_task(&task.id).unwrap();
    assert_eq!(current.status, TaskStatus::Succeeded);
    assert_eq!(current.rejected_count, 1);
    assert_eq!(current.indexed_documents, 1);
    assert!(state
        .manager
        .get_document("counts", "accepted-peer")
        .unwrap()
        .is_some());
    assert!(state
        .manager
        .get_document("counts", "task-count-rejected")
        .unwrap()
        .is_none());
    let indexed = crate::handlers::tasks::get_task_for_index(
        axum::extract::State(state.clone()),
        axum::extract::Path(("counts".into(), task.numeric_id.to_string())),
    )
    .await
    .unwrap_or_else(|_| panic!("indexed task must remain readable"));
    let global = crate::handlers::tasks::get_task(
        axum::extract::State(state.clone()),
        axum::extract::Path(task.id.clone()),
        crate::auth::RequestKey::default(),
    )
    .await
    .unwrap_or_else(|_| panic!("global task must remain readable"));
    for response in [indexed.0, global.0] {
        assert_eq!(
            serde_json::to_value(response).unwrap()["rejectedCount"],
            1,
            "a terminal task answer must retain its actual rejected-record count"
        );
    }
    let good = state
        .manager
        .add_documents_durable(
            "counts",
            vec![Document::from_json(&json!({"objectID":"all-accepted"})).unwrap()],
        )
        .await
        .unwrap();
    let response = crate::handlers::tasks::get_task_for_index(
        axum::extract::State(state.clone()),
        axum::extract::Path(("counts".into(), good.numeric_id.to_string())),
    )
    .await
    .unwrap_or_else(|_| panic!("successful task must remain readable"));
    assert_eq!(
        serde_json::to_value(response.0).unwrap()["rejectedCount"],
        0
    );
    state.manager.graceful_shutdown().await;
    drop(state);
    let reopened = make_write_guard_state(&root);
    let response = crate::handlers::tasks::get_task_for_index(
        axum::extract::State(reopened.clone()),
        axum::extract::Path(("counts".into(), good.numeric_id.to_string())),
    )
    .await
    .unwrap_or_else(|_| panic!("historical published task must remain readable"));
    let body = serde_json::to_value(response.0).unwrap();
    assert_eq!(body["status"], "published");
    assert!(
        !body.as_object().unwrap().contains_key("rejectedCount"),
        "a historical row without rejection metadata must not fabricate zero"
    );
    reopened.manager.graceful_shutdown().await;
}

#[test]
fn task_rejection_count_cannot_be_hidden_by_a_real_ha_confirmation() {
    let _env = ENV_MUTEX.lock().unwrap();
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (_root, _store, _guards, state, _router) = ha_fixture().await;
            let issued = state
                .manager
                .add_documents_durable(
                    "first",
                    vec![
                        Document::from_json(&json!({"objectID":"confirmed-count-control"}))
                            .unwrap(),
                    ],
                )
                .await
                .unwrap();
            assert!(
                state
                    .manager
                    .wait_for_pending_tasks(Duration::from_secs(5))
                    .await,
                "fixture must reach terminal APPLY after the pipeline's numbered acknowledgment"
            );
            let mut task = state.manager.get_task(&issued.id).unwrap();
            assert_eq!(task.status, TaskStatus::Succeeded);
            let log = state.manager.ha_log().unwrap();
            assert!(
                log.task_published(&task).unwrap(),
                "real zero-rejection task is remotely confirmed"
            );
            task.rejected_count = 1;
            assert!(
                !log.task_published(&task).unwrap(),
                "a genuine remote certificate must not turn a reported rejection into success"
            );
            task.rejected_count = 0;
            task.rejected_documents.push(DocFailure {
                doc_id: "rejected".into(),
                error: "invalid_document".into(),
                message: "record rejected at commit".into(),
            });
            assert!(
                !log.task_published(&task).unwrap(),
                "rejection details also remain failure evidence"
            );
            state.manager.graceful_shutdown().await;
        });
}
