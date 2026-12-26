//! Real resident UUIDs and cold numeric proofs are different key forms.
use super::*;
use crate::index::version_store::VersionStore;
use std::sync::Barrier;

struct Env(&'static str, Option<std::ffi::OsString>);
impl Env {
    fn set(name: &'static str, value: &str) -> Self {
        let old = std::env::var_os(name);
        std::env::set_var(name, value);
        Self(name, old)
    }
}
impl Drop for Env {
    fn drop(&mut self) {
        match &self.1 {
            Some(value) => std::env::set_var(self.0, value),
            None => std::env::remove_var(self.0),
        }
    }
}

fn trims(path: &Path) -> i64 {
    rusqlite::Connection::open(VersionStore::database_path(path))
        .unwrap()
        .query_row(
            "SELECT since_trim FROM client_task_trim WHERE id=0",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

async fn two_replays(
    manager: &Arc<IndexManager>,
    number: i64,
    sequence: u64,
    release: Option<PathBuf>,
) -> Vec<Result<()>> {
    let go = Arc::new(Barrier::new(3));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let (manager, go) = (manager.clone(), go.clone());
            let context = manager.ha_log().unwrap().index_context("docs").unwrap();
            tokio::task::spawn_blocking(move || {
                go.wait();
                repair_retry_task(&manager, &context, number, sequence)
            })
        })
        .collect();
    tokio::task::spawn_blocking(move || {
        go.wait();
        if let Some(path) = release {
            std::fs::write(path, b"release").unwrap();
        }
    })
    .await
    .unwrap();
    let mut results = Vec::new();
    for handle in handles {
        results.push(handle.await.unwrap());
    }
    results
}

async fn replay_identity(cold: bool) {
    let _credentials = Credentials::local();
    let _on = Env::set("FLAPJACK_HA_RETRY_RESULTS", "1");
    let server = MockServer::start().await;
    mock_persistent_log(&server).await;
    let root = tempfile::tempdir().unwrap();
    let writer = ha_engine(root.path(), &server, Some(1)).await;
    let original = acknowledged_write(&writer, "identity").await;
    let writer = if cold {
        writer.graceful_shutdown().await;
        drop(writer);
        ha_engine(root.path(), &server, None).await
    } else {
        writer
    };
    let path = root.path().join("docs");
    let before = trims(&path);
    for result in two_replays(
        &writer,
        original.numeric_id,
        original.ha_source_seq().unwrap(),
        None,
    )
    .await
    {
        result.unwrap();
    }
    let listed = writer.tenant_tasks_snapshot_for_test("docs");
    let polled = writer
        .ha_client_task(Some("docs"), &original.numeric_id.to_string())
        .unwrap();
    assert_eq!(
        listed
            .iter()
            .filter(|task| task.numeric_id == original.numeric_id)
            .count(),
        1,
        "one save acquired a second canonical task key"
    );
    assert!(writer.ha_log().unwrap().task_published(&polled).unwrap());
    if cold {
        assert_eq!(polled.id, format!("task_docs_{}", original.numeric_id));
        assert!(
            writer.get_task(&original.numeric_id.to_string()).is_err(),
            "cold proof must not install a bare-number alias"
        );
    } else {
        assert_eq!(
            polled.id, original.id,
            "repair masked the issuing UUID task"
        );
        assert_eq!(polled.created_at, original.created_at);
        assert_eq!(
            trims(&path),
            before,
            "resident replay rewrote SQL and advanced its trim counter"
        );
    }
    writer.graceful_shutdown().await;
}

struct DocumentGate {
    path: PathBuf,
    _env: Env,
}
impl DocumentGate {
    fn new(root: &Path) -> Self {
        let path = root.join("identity-before-log");
        let env = Env::set("FLAPJACK_HA_TEST_DOCUMENT_GATE", path.to_str().unwrap());
        Self { path, _env: env }
    }
    async fn reached(&self) {
        tokio::time::timeout(Duration::from_secs(4), async {
            while !self.path.with_extension("reached").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
}
impl Drop for DocumentGate {
    fn drop(&mut self) {
        let _ = std::fs::write(self.path.with_extension("release"), b"release");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn two_recovered_replies_preserve_the_resident_uuid_and_sql() {
    replay_identity(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn two_cold_recovered_replies_share_one_canonical_task() {
    replay_identity(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn two_recovered_replies_racing_the_original_write_keep_one_task() {
    let _credentials = Credentials::local();
    let _on = Env::set("FLAPJACK_HA_RETRY_RESULTS", "1");
    let server = MockServer::start().await;
    mock_persistent_log(&server).await;
    let root = tempfile::tempdir().unwrap();
    let writer = ha_engine(root.path(), &server, Some(1)).await;
    let seed = acknowledged_write(&writer, "seed").await;
    let before = writer.tenant_tasks_snapshot_for_test("docs");
    let gate = DocumentGate::new(root.path());
    let save = tokio::spawn({
        let writer = writer.clone();
        async move { acknowledged_write(&writer, "in-flight").await }
    });
    gate.reached().await;
    let pending = writer
        .tenant_tasks_snapshot_for_test("docs")
        .into_iter()
        .find(|task| !before.iter().any(|old| old.numeric_id == task.numeric_id))
        .unwrap();
    // Registration precedes permit.send and this real pre-log barrier. An
    // earlier repair cannot pass published() for the not-yet-written row.
    assert_eq!(
        writer.tenant_tasks_snapshot_for_test("docs").len(),
        before.len() + 1
    );
    for result in two_replays(
        &writer,
        pending.numeric_id,
        seed.ha_source_seq().unwrap() + 1,
        Some(gate.path.with_extension("release")),
    )
    .await
    {
        assert!(matches!(
            result,
            Ok(()) | Err(FlapjackError::WriteAckTimeout)
        ));
    }
    let original = save.await.unwrap();
    for result in two_replays(
        &writer,
        original.numeric_id,
        original.ha_source_seq().unwrap(),
        None,
    )
    .await
    {
        result.unwrap();
    }
    let listed = writer.tenant_tasks_snapshot_for_test("docs");
    assert_eq!(
        listed.len(),
        before.len() + 1,
        "concurrent completion/replays installed a duplicate"
    );
    let polled = writer
        .ha_client_task(Some("docs"), &original.numeric_id.to_string())
        .unwrap();
    assert_eq!(polled.id, original.id);
    assert_eq!(polled.created_at, original.created_at);
    writer.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn resident_repair_restores_missing_sql_without_second_entry() {
    let _credentials = Credentials::local();
    let _on = Env::set("FLAPJACK_HA_RETRY_RESULTS", "1");
    let server = MockServer::start().await;
    mock_persistent_log(&server).await;
    let root = tempfile::tempdir().unwrap();
    let writer = ha_engine(root.path(), &server, Some(1)).await;
    let original = acknowledged_write(&writer, "resident").await;
    let sequence = original.ha_source_seq().unwrap();
    let path = root.path().join("docs");
    // Exercise the existing SQL writer's real bound. This unit fixture does
    // not pretend that these rows were 200,000 public/canonical writes.
    let rows: Vec<_> = (1..=crate::index::version_store::CLIENT_TASK_KEEP)
        .map(|offset| crate::index::version_store::ClientTaskRow {
            number: original.numeric_id + offset as i64,
            last_seq: sequence,
        })
        .collect();
    VersionStore::record_client_tasks(&path, &rows).unwrap();
    assert_eq!(
        VersionStore::read_client_task(&path, original.numeric_id),
        crate::index::version_store::ClientTaskRead::Unknown
    );
    for result in two_replays(&writer, original.numeric_id, sequence, None).await {
        result.unwrap();
    }
    let polled = writer
        .ha_client_task(Some("docs"), &original.numeric_id.to_string())
        .unwrap();
    assert_eq!(
        polled.id, original.id,
        "SQL repair must preserve the original UUID entry"
    );
    assert_eq!(
        writer
            .tenant_tasks_snapshot_for_test("docs")
            .iter()
            .filter(|task| task.numeric_id == original.numeric_id)
            .count(),
        1,
        "resident SQL repair must keep exactly one canonical entry"
    );
    assert_eq!(
        VersionStore::read_client_task(&path, original.numeric_id),
        crate::index::version_store::ClientTaskRead::Published(sequence)
    );
    let context = writer.ha_log().unwrap().index_context("docs").unwrap();
    for offset in 1..=crate::index::manager::MAX_TASKS_PER_TENANT {
        writer.register_ha_replayed_task(
            "docs",
            original.numeric_id + offset as i64,
            sequence,
            context.generation(),
        );
    }
    assert!(writer
        .ha_client_task(Some("docs"), &original.numeric_id.to_string())
        .is_err());
    assert_eq!(
        read(&writer, original.numeric_id).await,
        HaTaskRead::Published(sequence),
        "after normal memory eviction GET must still find the repaired SQL certificate"
    );
    writer.graceful_shutdown().await;
}
