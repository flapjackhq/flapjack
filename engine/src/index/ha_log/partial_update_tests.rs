//! Partial updates on an HA writer, with the pipeline flag off and on.
//!
//! With the flag off the one-stage worker merges each patch on its write
//! thread. With the flag on, an operation carrying a patch is a pipeline
//! barrier: NUMBERING waits until APPLY has applied every earlier row, then
//! APPLY runs that operation through the same one-stage code. Either way the
//! log receives the merged whole record, so a follower copies it.
use super::pipeline_tests::PipelineOn;
use super::*;
use crate::index::partial_update::{PartialPatch, RecordPatches};
use crate::types::{Document, TaskInfo};
use serde_json::{json, Value};

const TENANT: &str = "docs";

fn patches(object_id: &str, body: Value, create_if_not_exists: bool) -> RecordPatches {
    RecordPatches::new(
        object_id,
        vec![PartialPatch {
            body: body.as_object().unwrap().clone(),
            create_if_not_exists,
            position: None,
        }],
    )
}

fn increment() -> Value {
    json!({"count": {"_operation": "Increment", "value": 1}})
}

async fn send(
    manager: &IndexManager,
    deletes: Vec<String>,
    documents: Vec<Document>,
    records: Vec<RecordPatches>,
) -> Result<TaskInfo> {
    let task = manager.apply_document_changes(TENANT, deletes, documents, records)?;
    tokio::time::timeout(
        Duration::from_secs(30),
        manager.wait_for_write_durable(&task.id),
    )
    .await
    .map_err(|_| invalid("the write gave no answer"))??;
    Ok(task)
}

async fn send_patch(manager: &IndexManager, object_id: &str, body: Value) -> Result<TaskInfo> {
    send(
        manager,
        vec![],
        vec![],
        vec![patches(object_id, body, true)],
    )
    .await
}

fn stored(manager: &IndexManager, object_id: &str) -> Option<Value> {
    manager
        .get_document(TENANT, object_id)
        .unwrap()
        .map(|document| document.to_json())
}

/// A follower that applies the log only when the test asks it to.
struct Follower {
    _root: tempfile::TempDir,
    manager: Arc<IndexManager>,
    context: HaIndexContext,
}

async fn follower_of(log: &HaLog) -> Follower {
    let root = tempfile::tempdir().unwrap();
    let mut config = log.config.clone();
    config.poll_interval = Duration::from_secs(3600);
    let manager = IndexManager::new(root.path());
    manager.create_tenant(TENANT).unwrap();
    manager.enable_ha_log(config).await.unwrap();
    let context = manager.ha_log().unwrap().index_context(TENANT).unwrap();
    super::pipeline_tests::stop_remote_workers(&context).await;
    Follower {
        _root: root,
        manager,
        context,
    }
}

/// Apply the whole log on the follower; it must then hold every record in
/// `object_ids` exactly as the writer does.
async fn assert_follower_matches(writer: &IndexManager, follower: &Follower, object_ids: &[&str]) {
    super::poison_record_tests::follow_until_idle(&follower.manager, &follower.context)
        .await
        .unwrap();
    for object_id in object_ids {
        assert_eq!(
            stored(&follower.manager, object_id),
            stored(writer, object_id),
            "follower copy of {object_id}"
        );
    }
}

/// Two increments and two patches of different fields, sent together. The
/// HTTP tests repeat the race 200 times; here a few rounds show each HA path
/// keeps every effect while the follower's catch-up (one commit per log
/// object, in one bounded call) stays well inside its 30 s bound.
async fn overlap_rounds(writer: &Arc<IndexManager>, rounds: usize, case: &str) {
    writer
        .add_documents_durable(
            TENANT,
            vec![Document::from_json(&json!({"objectID": "rec", "count": 0})).unwrap()],
        )
        .await
        .unwrap();
    for round in 0..rounds {
        let tasks = [
            increment(),
            increment(),
            json!({"a": round}),
            json!({"b": round}),
        ]
        .map(|body| {
            let writer = Arc::clone(writer);
            tokio::spawn(async move { send_patch(&writer, "rec", body).await })
        });
        for task in tasks {
            task.await
                .unwrap()
                .unwrap_or_else(|error| panic!("{case} round {round}: {error}"));
        }
        let record = stored(writer, "rec").unwrap();
        assert_eq!(
            (&record["count"], &record["a"], &record["b"]),
            (&json!(2 * (round + 1)), &json!(round), &json!(round)),
            "{case} round {round}"
        );
    }
}

/// Pipeline flag on: a patch op is a barrier and its merge sees every earlier
/// write, including one still being applied when the patch arrived; an
/// ignored update publishes; the follower receives the merged record.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn pipeline_patch_is_a_barrier_and_merges_onto_every_earlier_write() {
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, writer, log) = super::tests::capture_writer_fixture(root.path()).await;
    let follower = follower_of(&log).await;

    // A save still in APPLY (held by the commit delay) when the patch is
    // numbered: the barrier waits for it, so the patch lands on it.
    let save = {
        let _delay =
            crate::index::write_queue::delay_commits_for_test(TENANT, Duration::from_millis(400));
        let task = writer
            .add_documents(
                TENANT,
                vec![Document::from_json(&json!({"objectID": "seed", "saved": 1})).unwrap()],
            )
            .unwrap();
        let patched = send_patch(&writer, "seed", json!({"patched": 2})).await;
        (task, patched)
    };
    save.1.unwrap();
    assert_eq!(
        stored(&writer, "seed"),
        Some(json!({"_id": "seed", "saved": 1, "patched": 2}))
    );

    let ignored = send(
        &writer,
        vec![],
        vec![],
        vec![patches("absent", json!({"x": 1}), false)],
    )
    .await
    .unwrap();
    let ignored = writer.get_task(&ignored.id).unwrap();
    assert!(log.task_published(&ignored).unwrap(), "{ignored:?}");
    assert_eq!(stored(&writer, "absent"), None);

    overlap_rounds(&writer, 5, "pipeline").await;
    assert_follower_matches(&writer, &follower, &["rec", "seed"]).await;
    follower.manager.graceful_shutdown().await;
    writer.graceful_shutdown().await;
}

/// Pipeline flag off and on: an ignored update, alone and inside a batch
/// where other patches apply, answers success and its task reads published.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn ignored_update_answers_and_publishes_alone_and_in_a_batch() {
    let _credentials = super::tests::Credentials::local();
    for pipeline in [false, true] {
        let _pipeline = pipeline.then(PipelineOn::new);
        let root = tempfile::tempdir().unwrap();
        let (_server, writer, log) = super::tests::capture_writer_fixture(root.path()).await;
        let alone = send(
            &writer,
            vec![],
            vec![],
            vec![patches("absent", json!({"x": 1}), false)],
        )
        .await
        .unwrap_or_else(|error| panic!("pipeline={pipeline}: {error}"));
        let batch = send(
            &writer,
            vec![],
            vec![],
            vec![
                patches("absent", json!({"x": 1}), false),
                patches("seed", json!({"x": 1}), true),
            ],
        )
        .await
        .unwrap_or_else(|error| panic!("pipeline={pipeline}: {error}"));
        for task in [alone, batch] {
            let task = writer.get_task(&task.id).unwrap();
            assert!(
                log.task_published(&task).unwrap(),
                "pipeline={pipeline}: {task:?}"
            );
        }
        assert_eq!(stored(&writer, "absent"), None, "pipeline={pipeline}");
        assert_eq!(
            stored(&writer, "seed").unwrap()["x"],
            json!(1),
            "pipeline={pipeline}"
        );
        writer.graceful_shutdown().await;
    }
}

/// Pipeline flag off: overlapping patches and increments keep every effect,
/// and the follower receives the merged records.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn one_stage_overlapping_patches_keep_every_effect_on_the_follower() {
    let _credentials = super::tests::Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let (_server, writer, log) = super::tests::capture_writer_fixture(root.path()).await;
    let follower = follower_of(&log).await;
    overlap_rounds(&writer, 5, "one-stage").await;
    assert_follower_matches(&writer, &follower, &["rec"]).await;
    follower.manager.graceful_shutdown().await;
    writer.graceful_shutdown().await;
}

/// An oversize merged record refuses its whole operation with the
/// record-size message, on both HA paths: the save and the delete of other
/// records in it are not applied, and nothing reaches the log.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn oversize_merged_record_applies_nothing_on_both_ha_paths() {
    let _credentials = super::tests::Credentials::local();
    for pipeline in [false, true] {
        let _pipeline = pipeline.then(PipelineOn::new);
        let root = tempfile::tempdir().unwrap();
        let (_server, writer, _log) = super::tests::capture_writer_fixture(root.path()).await;
        writer
            .add_documents_durable(
                TENANT,
                vec![
                    Document::from_json(&json!({"objectID": "big", "big": "x".repeat(60_000)}))
                        .unwrap(),
                    Document::from_json(&json!({"objectID": "kept", "k": 1})).unwrap(),
                ],
            )
            .await
            .unwrap();
        let oplog = writer.get_existing_oplog(TENANT).unwrap().unwrap();
        let before = oplog.current_seq();
        let mut patch = patches("big", json!({"more": "y".repeat(60_000)}), true);
        patch.patches[0].position = Some(2);
        let refused = send(
            &writer,
            vec!["kept".into()],
            vec![Document::from_json(&json!({"objectID": "saved", "s": 1})).unwrap()],
            vec![patch],
        )
        .await;
        match refused {
            Err(crate::FlapjackError::InvalidDocument(message)) => assert!(
                message.starts_with("Record at the position 2 objectID=big is too big size=")
                    && message.contains("/100000 bytes"),
                "pipeline={pipeline}: {message}"
            ),
            other => panic!("pipeline={pipeline}: {other:?}"),
        }
        assert_eq!(oplog.current_seq(), before, "pipeline={pipeline}");
        assert!(stored(&writer, "kept").is_some(), "pipeline={pipeline}");
        assert_eq!(stored(&writer, "saved"), None, "pipeline={pipeline}");
        assert_eq!(
            stored(&writer, "big").unwrap().get("more"),
            None,
            "pipeline={pipeline}"
        );
        writer.graceful_shutdown().await;
    }
}

/// One operation that deletes or saves a record and then patches it applies
/// in order on the HA one-stage worker, and the follower copies the result.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn operation_applies_delete_or_save_then_patch_in_order_on_an_ha_index() {
    let _credentials = super::tests::Credentials::local();
    let root = tempfile::tempdir().unwrap();
    let (_server, writer, log) = super::tests::capture_writer_fixture(root.path()).await;
    let follower = follower_of(&log).await;
    crate::index::write_queue::patches::tests::operation_applies_delete_or_save_then_patch_in_order(
        &writer, TENANT,
    )
    .await;
    assert_follower_matches(&writer, &follower, &["deleted", "gone", "saved"]).await;
    follower.manager.graceful_shutdown().await;
    writer.graceful_shutdown().await;
}

/// Pipeline flag on: partial updates sent beside settle calls neither fail
/// the settle nor are lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn partial_update_beside_a_settle_neither_fails_it_nor_is_lost() {
    use crate::index::write_queue::WriteAction;
    let _credentials = super::tests::Credentials::local();
    let _pipeline = PipelineOn::new();
    let root = tempfile::tempdir().unwrap();
    let (_server, writer, _log) = super::tests::capture_writer_fixture(root.path()).await;
    writer
        .add_documents_durable(
            TENANT,
            vec![Document::from_json(&json!({"objectID": "rec", "count": 0})).unwrap()],
        )
        .await
        .unwrap();
    for round in 0..5 {
        let patching = {
            let writer = Arc::clone(&writer);
            tokio::spawn(async move {
                let record = patches("rec", increment(), true);
                let task =
                    (writer.apply_document_changes_wait(TENANT, vec![], vec![], vec![record]))
                        .await?;
                writer.wait_for_write_durable(&task.id).await
            })
        };
        let settled = async {
            writer.settle_ha_accepted_tasks(TENANT).await?;
            let task =
                (writer.admit_ha_document_actions(TENANT, vec![WriteAction::HaSettle])).await?;
            writer.wait_for_write_durable(&task.id).await
        };
        tokio::time::timeout(Duration::from_secs(30), settled)
            .await
            .unwrap_or_else(|_| panic!("round {round}: the settle gave no answer"))
            .unwrap_or_else(|error| panic!("round {round}: settle failed: {error}"));
        patching
            .await
            .unwrap()
            .unwrap_or_else(|error| panic!("round {round}: patch failed: {error}"));
        assert_eq!(
            stored(&writer, "rec").unwrap()["count"],
            json!(round + 1),
            "round {round}"
        );
    }
    writer.graceful_shutdown().await;
}
