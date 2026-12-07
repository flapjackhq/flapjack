//! Measurements for the client task table, not checks: run with
//! `--ignored --nocapture`. Each prints one `CLIENT_TASK_MEASURE` line.
use super::*;
use crate::index::version_store::{ClientTaskBound, ClientTaskRow, VersionStore, CLIENT_TASK_KEEP};
use std::time::Instant;

fn micros_at(sorted: &[u128], q: f64) -> u128 {
    sorted[((sorted.len() as f64 * q) as usize).min(sorted.len() - 1)]
}

/// Commit cost the rows add, trim cost at the kept size, store growth, and the
/// read a task route falls back to.
#[test]
#[ignore]
fn measure_client_task_store_costs() {
    let commits: usize = std::env::var("CLIENT_TASK_MEASURE_COMMITS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(400);
    let temp = TempDir::new().unwrap();
    let tenant = temp.path().join("measured");
    std::fs::create_dir_all(&tenant).unwrap();
    let store = VersionStore::open(&tenant).unwrap();
    let empty_bytes = std::fs::metadata(VersionStore::database_path(&tenant))
        .unwrap()
        .len();

    // One synced transaction per commit either way (it carries the batch's
    // finalized-admission id); alternate with and without its one row.
    let (mut without, mut with) = (Vec::new(), Vec::new());
    for n in 0..commits {
        let task_id = format!("task_measured_{n}");
        let row = [ClientTaskRow {
            number: n as i64,
            last_seq: n as u64,
        }];
        let rows: &[ClientTaskRow] = if n % 2 == 0 { &[] } else { &row };
        let started = Instant::now();
        store
            .apply_receipts_and_tasks_with_hook(&[], &[task_id.as_str()], rows, None, |_| Ok(()))
            .unwrap();
        let elapsed = started.elapsed().as_micros();
        if rows.is_empty() {
            &mut without
        } else {
            &mut with
        }
        .push(elapsed);
    }
    without.sort_unstable();
    with.sort_unstable();

    // Fill to the kept size plus one trim interval, then time the commit that
    // carries the trim back down to the kept size.
    let filled = Instant::now();
    let rows: Vec<_> = (1_000_000..1_000_000 + CLIENT_TASK_KEEP as i64 + 20_000)
        .map(|number| ClientTaskRow {
            number,
            last_seq: 0,
        })
        .collect();
    for chunk in rows.chunks(10_000) {
        store
            .apply_receipts_and_tasks_with_hook(&[], &[], chunk, None, |_| Ok(()))
            .unwrap();
    }
    let fill_s = filled.elapsed().as_secs_f64();
    // A commit at that size that is not due (as a queue's first commit is),
    // then the one that is due.
    let row = |number| {
        [ClientTaskRow {
            number,
            last_seq: 0,
        }]
    };
    let started = Instant::now();
    store
        .apply_receipts_and_tasks_with_hook(
            &[],
            &[],
            &row(1_999_999),
            Some(ClientTaskBound::default()),
            |_| Ok(()),
        )
        .unwrap();
    let not_due_ms = started.elapsed().as_secs_f64() * 1_000.0;
    let due = ClientTaskBound {
        keep: CLIENT_TASK_KEEP,
        every: 1,
    };
    let started = Instant::now();
    store
        .apply_receipts_and_tasks_with_hook(&[], &[], &row(2_000_000), Some(due), |_| Ok(()))
        .unwrap();
    let trim_ms = started.elapsed().as_secs_f64() * 1_000.0;
    drop(store);
    let kept_bytes = std::fs::metadata(VersionStore::database_path(&tenant))
        .unwrap()
        .len();

    // The task route's fallback read, store idle, rows present and absent.
    let mut reads = Vec::new();
    for n in 0..2_000_i64 {
        let number = if n % 2 == 0 { 1_100_000 + n } else { 5 + n };
        let started = Instant::now();
        VersionStore::read_client_task(&tenant, number);
        reads.push(started.elapsed().as_micros());
    }
    reads.sort_unstable();

    println!(
        "CLIENT_TASK_MEASURE commits={commits} commit_without_row_p50_us={} commit_with_row_p50_us={} commit_without_row_p99_us={} commit_with_row_p99_us={} fill_rows={} fill_s={fill_s:.1} not_due_commit_at_size_ms={not_due_ms:.2} trim_commit_ms={trim_ms:.1} store_bytes_empty={empty_bytes} store_bytes_at_keep={kept_bytes} read_p50_us={} read_p99_us={}",
        micros_at(&without, 0.5),
        micros_at(&with, 0.5),
        micros_at(&without, 0.99),
        micros_at(&with, 0.99),
        rows.len(),
        micros_at(&reads, 0.5),
        micros_at(&reads, 0.99),
    );
}

/// The id floor: the first id per index name in a process reads its table;
/// every later id pays one set lookup.
#[tokio::test]
#[ignore]
async fn measure_task_id_floor_check() {
    let temp = TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("floored").unwrap();
    let calls = 1_000_000;
    let started = Instant::now();
    manager.next_numeric_task_id("floored");
    let first_us = started.elapsed().as_micros();
    let started = Instant::now();
    for _ in 0..calls {
        std::hint::black_box(manager.next_numeric_task_id("floored"));
    }
    let with_ns = started.elapsed().as_nanos() / calls as u128;
    // The same loop without the floor: the counter and the alias check alone.
    let started = Instant::now();
    for _ in 0..calls {
        let numeric_id = manager
            .next_task_numeric_id
            .fetch_add(1, AtomicOrdering::Relaxed);
        std::hint::black_box(manager.tasks.contains_key(&numeric_id.to_string()));
    }
    let without_ns = started.elapsed().as_nanos() / calls as u128;
    println!(
        "CLIENT_TASK_MEASURE floor_first_call_us={first_us} id_with_floor_check_ns={with_ns} id_without_floor_check_ns={without_ns} calls={calls}"
    );
    manager.graceful_shutdown().await;
}

/// The actual PIPE1 per-group API, including connection/schema/commit, and its
/// due trim at the retained bound. Laptop-local storage, never an EBS estimate.
#[cfg(feature = "s3-snapshots")]
#[test]
#[ignore]
fn measure_ha_apply_group_task_store_sync() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("measured-ha");
    std::fs::create_dir_all(&path).unwrap();
    let mut times = Vec::new();
    for number in 1..=100 {
        let start = Instant::now();
        VersionStore::record_client_tasks(
            &path,
            &[ClientTaskRow {
                number,
                last_seq: number as u64,
            }],
        )
        .unwrap();
        times.push(start.elapsed().as_secs_f64() * 1000.);
    }
    let store = VersionStore::open(&path).unwrap();
    let rows: Vec<_> = (1_000_000..1_220_000)
        .map(|number| ClientTaskRow {
            number,
            last_seq: number as u64,
        })
        .collect();
    for rows in rows.chunks(10_000) {
        store
            .apply_receipts_and_tasks_with_hook(&[], &[], rows, None, |_| Ok(()))
            .unwrap();
    }
    let connection = rusqlite::Connection::open(VersionStore::database_path(&path)).unwrap();
    connection
        .execute(
            "UPDATE client_task_trim SET since_trim=19999 WHERE id=0",
            [],
        )
        .unwrap();
    drop(connection);
    drop(store);
    let start = Instant::now();
    VersionStore::record_client_tasks(
        &path,
        &[ClientTaskRow {
            number: 2_000_000,
            last_seq: 2_000_000,
        }],
    )
    .unwrap();
    let trim_ms = start.elapsed().as_secs_f64() * 1000.;
    let connection = rusqlite::Connection::open(VersionStore::database_path(&path)).unwrap();
    let kept: i64 = connection
        .query_row("SELECT COUNT(*) FROM client_tasks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(kept, CLIENT_TASK_KEEP as i64);
    times.sort_by(f64::total_cmp);
    println!(
        "HA_APPLY_GROUP_TASK_STORE {}",
        serde_json::json!({"store":"laptop-local", "groups":times.len(),"tasks_per_group":1,"mean_ms":times.iter().sum::<f64>()/times.len() as f64,"p50_ms":times[49],"p95_ms":times[94],"p99_ms":times[98],"max_ms":times[99],"due_trim_ms":trim_ms,"rows_after_trim":kept})
    );
}
