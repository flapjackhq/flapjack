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
    let waiting = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let held = std::sync::Arc::clone(&waiting);
    let (ready, reached) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let path = VersionStore::database_path(&temp.path().join("locked"));
    let holder = std::thread::spawn(move || {
        let connection = rusqlite::Connection::open(path).unwrap();
        connection.execute_batch("BEGIN EXCLUSIVE").unwrap();
        held.store(true, std::sync::atomic::Ordering::SeqCst);
        ready.send(()).unwrap();
        let _ = released.recv_timeout(Duration::from_secs(20));
        held.store(false, std::sync::atomic::Ordering::SeqCst);
        connection.execute_batch("ROLLBACK").unwrap();
    });
    reached.recv_timeout(Duration::from_secs(20)).unwrap();
    let started = Instant::now();
    let unfloored = manager.next_numeric_task_id("locked");
    let waited = started.elapsed();
    assert!(
        waiting.load(std::sync::atomic::Ordering::SeqCst),
        "busy read must answer while the SQLite transaction remains held"
    );
    eprintln!(
        "busy read answered before lock release: {:.6}s",
        waited.as_secs_f64()
    );
    assert!(
        unfloored < ahead,
        "fixture: the floor was read through the lock"
    );

    release.send(()).unwrap();
    holder.join().unwrap();
    let floored = manager.next_numeric_task_id("locked");
    assert!(
        floored > ahead,
        "the id after the lock cleared, {floored}, did not read the floor {ahead}"
    );
    manager.graceful_shutdown().await;
}
