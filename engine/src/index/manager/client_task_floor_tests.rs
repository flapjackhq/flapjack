//! The task id floor: before this process issues an index its first id, the
//! counter rises above every number that index's client task table holds.
use super::*;
use crate::index::version_store::{ClientTaskRow, VersionStore};
use std::time::{Duration, Instant};

/// A row another run left behind, ahead of this process's clock.
fn plant_client_task(base: &std::path::Path, index: &str, number: i64) {
    VersionStore::open(&base.join(index))
        .unwrap()
        .apply_receipts_and_tasks_with_hook(
            &[],
            &[],
            &[ClientTaskRow {
                number,
                last_seq: 0,
            }],
            None,
            |_| Ok(()),
        )
        .unwrap();
}

/// A full copy replaces the destination's folder, table included: the next
/// id for that name reads the copied numbers though the name was floored.
#[tokio::test]
async fn copy_onto_a_floored_name_reads_the_copied_numbers_again() {
    let temp = TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("dest").unwrap();
    manager.create_tenant("src").unwrap();
    let ahead = manager.next_numeric_task_id("dest") + 1_000_000_000;
    plant_client_task(temp.path(), "src", ahead);

    let copy = manager.copy_index("src", "dest", None).await.unwrap();
    let next = manager.next_numeric_task_id("dest");
    assert!(
        copy.numeric_id > ahead && next > ahead,
        "after the copy, ids {} and {next} for `dest` reuse a copied number at or below {ahead}",
        copy.numeric_id
    );
    manager.graceful_shutdown().await;
}

/// A store held by another connection delays the first id at most the floor
/// read's own wait; the id goes out without a floor, and the next id reads
/// the floor once the store is free.
#[tokio::test]
async fn a_locked_store_delays_an_id_briefly_and_a_later_id_reads_the_floor() {
    let temp = TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("locked").unwrap();
    let ahead = current_epoch_millis() + 1_000_000_000;
    plant_client_task(temp.path(), "locked", ahead);
    let holder =
        rusqlite::Connection::open(VersionStore::database_path(&temp.path().join("locked")))
            .unwrap();
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();

    let started = Instant::now();
    let unfloored = manager.next_numeric_task_id("locked");
    let waited = started.elapsed();
    assert!(
        waited < Duration::from_millis(150),
        "a busy floor read held the id for {waited:?}"
    );
    assert!(
        unfloored < ahead,
        "fixture: the floor was read through the lock"
    );

    holder.execute_batch("ROLLBACK").unwrap();
    let floored = manager.next_numeric_task_id("locked");
    assert!(
        floored > ahead,
        "the id after the lock cleared, {floored}, did not read the floor {ahead}"
    );
    manager.graceful_shutdown().await;
}
