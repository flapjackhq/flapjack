//! A record whose conversion panics, written to an HA writer with a follower.
//!
//! The writer refuses the record before it reaches the shared log, so the
//! follower never receives it: both nodes keep the record's earlier version
//! and both take the writer's next write. Before, the panic held the writer's
//! index (pipeline on) or ended its write thread (pipeline off), so the next
//! write never published on either node.
use super::pipeline_tests::PipelineOn;
use super::*;
use crate::index::document::panic_on_conversion_for_test;
use crate::types::Document;

fn titled(object_id: &str, title: &str) -> Document {
    Document::from_json(&serde_json::json!({"objectID": object_id, "title": title})).unwrap()
}

fn title(manager: &IndexManager, object_id: &str) -> Option<crate::types::FieldValue> {
    manager
        .get_document("docs", object_id)
        .unwrap()
        .and_then(|document| document.fields.get("title").cloned())
}

async fn wait_for_title(follower: &IndexManager, object_id: &str, pipeline: bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while title(follower, object_id).is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "pipeline={pipeline}: the follower never applied {object_id}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn poison_upsert_on_ha_writer_is_refused_and_the_follower_matches() {
    let _credentials = super::tests::Credentials::local();
    for pipeline in [false, true] {
        let _pipeline = pipeline.then(PipelineOn::new);
        let writer_root = tempfile::tempdir().unwrap();
        let (_server, writer, writer_log) =
            super::tests::capture_writer_fixture(writer_root.path()).await;
        let follower_root = tempfile::tempdir().unwrap();
        let follower = IndexManager::new(follower_root.path());
        follower.create_tenant("docs").unwrap();
        follower
            .enable_ha_log(writer_log.config.clone())
            .await
            .unwrap();

        writer
            .add_documents_durable("docs", vec![titled("poison-ha", "oldversion")])
            .await
            .unwrap();
        // The arming below is process-wide, so the follower must hold the
        // earlier version before it is armed, or the follower would fail to
        // convert that earlier row too.
        wait_for_title(&follower, "poison-ha", pipeline).await;
        let oplog = writer.get_existing_oplog("docs").unwrap().unwrap();
        let before_poison = oplog.current_seq();
        let _poison = panic_on_conversion_for_test("poison-ha");
        let refused = tokio::time::timeout(
            Duration::from_secs(30),
            writer.add_documents_durable("docs", vec![titled("poison-ha", "newversion")]),
        )
        .await
        .unwrap_or_else(|_| panic!("pipeline={pipeline}: the poison write gave no answer"));
        assert!(refused.is_err(), "pipeline={pipeline}: {refused:?}");
        assert_eq!(
            oplog.current_seq(),
            before_poison,
            "pipeline={pipeline}: the refused record reached the shared log"
        );
        tokio::time::timeout(
            Duration::from_secs(30),
            writer.add_documents_durable("docs", vec![titled("after-ha", "afterwards")]),
        )
        .await
        .unwrap_or_else(|_| panic!("pipeline={pipeline}: the next write gave no answer"))
        .unwrap_or_else(|error| panic!("pipeline={pipeline}: the next write failed: {error}"));

        wait_for_title(&follower, "after-ha", pipeline).await;
        for object_id in ["seed", "poison-ha", "after-ha"] {
            assert_eq!(
                title(&follower, object_id),
                title(&writer, object_id),
                "pipeline={pipeline}: {object_id} differs between writer and follower"
            );
        }
        assert_eq!(
            title(&writer, "poison-ha"),
            Some(crate::types::FieldValue::Text("oldversion".into())),
            "pipeline={pipeline}"
        );
        follower.graceful_shutdown().await;
        writer.graceful_shutdown().await;
    }
}

/// The title committed in the index folder at `root`, read past the serving
/// checks: a held HA copy refuses reads, but its committed records still show
/// what it applied.
fn committed_title(root: &std::path::Path, object_id: &str) -> Option<crate::types::FieldValue> {
    let index = crate::index::Index::open(root.join("docs")).unwrap();
    let schema = index.inner().schema();
    let id_field = schema.get_field("_id").unwrap();
    let searcher = index.reader().searcher();
    let hits = searcher
        .search(
            &tantivy::query::TermQuery::new(
                tantivy::Term::from_field_text(id_field, object_id),
                tantivy::schema::IndexRecordOption::Basic,
            ),
            &tantivy::collector::TopDocs::with_limit(1).order_by_score(),
        )
        .unwrap();
    let (_, address) = hits.first()?;
    let stored: tantivy::TantivyDocument = searcher.doc(*address).unwrap();
    index
        .converter()
        .from_tantivy(stored, &schema, object_id.to_string())
        .unwrap()
        .fields
        .get("title")
        .cloned()
}

fn assert_group_not_applied(
    root: &std::path::Path,
    first: &str,
    last: &str,
    poison: &str,
    case: &str,
) {
    assert_eq!(
        committed_title(root, first),
        None,
        "{case}: applied part of the group"
    );
    assert_eq!(
        committed_title(root, last),
        None,
        "{case}: applied part of the group"
    );
    assert_eq!(
        committed_title(root, poison),
        Some(crate::types::FieldValue::Text("oldversion".into())),
        "{case}"
    );
}

/// Apply the log on `follower` until it has nothing new; return the last result.
pub(super) async fn follow_until_idle(
    follower: &Arc<IndexManager>,
    context: &HaIndexContext,
) -> Result<()> {
    for _ in 0..20 {
        match tokio::time::timeout(
            Duration::from_secs(30),
            roles::follow_once(follower, context.config(), "docs", &context.upload),
        )
        .await
        .map_err(|_| invalid("follower apply gave no answer"))?
        {
            Ok(true) => continue,
            Ok(false) => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    Err(invalid("follower never became idle"))
}

/// A follower whose own conversion fails on a row the writer logged (the
/// writer converted it; the follower cannot, e.g. a newer writer build). The
/// follower must apply none of that row's group, hold the index (no promotion),
/// and fail the same way after a restart: never skip the row and carry on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn follower_that_cannot_convert_a_logged_row_holds_and_applies_none_of_its_group() {
    let _credentials = super::tests::Credentials::local();
    for pipeline in [false, true] {
        let _pipeline = pipeline.then(PipelineOn::new);
        for poison_last in [false, true] {
            let case = format!("pipeline={pipeline} poison_last={poison_last}");
            let poison = format!("b1-{pipeline}-{poison_last}-poison");
            let (first, last) = (
                format!("b1-{pipeline}-{poison_last}-first"),
                format!("b1-{pipeline}-{poison_last}-last"),
            );
            let writer_root = tempfile::tempdir().unwrap();
            let (_server, writer, writer_log) =
                super::tests::capture_writer_fixture(writer_root.path()).await;
            let follower_root = tempfile::tempdir().unwrap();
            let mut config = writer_log.config.clone();
            config.poll_interval = Duration::from_secs(3600);
            let follower = IndexManager::new(follower_root.path());
            follower.create_tenant("docs").unwrap();
            follower.enable_ha_log(config.clone()).await.unwrap();
            let context = follower.ha_log().unwrap().index_context("docs").unwrap();
            super::pipeline_tests::stop_remote_workers(&context).await;

            writer
                .add_documents_durable("docs", vec![titled(&poison, "oldversion")])
                .await
                .unwrap();
            follow_until_idle(&follower, &context)
                .await
                .unwrap_or_else(|error| panic!("{case}: initial catch-up: {error}"));
            assert!(title(&follower, &poison).is_some(), "{case}");
            let follower_oplog = follower.get_existing_oplog("docs").unwrap().unwrap();
            let committed_before = follower_oplog.committed_seq().unwrap();

            // One writer task, so one follower replay group of three rows.
            let rows = if poison_last {
                vec![
                    titled(&first, "group"),
                    titled(&last, "group"),
                    titled(&poison, "newversion"),
                ]
            } else {
                vec![
                    titled(&first, "group"),
                    titled(&poison, "newversion"),
                    titled(&last, "group"),
                ]
            };
            writer.add_documents_durable("docs", rows).await.unwrap();
            // Armed after the writer converted and logged the group, before
            // the follower applies it.
            let _armed = panic_on_conversion_for_test(&poison);
            let followed = follow_until_idle(&follower, &context).await;
            assert!(followed.is_err(), "{case}: the follower carried on");
            assert_group_not_applied(follower_root.path(), &first, &last, &poison, &case);
            assert!(
                matches!(
                    follower.get_document("docs", &poison),
                    Err(crate::FlapjackError::IndexPaused(_))
                ),
                "{case}: a held copy refuses reads"
            );
            assert_eq!(
                follower_oplog.committed_seq().unwrap(),
                committed_before,
                "{case}: the follower committed part of the group"
            );
            let log = Arc::clone(follower.ha_log().unwrap());
            assert_eq!(
                log.status("docs").await.unwrap()["state"],
                "needs_rebuild",
                "{case}: the follower does not report the failure"
            );
            let promoted =
                tokio::time::timeout(Duration::from_secs(30), log.promote(&follower, "docs", 2))
                    .await
                    .unwrap_or_else(|_| panic!("{case}: promotion gave no answer"));
            assert!(
                !matches!(promoted, Ok(true)),
                "{case}: promoted: {promoted:?}"
            );
            follower.graceful_shutdown().await;
            drop(log);
            drop(context);
            drop(follower);

            // Restart the follower with the row still unconvertible.
            let follower = IndexManager::new(follower_root.path());
            // The node starts (one index must not stop the others); this index
            // replays the same rows and holds again.
            follower
                .enable_ha_log(config.clone())
                .await
                .unwrap_or_else(|error| panic!("{case}: the restarted node failed: {error}"));
            let context = follower.ha_log().unwrap().index_context("docs").unwrap();
            super::pipeline_tests::stop_remote_workers(&context).await;
            let followed = follow_until_idle(&follower, &context).await;
            assert!(
                followed.is_err(),
                "{case}: after restart the follower carried on"
            );
            assert_eq!(
                follower.ha_log().unwrap().status("docs").await.unwrap()["state"],
                "needs_rebuild",
                "{case}: after restart the follower does not report the failure"
            );
            follower.graceful_shutdown().await;
            drop(context);
            drop(follower);
            let case = format!("{case} after restart");
            assert_group_not_applied(follower_root.path(), &first, &last, &poison, &case);
            writer.graceful_shutdown().await;
        }
    }
}

/// A peer-replicated write (`/internal/replicate`) on an HA writer carries a
/// replication origin but no HA task number: it is a fresh write from another
/// node, not a row of this index's HA log. A record in it that cannot be
/// converted is rejected like any invalid record; it must not hold the
/// writer's copy (pipeline off; with the pipeline on, its numbering stage
/// already refuses every origin-carrying write as before).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn peer_replicated_record_that_cannot_convert_is_rejected_without_holding_the_index() {
    let _credentials = super::tests::Credentials::local();
    let writer_root = tempfile::tempdir().unwrap();
    let (_server, writer, writer_log) =
        super::tests::capture_writer_fixture(writer_root.path()).await;
    writer
        .add_documents_durable("docs", vec![titled("peer-poison", "oldversion")])
        .await
        .unwrap();

    let _armed = panic_on_conversion_for_test("peer-poison");
    let origin = crate::index::write_queue::ReplicatedWriteOrigin::new(
        chrono::Utc::now().timestamp_millis() as u64,
        "peer-node".into(),
    );
    let replicated = tokio::time::timeout(
        Duration::from_secs(30),
        writer.add_documents_sync_for_replication_with_origins(
            "docs",
            vec![
                (titled("peer-good", "replicated"), origin.clone()),
                (titled("peer-poison", "newversion"), origin),
            ],
        ),
    )
    .await
    .expect("the peer write gave no answer");

    let context = writer_log.index_context("docs").unwrap();
    let held = context.upload.held.lock().unwrap().clone();
    assert_eq!(
        held, None,
        "a bad peer record held the writer's copy ({replicated:?})"
    );
    assert_eq!(
        title(&writer, "peer-poison"),
        Some(crate::types::FieldValue::Text("oldversion".into()))
    );
    assert_eq!(
        title(&writer, "peer-good"),
        Some(crate::types::FieldValue::Text("replicated".into())),
        "the peer write's other record is stored, as for any rejected record"
    );
    writer
        .add_documents_durable("docs", vec![titled("after-peer", "afterwards")])
        .await
        .expect("the writer still takes writes");
    writer.graceful_shutdown().await;
}
