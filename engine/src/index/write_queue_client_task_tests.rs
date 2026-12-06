//! Client task rows: the table a task read answers from once memory no longer
//! holds the task (task read design rules 2 and 8).
use super::*;
use crate::index::version_store::{ClientTaskRow, VersionStore, CLIENT_TASK_VM_STEPS};
use crate::index::write_queue::finalization::{
    set_client_task_bound_for_test, TASK_SUCCEEDED_HOOKS,
};

fn client_task_numbers(tenant_path: &std::path::Path) -> Vec<i64> {
    let connection = rusqlite::Connection::open(VersionStore::database_path(tenant_path)).unwrap();
    let Ok(mut statement) = connection.prepare("SELECT number FROM client_tasks ORDER BY number")
    else {
        return Vec::new();
    };
    statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// VM steps the client task statements of this index's commits have taken.
fn client_task_steps(tenant_id: &str) -> i64 {
    let suffix = std::path::Path::new(tenant_id)
        .join(crate::index::version_store::VERSION_STORE_DIR)
        .join("versions.sqlite3");
    CLIENT_TASK_VM_STEPS
        .iter()
        .filter(|entry| entry.key().ends_with(&suffix))
        .map(|entry| *entry.value())
        .sum()
}

async fn write_one(tx: &WriteQueue, tasks: &WriteQueueTasks, tenant_id: &str, number: i64) {
    let task_id = register_task(
        tasks.as_ref(),
        &format!("task_{tenant_id}_{number}"),
        number,
        1,
    );
    enqueue_write(
        tx,
        task_id.clone(),
        vec![WriteAction::Add(text_document(
            &format!("doc{number}"),
            "title",
            "row",
        ))],
    )
    .await;
    wait_for_task_success(tasks.as_ref(), &task_id).await;
}

/// The commit that brings the inserts since the last trim to `every` keeps
/// the newest `keep` rows, so the table never holds `keep + every` rows.
#[tokio::test]
async fn client_task_rows_are_committed_with_the_batch_and_trimmed_to_the_newest() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tenant_id = "client_task_rows";
    let (keep, every) = (5, 3);
    let _bound = set_client_task_bound_for_test(tenant_id, keep, every);
    let (tx, _handle, tasks, _oplog) = setup_write_queue_with_oplog(&tmp, tenant_id);
    let tenant_path = tmp.path().join(tenant_id);
    for n in 1..=12_i64 {
        write_one(&tx, &tasks, tenant_id, 1_000 + n).await;
        let rows = client_task_numbers(&tenant_path);
        assert!(
            rows.contains(&(1_000 + n)),
            "task {n} succeeded without its client task row: {rows:?}"
        );
        assert!(
            rows.len() < keep + every,
            "after task {n} the table holds {} rows: {rows:?}",
            rows.len()
        );
    }
    // Trims ran with tasks 3, 6, 9 and 12.
    assert_eq!(
        client_task_numbers(&tenant_path),
        (1_008..=1_012).collect::<Vec<_>>()
    );
}

/// No reader can see a task succeeded before its row is committed: the row
/// rides in the version transaction that precedes the success.
#[tokio::test]
async fn a_task_reads_succeeded_only_after_its_row_commits() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tenant_id = "row_before_success";
    let (tx, _handle, tasks, _oplog) = setup_write_queue_with_oplog(&tmp, tenant_id);
    let tenant_path = tmp.path().join(tenant_id);
    let rows_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    for number in [2_001_i64, 2_002] {
        let task_id = format!("task_{tenant_id}_{number}");
        let (path, seen) = (tenant_path.clone(), Arc::clone(&rows_seen));
        TASK_SUCCEEDED_HOOKS.insert(
            task_id,
            Arc::new(move || {
                let rows = client_task_numbers(&path);
                seen.lock().unwrap().push((number, rows.contains(&number)));
            }),
        );
    }
    write_one(&tx, &tasks, tenant_id, 2_001).await;
    write_one(&tx, &tasks, tenant_id, 2_002).await;
    for number in [2_001_i64, 2_002] {
        TASK_SUCCEEDED_HOOKS.remove(&format!("task_{tenant_id}_{number}"));
    }
    // Copied out so a failure here does not poison the lock for a late hook.
    let rows_seen = rows_seen.lock().unwrap().clone();
    assert_eq!(
        rows_seen,
        vec![(2_001, true), (2_002, true)],
        "a task read succeeded while its client task row was not committed"
    );
}

/// Whether a trim is due is counted in the store beside the rows, so a queue
/// start never walks the table: its first commit on a store already holding
/// `keep` rows reads none of them. The commit that is due walks them.
#[tokio::test]
async fn a_queue_start_walks_no_client_task_rows_until_a_trim_is_due() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tenant_id = "trim_walk";
    let keep = 1_000;
    let (tx, _handle, tasks, _oplog) = setup_write_queue_with_oplog(&tmp, tenant_id);
    let tenant_path = tmp.path().join(tenant_id);
    // Rows an earlier run left, without a trim since.
    let earlier: Vec<_> = (1..=keep as i64)
        .map(|number| ClientTaskRow {
            number,
            last_seq: 0,
        })
        .collect();
    VersionStore::open(&tenant_path)
        .unwrap()
        .apply_receipts_and_tasks_with_hook(&[], &[], &earlier, None, |_| Ok(()))
        .unwrap();
    let _bound = set_client_task_bound_for_test(tenant_id, keep, 2);

    let before = client_task_steps(tenant_id);
    write_one(&tx, &tasks, tenant_id, 5_001).await;
    let first_commit = client_task_steps(tenant_id) - before;
    assert!(
        first_commit < 200,
        "the queue's first commit took {first_commit} VM steps on a table of {keep} rows"
    );

    let before = client_task_steps(tenant_id);
    write_one(&tx, &tasks, tenant_id, 5_002).await;
    let trim_commit = client_task_steps(tenant_id) - before;
    assert!(
        trim_commit > keep as i64,
        "the due trim took only {trim_commit} VM steps: the count does not see the walk"
    );
    let rows = client_task_numbers(&tenant_path);
    assert_eq!(rows.len(), keep);
    assert_eq!(rows.last(), Some(&5_002));
}

/// Whether a commit writes client task rows is the manager's own fact (its HA
/// log), not the process environment: an HA test running beside an ordinary
/// engine in the same process must not cost the ordinary engine its rows.
#[tokio::test]
#[serial_test::serial]
async fn ordinary_manager_writes_client_task_rows_while_another_test_sets_the_ha_env() {
    let tmp = tempfile::TempDir::new().unwrap();
    let manager = crate::index::manager::IndexManager::new(tmp.path());
    let tenant_id = "ordinary_beside_ha";
    manager.create_tenant(tenant_id).unwrap();
    let _ha_env = WriteQueueEnvVarRestoreGuard::apply("FLAPJACK_HA_S3_LOG", Some("1"));
    assert!(manager.ha_log().is_none());
    let task = add_documents_and_wait_for_test(
        &manager,
        tenant_id,
        vec![text_document("doc1", "title", "row")],
    )
    .await
    .unwrap();
    assert_eq!(
        client_task_numbers(&tmp.path().join(tenant_id)),
        vec![task.numeric_id],
        "an ordinary engine's finished write has no client task row"
    );
}
