//! One observation per fixture, no warmup/retry/discard. Run with:
//! cargo bench --locked -p flapjack --features vector-search --bench replacement_overlay
//! Data lives in TempDirs, never in the result folder. HA is disabled. The
//! larger retention is fixture-only: the original cut must still be retained.
use flapjack::index::manager::publication::{
    publication_admission_is_fenced, PreStagedPublication, PublicationTarget,
};
use flapjack::index::settings::IndexSettings;
use flapjack::index::version_store::{ClientTaskRead, VersionStore};
use flapjack::index::SearchOptions;
use flapjack::{Document, IndexManager};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

const RECORDS: usize = 100_000;
const TASK_ROWS: usize = 220_000;

fn document(n: usize, generation: u64, vectors: bool) -> Document {
    let mut value =
        json!({"objectID":format!("r-{n:06}"),"generation":generation,"payload":"x".repeat(1024)});
    if vectors {
        value["_vectors"] = json!({"default":[generation as f32,0.,1.]});
    }
    Document::from_json(&value).unwrap()
}

fn configure(manager: &IndexManager, vectors: bool) {
    manager.create_tenant("live").unwrap();
    if vectors {
        IndexSettings {
            embedders: Some(std::collections::HashMap::from([(
                "default".into(),
                json!({"source":"userProvided","dimensions":3}),
            )])),
            ..Default::default()
        }
        .save(manager.base_path.join("live/settings.json"))
        .unwrap();
        manager.invalidate_settings_cache("live");
    }
}

async fn seed(manager: &IndexManager, count: usize, generation: u64, vectors: bool) -> i64 {
    let mut task = 0;
    for start in (0..count).step_by(1000) {
        let receipt = manager
            .add_documents_durable(
                "live",
                (start..(start + 1000).min(count))
                    .map(|n| document(n, generation, vectors))
                    .collect(),
            )
            .await
            .unwrap();
        manager.wait_for_write_durable(&receipt.id).await.unwrap();
        task = receipt.numeric_id;
    }
    task
}

fn verify(manager: &IndexManager, operations: usize, vectors: bool, tasks: i64, last_task: i64) {
    let mut seen = 0;
    let mut after = None;
    loop {
        let page = manager
            .browse_page(
                "live",
                "",
                &SearchOptions::default(),
                (after.as_deref(), 1000),
                None,
            )
            .unwrap();
        assert_eq!(page.count, RECORDS);
        for document in &page.documents {
            let n: usize = document.id.strip_prefix("r-").unwrap().parse().unwrap();
            assert_eq!(n, seen, "duplicate, missing or reordered ID");
            let value = document.to_json();
            assert_eq!(value["generation"], if n < operations { 2 } else { 1 });
            assert_eq!(value["payload"].as_str().unwrap(), "x".repeat(1024));
            seen += 1;
        }
        if !page.more {
            break;
        }
        after = Some(page.documents.last().unwrap().id.clone());
    }
    assert_eq!(seen, RECORDS);
    let path = manager.base_path.join("live");
    let connection = rusqlite::Connection::open(VersionStore::database_path(&path)).unwrap();
    assert_eq!(
        connection
            .query_row("SELECT COUNT(*) FROM client_tasks", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        tasks
    );
    assert_eq!(
        VersionStore::read_client_task(&path, 7),
        ClientTaskRead::Published(0)
    );
    assert!(matches!(
        VersionStore::read_client_task(&path, last_task),
        ClientTaskRead::Published(_)
    ));
    if vectors {
        let index = manager.get_vector_index("live").unwrap();
        assert_eq!(index.read().unwrap().len(), RECORDS);
        for n in [0, operations - 1, RECORDS - 1] {
            assert_eq!(
                index
                    .read()
                    .unwrap()
                    .get(&format!("r-{n:06}"))
                    .unwrap()
                    .unwrap(),
                vec![if n < operations { 2. } else { 1. }, 0., 1.]
            );
        }
    }
}

async fn measure(operations: usize, vectors: bool) -> Value {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    configure(&manager, vectors);
    seed(&manager, RECORDS, 0, vectors).await;
    // The opening drain and final publication both see a full historical table.
    let historical_seq = manager.get_oplog("live").unwrap().current_seq();
    let live_path = temp.path().join("live");
    let connection = rusqlite::Connection::open(VersionStore::database_path(&live_path)).unwrap();
    {
        let transaction = connection.unchecked_transaction().unwrap();
        let mut insert = transaction
            .prepare_cached("INSERT OR IGNORE INTO client_tasks(number,last_seq) VALUES(?1,?2)")
            .unwrap();
        for n in 1..=TASK_ROWS {
            insert
                .execute(rusqlite::params![
                    n as i64,
                    if n == 7 { 0 } else { historical_seq as i64 }
                ])
                .unwrap();
        }
        drop(insert);
        transaction
            .execute("UPDATE client_task_trim SET since_trim=0", [])
            .unwrap();
        transaction.commit().unwrap();
    }
    let opening_task_rows = connection
        .query_row("SELECT COUNT(*) FROM client_tasks", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    drop(connection);
    let opening = Instant::now();
    let baseline = manager
        .capture_replacement_staging_baseline("live")
        .await
        .unwrap();
    let opening_ms = opening.elapsed().as_secs_f64() * 1000.;
    let publication =
        PreStagedPublication::prepare(temp.path(), PublicationTarget::new("live").unwrap())
            .unwrap();
    let work = publication
        .paths()
        .staging
        .parent()
        .unwrap()
        .join(".bench-build");
    let stage = IndexManager::new(&work);
    configure(&stage, vectors);
    seed(&stage, RECORDS, 1, vectors).await;
    stage.drain_all_write_queues().await.unwrap();
    stage.unload(&"live".into()).unwrap();
    stage.scrub_transient_runtime_artifacts("live").unwrap();
    drop(stage);
    std::fs::rename(work.join("live"), &publication.paths().staging).unwrap();
    std::fs::remove_dir_all(work).unwrap();
    let last_task = seed(&manager, operations, 2, vectors).await;
    manager.drain_all_write_queues().await.unwrap();
    let connection =
        rusqlite::Connection::open(VersionStore::database_path(&temp.path().join("live"))).unwrap();
    let task_count = connection
        .query_row("SELECT COUNT(*) FROM client_tasks", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    drop(connection);
    let ready = Arc::new(Barrier::new(2));
    let done = Arc::new(AtomicBool::new(false));
    let watcher = {
        let (base, ready, done) = (temp.path().to_owned(), ready.clone(), done.clone());
        std::thread::spawn(move || {
            let target = PublicationTarget::new("live").unwrap();
            let pid = sysinfo::get_current_pid().unwrap();
            let mut system = sysinfo::System::new();
            let (mut peak, mut tick, mut intervals, mut start) = (0, 0, Vec::new(), None);
            ready.wait();
            loop {
                if tick % 10 == 0 {
                    assert!(system.refresh_process(pid));
                    peak = peak.max(system.process(pid).unwrap().memory());
                }
                tick += 1;
                let fenced = publication_admission_is_fenced(&base, &target);
                if fenced && start.is_none() {
                    start = Some(Instant::now());
                }
                if !fenced {
                    if let Some(begin) = start.take() {
                        intervals.push(begin.elapsed().as_secs_f64() * 1000.);
                    }
                }
                if done.load(Ordering::SeqCst) {
                    assert!(!fenced);
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            (peak, intervals)
        })
    };
    ready.wait();
    let begin = Instant::now();
    let publication_result = manager
        .replace_index_contents_from_pre_staged(publication, "live", baseline)
        .await;
    let total_ms = begin.elapsed().as_secs_f64() * 1000.;
    tokio::time::sleep(Duration::from_millis(3)).await;
    done.store(true, Ordering::SeqCst);
    let (peak, intervals) = watcher.join().unwrap();
    publication_result.unwrap();
    verify(&manager, operations, vectors, task_count, last_task);
    manager.graceful_shutdown().await;
    drop(manager);
    let restarted = IndexManager::new(temp.path());
    restarted.repair_publications_before_serve().unwrap();
    verify(&restarted, operations, vectors, task_count, last_task);
    restarted.graceful_shutdown().await;
    json!({"records":RECORDS,"operations":operations,"vectors":vectors,"task_rows":task_count,"opening_task_rows":opening_task_rows,"opening_ms":opening_ms,"fence_intervals_ms":intervals,"publication_ms":total_ms,"peak_publication_rss_mib":peak as f64/1048576.,"profile":if cfg!(debug_assertions){"debug"}else{"release"},"fence_poll_ms":1,"rss_poll_ms":10,"retention":300001,"readback":"all bodies, tasks, restart and vector count passed"})
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    std::env::remove_var("FLAPJACK_HA_S3_LOG");
    std::env::set_var("FLAPJACK_OPLOG_RETENTION", "300001");
    let sha = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let mut rows = Vec::new();
    for vectors in [false, true] {
        for operations in [10_000, 100_000] {
            let row = measure(operations, vectors).await;
            println!("REPLACEMENT_OVERLAY_ROW {}", row);
            rows.push(row);
        }
    }
    println!(
        "{}",
        json!({"source":String::from_utf8(sha.stdout).unwrap().trim(),"rows":rows})
    );
}
