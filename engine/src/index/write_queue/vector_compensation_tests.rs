//! An error in a later operation retracts vectors staged by earlier operations.
use super::*;
use serde_json::json;

#[tokio::test]
async fn compensation_ordinary_later_operation_undoes_prior_staged_vectors() {
    let root = tempfile::tempdir().unwrap();
    let tenant = "ordinary-partial-vector-batch";
    let path = root.path().join(tenant);
    std::fs::create_dir(&path).unwrap();
    let schema = crate::index::schema::Schema::builder().build();
    let index = Arc::new(crate::index::Index::create(&path, schema).unwrap());
    let mut writer = index.writer().unwrap();
    let oplog =
        Arc::new(crate::index::oplog::OpLog::open(&path.join("oplog"), tenant, "local").unwrap());
    assert!(oplog.ha_index_context().is_none());
    let indices = Arc::new(dashmap::DashMap::new());
    let mut vectors =
        crate::vector::index::VectorIndex::new(3, usearch::ffi::MetricKind::Cos).unwrap();
    vectors.add("replaced", &[1., 0., 0.]).unwrap();
    vectors.add("deleted", &[0., 1., 0.]).unwrap();
    let captured = Arc::new(std::sync::RwLock::new(vectors));
    indices.insert(tenant.into(), Arc::clone(&captured));
    let tasks = Arc::new(dashmap::DashMap::new());
    for (number, id) in ["first", "later"].into_iter().enumerate() {
        tasks.insert(
            id.to_owned(),
            TaskInfo::new(id.into(), number as i64 + 1, 1),
        );
    }
    crate::index::settings::IndexSettings {
        embedders: Some(std::collections::HashMap::from([(
            "default".into(),
            json!({"source":"userProvided","dimensions":3}),
        )])),
        ..Default::default()
    }
    .save(path.join("settings.json"))
    .unwrap();
    let context = WriteQueueContext {
        manager: std::sync::Weak::new(),
        tenant_id: tenant.into(),
        index,
        tasks: Arc::clone(&tasks),
        task_retention: Default::default(),
        base_path: root.path().into(),
        oplog: Some(Arc::clone(&oplog)),
        admission_store: Arc::new(WriteAdmissionStore::open(root.path(), tenant).unwrap()),
        facet_cache: Arc::new(crate::index::FacetCache::default()),
        vector_ctx: VectorWriteContext::new(Arc::clone(&indices)),
        queue_metrics_id: 0,
        writer_buffer_size: 15_000_000,
        test_overrides: Default::default(),
    };
    let mut operations = vec![
        WriteOp {
            task_id: "first".into(),
            actions: vec![
                WriteAction::Upsert(
                    Document::from_json(
                        &json!({"objectID":"replaced", "_vectors":{"default":[0.,0.,1.]}}),
                    )
                    .unwrap(),
                ),
                WriteAction::Upsert(
                    Document::from_json(
                        &json!({"objectID":"new", "_vectors":{"default":[0.,0.,1.]}}),
                    )
                    .unwrap(),
                ),
                WriteAction::Delete("deleted".into()),
            ],
        },
        // Deliberately inject an invalid queue operation at the ordinary
        // preparation seam, after the first op has appended and mutated cache.
        // Public preflight is not bypassed by any production caller.
        WriteOp {
            task_id: "later".into(),
            actions: vec![WriteAction::HaMetadata(Box::new(
                crate::index::ha_log::metadata::MetadataAction {
                    operation: "settings".into(),
                    payload: json!({}),
                    replay: None,
                    client: None,
                },
            ))],
        },
    ];
    let error = commit_batch_inner(&context, &mut operations, &mut writer)
        .await
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("metadata entered document preparation"));
    for id in ["first", "later"] {
        assert!(matches!(
            tasks.get(id).unwrap().status,
            TaskStatus::Failed(_)
        ));
    }
    assert!(Arc::ptr_eq(&captured, indices.get(tenant).unwrap().value()));
    let vectors = captured.read().unwrap();
    assert_eq!(vectors.get("replaced").unwrap(), Some(vec![1., 0., 0.]));
    assert_eq!(vectors.get("deleted").unwrap(), Some(vec![0., 1., 0.]));
    assert!(vectors.get("new").unwrap().is_none());
    assert_eq!(vectors.len(), 2);
    assert!(oplog
        .read_since(0)
        .unwrap()
        .iter()
        .all(|row| row.op_type == "noop"));
    assert!(!oplog.recovery_required());
}
