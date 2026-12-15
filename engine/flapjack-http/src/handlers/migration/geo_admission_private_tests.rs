use super::super::spool::SpoolLimits;
use super::*;
use serde_json::json;
use tempfile::TempDir;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn geo_admission_private_import_refuses_a_whole_batch_before_any_insert() {
    let root = TempDir::new().unwrap();
    let manager = IndexManager::new(root.path().join("private-data"));
    let spool = SpoolStore::new(root.path(), SpoolLimits::default()).unwrap();
    let job = Uuid::new_v4();
    spool.create_migration_phase(job).unwrap();
    spool
        .transition_migration_phase(job, MigrationPhase::Exporting)
        .unwrap();
    let service = BulkBuildService::new(
        &manager,
        &spool,
        job,
        "records",
        BulkBuildTestHooks::default(),
    );
    let publication = service.prepare_publication().unwrap();
    let staging = service.create_staging(&publication).unwrap();
    let (sender, writer) = service.spawn_document_writer(&staging, None, None, None);
    sender
        .send(vec![
            Document::from_json(&json!({"objectID":"private-good","_geoloc":{"lat":0,"lng":0}}))
                .unwrap(),
            Document::from_json(
                &json!({"objectID":"private-bad","_geoloc":[{"lat":0,"lng":"45"}]}),
            )
            .unwrap(),
        ])
        .unwrap();
    drop(sender);
    let result = writer.join().unwrap();
    let error = match result {
        Err(error) => error.into_migrate_error(),
        Ok(()) => panic!("invalid private batch was admitted"),
    };
    assert_eq!(error.0, StatusCode::BAD_REQUEST, "{}", error.1 .0);
    let message = error.1 .0["message"].as_str().unwrap();
    assert!(
        message.contains("private-bad") && message.contains("_geoloc[0].lng"),
        "{message}"
    );
    assert!(
        staging
            .manager()
            .tenant_tasks_snapshot_for_test(staging.tenant())
            .is_empty(),
        "refusal must precede even native task admission"
    );
    for id in ["private-good", "private-bad"] {
        assert!(
            staging
                .manager()
                .get_document(staging.tenant(), id)
                .unwrap()
                .is_none(),
            "{id} must not be inserted"
        );
    }
    staging.manager().graceful_shutdown().await;
    manager.graceful_shutdown().await;
}
