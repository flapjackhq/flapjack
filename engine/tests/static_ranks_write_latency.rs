//! Size run: how long one record write waits until its task completes (what
//! the object handlers await before answering) right after (a) a cold open,
//! (b) a settings change adding a customRanking attribute and (c) a merge of
//! the whole index into one segment; and, after (c), what one-word and
//! empty-query searches cost until the merged segment's ranks are ready.
//! Uses only the public API, so the same file runs against any revision.
//!
//! `FLAPJACK_STATIC_RANKS_DIR` names a folder holding a `bench` index (the
//! static ranks size fixture); every run works on an APFS clone of it.
//! `FLAPJACK_STATIC_RANKS_RUNS` sets the runs per case (default 5).

use flapjack::index::settings::IndexSettings;
use flapjack::index::SearchOptions;
use flapjack::{Document, IndexManager};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn clone_fixture() -> (PathBuf, tempfile::TempDir) {
    let fixture = PathBuf::from(std::env::var("FLAPJACK_STATIC_RANKS_DIR").unwrap());
    let run = tempfile::TempDir::new_in(fixture.parent().unwrap()).unwrap();
    let status = std::process::Command::new("cp")
        .args(["-c", "-R"])
        .arg(fixture.join("bench"))
        .arg(run.path())
        .status()
        .unwrap();
    assert!(status.success());
    (run.path().to_path_buf(), run)
}

fn set_custom_ranking(dir: &Path, custom: &[&str]) {
    let path = dir.join("bench").join("settings.json");
    let mut settings = IndexSettings::load(&path).unwrap();
    settings.custom_ranking = Some(custom.iter().map(|s| s.to_string()).collect());
    settings.save(&path).unwrap();
}

fn ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1e3
}

async fn timed_write(manager: &IndexManager, id: &str) -> f64 {
    let record = Document::from_json(&serde_json::json!({
        "objectID": id, "title": "alpha written", "pop": 7, "sku": format!("sku-{id}")
    }))
    .unwrap();
    let started = Instant::now();
    manager
        .add_documents_sync("bench", vec![record])
        .await
        .unwrap();
    ms(started)
}

fn timed_search(manager: &IndexManager, query: &str) -> f64 {
    let opts = SearchOptions {
        limit: 20,
        ..Default::default()
    };
    let started = Instant::now();
    manager.search_with_options("bench", query, &opts).unwrap();
    ms(started)
}

async fn close(manager: Arc<IndexManager>) {
    manager.graceful_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "size run; needs FLAPJACK_STATIC_RANKS_DIR and --release"]
async fn record_write_after_cold_open_settings_change_and_merge_at_size() {
    let runs: usize = std::env::var("FLAPJACK_STATIC_RANKS_RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(5);
    for run in 1..=runs {
        // (a) The cold open is the first request; the write follows at once.
        let (dir, _clone) = clone_fixture();
        let manager = IndexManager::new(&dir);
        let started = Instant::now();
        let records = manager
            .get_or_load("bench")
            .unwrap()
            .reader()
            .searcher()
            .num_docs();
        let open_ms = ms(started);
        let write_ms = timed_write(&manager, "after-open").await;
        eprintln!("SIZE a run {run} ({records} records): cold open {open_ms:.1} ms, then one record write {write_ms:.1} ms");
        close(manager).await;

        // (b) A settled open, then a settings change adding desc(pop) to
        // asc(sku); the write follows at once.
        let (dir, _clone) = clone_fixture();
        set_custom_ranking(&dir, &["asc(sku)"]);
        let manager = IndexManager::new(&dir);
        manager.get_or_load("bench").unwrap();
        tokio::time::sleep(Duration::from_secs(20)).await;
        set_custom_ranking(&dir, &["asc(sku)", "desc(pop)"]);
        manager.invalidate_settings_cache("bench");
        let write_ms = timed_write(&manager, "after-settings").await;
        eprintln!("SIZE b run {run}: settings change adding desc(pop), then one record write {write_ms:.1} ms");
        close(manager).await;

        // (c) A settled open, a merge of every segment into one, the write
        // at once, then searches until three in a row of each kind take
        // under 100 ms (or 90 s pass).
        let (dir, _clone) = clone_fixture();
        let manager = IndexManager::new(&dir);
        manager.get_or_load("bench").unwrap();
        tokio::time::sleep(Duration::from_secs(20)).await;
        let started = Instant::now();
        manager.compact_index_sync("bench").await.unwrap();
        let merge_ms = ms(started);
        let merged = Instant::now();
        let write_ms = timed_write(&manager, "after-merge").await;
        eprintln!("SIZE c run {run}: merge into one segment {merge_ms:.1} ms, then one record write {write_ms:.1} ms");
        let mut fast_in_a_row = 0;
        while fast_in_a_row < 3 && merged.elapsed() < Duration::from_secs(90) {
            let at = ms(merged);
            let word = timed_search(&manager, "alpha");
            let empty = timed_search(&manager, "");
            eprintln!(
                "SIZE c run {run} search at +{at:.0} ms: one-word {word:.1} ms, empty {empty:.1} ms"
            );
            fast_in_a_row = if word < 100.0 && empty < 100.0 {
                fast_in_a_row + 1
            } else {
                0
            };
        }
        close(manager).await;
    }
}
