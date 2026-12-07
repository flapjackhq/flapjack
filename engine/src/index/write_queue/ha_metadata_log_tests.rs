//! Uncertain metadata must expose its original cause immediately, once.
use super::*;
use std::io::Write;

#[derive(Clone)]
struct LogBytes(Arc<std::sync::Mutex<Vec<u8>>>);
impl Write for LogBytes {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn metadata_uncertainty_logs_cause_callsite_task_and_sequence_once_immediately() {
    let root = tempfile::tempdir().unwrap();
    let tenant = "metadata-error-log";
    let path = root.path().join(tenant);
    std::fs::create_dir(&path).unwrap();
    let index = Arc::new(
        crate::index::Index::create(&path, crate::index::schema::Schema::builder().build())
            .unwrap(),
    );
    let oplog =
        Arc::new(crate::index::oplog::OpLog::open(&path.join("oplog"), tenant, "local").unwrap());
    oplog
        .append(
            "settings",
            serde_json::json!({}),
            crate::index::oplog::AppendDurability::Synced,
        )
        .unwrap();
    let tasks = Arc::new(dashmap::DashMap::new());
    tasks.insert(
        "task-settings".into(),
        TaskInfo::new("task-settings".into(), 17, 1),
    );
    #[cfg(feature = "vector-search")]
    let vector_ctx = VectorWriteContext::new(Arc::new(dashmap::DashMap::new()));
    #[cfg(not(feature = "vector-search"))]
    let vector_ctx = VectorWriteContext::new();
    let ctx = WriteQueueContext {
        manager: std::sync::Weak::new(),
        tenant_id: tenant.into(),
        index,
        tasks: Arc::clone(&tasks),
        task_retention: Default::default(),
        base_path: root.path().into(),
        oplog: Some(oplog),
        admission_store: Arc::new(WriteAdmissionStore::open(root.path(), tenant).unwrap()),
        facet_cache: Arc::new(crate::index::FacetCache::default()),
        vector_ctx,
        queue_metrics_id: 0,
        writer_buffer_size: 15_000_000,
        test_overrides: Default::default(),
    };
    let op = WriteOp {
        task_id: "task-settings".into(),
        actions: Vec::new(),
    };
    let sink = Arc::new(std::sync::Mutex::new(Vec::new()));
    let bytes = Arc::clone(&sink);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || LogBytes(Arc::clone(&bytes)))
        .finish();
    let line = std::cell::Cell::new(0);
    tracing::subscriber::with_default(subscriber, || {
        line.set(line!() + 1);
        uncertain(
            &ctx,
            &op,
            &crate::FlapjackError::Io("trim-open-original-cause".into()),
        );
    });
    // Assert before any manager shutdown or worker join can print the cause.
    let text = String::from_utf8(sink.lock().unwrap().clone()).unwrap();
    assert_eq!(
        text.lines().filter(|line| line.contains("ERROR")).count(),
        1,
        "{text}"
    );
    for expected in [
        "task-settings",
        "sequence=Some(1)",
        "trim-open-original-cause",
        "ha_metadata_log_tests.rs",
        &format!(":{}", line.get()),
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    let task = tasks.get("task-settings").unwrap();
    assert!(matches!(task.status, TaskStatus::Succeeded));
    assert!(task.committed_oplog_seqs.is_none());
}
