//! Opt-in timing harness for partial updates at size. Ignored by default;
//! run it with an optimized build, in a new directory:
//!
//! FLAPJACK_PATCH_BENCH_DIR=<new dir> FLAPJACK_PATCH_BENCH_RECORDS=3000000 \
//! FLAPJACK_PATCH_BENCH_RECORD_BYTES=1000 \
//!   cargo test --release -p flapjack --lib --features vector-search -- \
//!   --ignored partial_update_cost_at_size --nocapture
//!
//! Each row compares `save`, what the handler did before this change (read
//! the record in the caller with a scored term query, merge, queue a
//! whole-record upsert), with `patch` (queue the patch; the write thread
//! reads and merges). Every row uses its own ids, spread across the whole
//! index and never read before in the run, so each base read misses the
//! doc-store block cache. Records are padded with seeded random letters, so
//! the doc store holds them at about their size. A run that builds the
//! index only builds it (`BENCH fixture built`); later runs reuse it and
//! measure. `FLAPJACK_PATCH_BENCH_ID_OFFSET` starts a run's ids elsewhere,
//! so a cold run reads records no earlier run rewrote; the `BENCH done`
//! line prints the ids used. Run order: build; drop the OS page cache
//! (Linux: `sync; echo 3 > /proc/sys/vm/drop_caches`); cold run at offset
//! 0; read the index files; warm run at the offset the cold run ended.
//! Bars follow the review of the change; each row prints one `BENCH` line
//! per mode, and peak resident memory is printed at the start and the end.
use crate::index::partial_update::{merge_partial_update, PartialPatch, RecordPatches};
use crate::types::Document;
use crate::IndexManager;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

const TENANT: &str = "bench";

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn object_id(i: usize) -> String {
    format!("r{i:08}")
}

/// `len` letters and digits from a generator seeded with the record number:
/// the doc store cannot compress them away, so a cold read pays real I/O.
fn pad(seed: usize, len: usize) -> String {
    const SYMBOLS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut state = (seed as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            SYMBOLS[(state % SYMBOLS.len() as u64) as usize] as char
        })
        .collect()
}

/// Peak resident memory of this process (Linux `VmHWM`), else `n/a`.
fn peak_rss() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    (status.lines())
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .map_or("n/a".to_string(), |value| value.trim().replace(' ', ""))
}

/// Write the records in five equal commits (five segments), or reuse an
/// index this harness built with the same record count (then `true`).
fn build(dir: &std::path::Path, records: usize, record_bytes: usize) -> (Arc<IndexManager>, bool) {
    let manager = IndexManager::new(dir);
    if dir.join(TENANT).exists() {
        let docs = manager
            .get_or_load(TENANT)
            .unwrap()
            .reader()
            .searcher()
            .num_docs();
        assert_eq!(
            docs,
            records as u64,
            "{} holds another fixture: give FLAPJACK_PATCH_BENCH_DIR a new directory",
            dir.display()
        );
        return (manager, true);
    }
    manager.create_tenant(TENANT).unwrap();
    let index = manager.get_or_load(TENANT).unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 2_000_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    let per_segment = records.div_ceil(5);
    for i in 0..records {
        let doc = Document::from_json(
            &json!({"objectID": object_id(i), "count": 0, "pad": pad(i, record_bytes)}),
        )
        .unwrap();
        writer
            .add_document(index.converter().to_tantivy(&doc, None).unwrap())
            .unwrap();
        if i % per_segment == per_segment - 1 {
            writer.commit().unwrap();
        }
    }
    writer.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    drop(index);
    manager.unload(&TENANT.to_string()).unwrap();
    (manager, false)
}

/// Ids spread across the whole index, each handed out once per run (after
/// one full pass they repeat).
struct Ids {
    records: usize,
    next: usize,
}

impl Ids {
    fn take(&mut self, count: usize) -> Vec<String> {
        // One request never names a record twice (two saves of one id in
        // one request would write it twice).
        assert!(
            count <= self.records,
            "FLAPJACK_PATCH_BENCH_RECORDS < {count}"
        );
        // A stride coprime with the record count visits every record once.
        let stride = (1..)
            .map(|k| 7_919 * k + 1)
            .find(|s: &usize| gcd(*s, self.records) == 1)
            .unwrap();
        let ids = (self.next..self.next + count)
            .map(|k| object_id(k % self.records * stride % self.records))
            .collect();
        self.next += count;
        ids
    }
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

fn increment() -> serde_json::Map<String, serde_json::Value> {
    json!({"count": {"_operation": "Increment", "value": 1}})
        .as_object()
        .unwrap()
        .clone()
}

/// The read the handler made before this change: a scored term query.
fn scored_read(manager: &IndexManager, id: &str) -> Option<Document> {
    let index = manager.get_or_load(TENANT).unwrap();
    let searcher = index.reader().searcher();
    let schema = index.inner().schema();
    let term = tantivy::Term::from_field_text(schema.get_field("_id").unwrap(), id);
    let query = tantivy::query::TermQuery::new(term, tantivy::schema::IndexRecordOption::Basic);
    let top = searcher
        .search(
            &query,
            &tantivy::collector::TopDocs::with_limit(1).order_by_score(),
        )
        .unwrap();
    let (_, address) = top.first()?;
    Some(
        index
            .converter()
            .from_tantivy(searcher.doc(*address).unwrap(), &schema, id.to_string())
            .unwrap(),
    )
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Save,
    Patch,
}

/// One request that increments `ids`; answers when it is durable.
async fn request(manager: &Arc<IndexManager>, mode: Mode, ids: &[String]) -> Duration {
    let started = Instant::now();
    let task = match mode {
        Mode::Save => {
            let docs = ids
                .iter()
                .map(|id| {
                    merge_partial_update(scored_read(manager, id), id, &increment(), true)
                        .unwrap()
                        .unwrap()
                })
                .collect();
            manager.apply_document_changes(TENANT, vec![], docs, vec![])
        }
        Mode::Patch => {
            let patches = ids
                .iter()
                .map(|id| {
                    RecordPatches::new(
                        id.clone(),
                        vec![PartialPatch {
                            body: increment(),
                            create_if_not_exists: true,
                            position: None,
                        }],
                    )
                })
                .collect();
            (manager.apply_document_changes_wait(TENANT, vec![], vec![], patches)).await
        }
    }
    .unwrap();
    // A 10,000-record request can outlast the 30 s durable wait; time it.
    let wait = manager.wait_for_write_durable(&task.id);
    IndexManager::with_durable_write_timeout_for_test(Duration::from_secs(1_800), wait)
        .await
        .unwrap();
    started.elapsed()
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn quantile(sorted: &[Duration], q: f64) -> Duration {
    sorted[((sorted.len() - 1) as f64 * q).round() as usize]
}

const MODES: [Mode; 2] = [Mode::Save, Mode::Patch];

/// R1: one patch of one record, 200 in a row.
async fn r1(manager: &Arc<IndexManager>, ids: &mut Ids) {
    let mut p99 = Vec::new();
    for mode in MODES {
        let mut times = Vec::new();
        for id in ids.take(200) {
            times.push(request(manager, mode, &[id]).await);
        }
        times.sort();
        let (p50, high) = (quantile(&times, 0.5), quantile(&times, 0.99));
        p99.push(high);
        println!(
            "BENCH row=R1 single mode={mode:?} n=200 p50_ms={:.2} p99_ms={:.2}",
            ms(p50),
            ms(high)
        );
    }
    println!(
        "BENCH row=R1 bar=\"patch p99 <= 1.5x save p99 warm, 2x cold\" ratio={:.2}",
        ms(p99[1]) / ms(p99[0])
    );
}

/// R2 and R7: one request of `count` patches.
async fn one_request(manager: &Arc<IndexManager>, ids: &mut Ids, row: &str, count: usize) {
    let mut times = Vec::new();
    for mode in MODES {
        let took = request(manager, mode, &ids.take(count)).await;
        times.push(took);
        println!(
            "BENCH row={row} batch{count} mode={mode:?} answer_ms={:.1}",
            ms(took)
        );
    }
    println!(
        "BENCH row={row} bar=\"patch <= 1.5x save warm, 2x cold\" ratio={:.2}",
        ms(times[1]) / ms(times[0])
    );
}

/// R3: a save sent 100 ms into a 1,000-patch request; time to its answer.
async fn r3(manager: &Arc<IndexManager>, ids: &mut Ids) {
    let mut probes = Vec::new();
    for mode in MODES {
        let batch = ids.take(1_000);
        let probe_id = ids.take(1).remove(0);
        let background = {
            let manager = Arc::clone(manager);
            tokio::spawn(async move { request(&manager, mode, &batch).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = Instant::now();
        let probe = Document::from_json(&json!({"objectID": probe_id, "count": 1})).unwrap();
        let task = manager.add_documents(TENANT, vec![probe]).unwrap();
        manager.wait_for_write_durable(&task.id).await.unwrap();
        let probe_took = started.elapsed();
        let batch_took = background.await.unwrap();
        probes.push(probe_took);
        println!(
            "BENCH row=R3 save_during_batch1000 mode={mode:?} probe_answer_ms={:.1} batch_answer_ms={:.1}",
            ms(probe_took),
            ms(batch_took)
        );
    }
    println!(
        "BENCH row=R3 bar=\"patch probe < 1000 ms and <= save probe + 250 ms\" pass={}",
        probes[1] < Duration::from_secs(1) && probes[1] <= probes[0] + Duration::from_millis(250)
    );
}

/// R4: 32 single-record requests at once; time to the last answer.
async fn r4(manager: &Arc<IndexManager>, ids: &mut Ids) {
    for mode in MODES {
        let started = Instant::now();
        let requests: Vec<_> = ids
            .take(32)
            .into_iter()
            .map(|id| {
                let manager = Arc::clone(manager);
                tokio::spawn(async move { request(&manager, mode, &[id]).await })
            })
            .collect();
        for request in requests {
            request.await.unwrap();
        }
        let last = started.elapsed();
        println!(
            "BENCH row=R4 concurrent32 mode={mode:?} last_answer_ms={:.1} bar=\"< 1000 ms\" pass={}",
            ms(last),
            last < Duration::from_secs(1)
        );
    }
}

/// R5: a second write queued behind an unpublished save of the same record:
/// a patch against a second whole-record save, 50 records each.
async fn r5(manager: &Arc<IndexManager>, ids: &mut Ids) {
    let mut p50 = Vec::new();
    for mode in MODES {
        let mut times = Vec::new();
        for id in ids.take(50) {
            let first = Document::from_json(&json!({"objectID": id, "count": 10})).unwrap();
            manager.add_documents(TENANT, vec![first]).unwrap();
            let started = Instant::now();
            let task = match mode {
                Mode::Save => {
                    let second =
                        Document::from_json(&json!({"objectID": id, "count": 11})).unwrap();
                    manager.add_documents(TENANT, vec![second])
                }
                Mode::Patch => {
                    let patch = PartialPatch {
                        body: increment(),
                        create_if_not_exists: true,
                        position: None,
                    };
                    let patches = vec![RecordPatches::new(id.clone(), vec![patch])];
                    (manager.apply_document_changes_wait(TENANT, vec![], vec![], patches)).await
                }
            }
            .unwrap();
            manager.wait_for_write_durable(&task.id).await.unwrap();
            times.push(started.elapsed());
        }
        times.sort();
        p50.push(quantile(&times, 0.5));
        println!(
            "BENCH row=R5 behind_unpublished_save mode={mode:?} n=50 p50_ms={:.2} p99_ms={:.2}",
            ms(quantile(&times, 0.5)),
            ms(quantile(&times, 0.99))
        );
    }
    println!(
        "BENCH row=R5 bar=\"patch p50 within 10% of a second save\" ratio={:.2}",
        ms(p50[1]) / ms(p50[0])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "timing harness; needs FLAPJACK_PATCH_BENCH_DIR and an optimized build"]
async fn partial_update_cost_at_size() {
    let dir = std::path::PathBuf::from(std::env::var("FLAPJACK_PATCH_BENCH_DIR").unwrap());
    let records = env_usize("FLAPJACK_PATCH_BENCH_RECORDS", 3_000_000);
    let record_bytes = env_usize("FLAPJACK_PATCH_BENCH_RECORD_BYTES", 1_000);
    let started = Instant::now();
    let (manager, reused) = build(&dir, records, record_bytes);
    let segments = manager
        .get_or_load(TENANT)
        .unwrap()
        .reader()
        .searcher()
        .segment_readers()
        .len();
    println!(
        "BENCH fixture {} records={records} record_bytes={record_bytes} segments={segments} \
         cores={} build_s={:.1} peak_rss={}",
        if reused { "reused" } else { "built" },
        std::thread::available_parallelism().map_or(0, |n| n.get()),
        started.elapsed().as_secs_f64(),
        peak_rss()
    );
    if !reused {
        return;
    }
    let offset = env_usize("FLAPJACK_PATCH_BENCH_ID_OFFSET", 0);
    let mut ids = Ids {
        records,
        next: offset,
    };
    r1(&manager, &mut ids).await;
    one_request(&manager, &mut ids, "R2", 1_000).await;
    r3(&manager, &mut ids).await;
    r4(&manager, &mut ids).await;
    r5(&manager, &mut ids).await;
    one_request(&manager, &mut ids, "R7", 10_000).await;
    println!(
        "BENCH done ids={offset}..{} peak_rss={}",
        ids.next,
        peak_rss()
    );
}
