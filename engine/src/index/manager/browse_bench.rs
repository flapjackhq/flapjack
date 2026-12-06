//! Opt-in timing harness for the exact browse and deleteByQuery walks at
//! size, against today's main-branch way (ranked search paged by offset).
//! Ignored by default; run it with an optimized build:
//!
//! FLAPJACK_BROWSE_BENCH_RECORDS=100000 \
//!   cargo test --release --lib -- --ignored exact_walks_at_size --nocapture
//!
//! Records are written in five commits (five segments). Half match
//! `kind:odd`; about 0.01% match `tier:rare` and 1% `tier:some`. The filter
//! rows time the first, middle and last page of each, both ways. Above
//! FLAPJACK_BROWSE_BENCH_MAIN_MAX records (default 200,000) the main-branch
//! full runs are timed at their last page only, because a full run costs the
//! sum of every offset. FLAPJACK_BROWSE_BENCH_SELECTIVE_ONLY=1 skips the
//! full-run rows.
use crate::index::settings::IndexSettings;
use crate::index::SearchOptions;
use crate::query::executor::stored_records_read_on_this_thread as stored_reads;
use crate::types::{Document, FieldValue, Filter};
use crate::IndexManager;
use serde_json::json;
use std::time::Instant;

const PAGE: usize = 1000;

fn env(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn tier(i: usize) -> &'static str {
    if i.is_multiple_of(10_000) {
        "rare"
    } else if i.is_multiple_of(100) {
        "some"
    } else {
        "none"
    }
}

fn build(dir: &std::path::Path, records: usize) -> std::sync::Arc<IndexManager> {
    let manager = IndexManager::new(dir);
    manager.create_tenant("bench").unwrap();
    let settings = IndexSettings {
        attributes_for_faceting: vec!["kind".into(), "tier".into()],
        ..Default::default()
    };
    settings.save(dir.join("bench/settings.json")).unwrap();
    manager.invalidate_settings_cache("bench");
    let index = manager.get_or_load("bench").unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 2_000_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    let per_segment = records.div_ceil(5);
    for i in 0..records {
        let kind = if i % 2 == 1 { "odd" } else { "even" };
        let record = json!({
            "objectID": format!("r{i:08}"), "title": "item", "kind": kind, "tier": tier(i)
        });
        let doc = Document::from_json(&record).unwrap();
        writer
            .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
            .unwrap();
        if i % per_segment == per_segment - 1 {
            writer.commit().unwrap();
        }
    }
    writer.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    index.reload().unwrap().build();
    manager
}

fn eq(field: &str, value: &str) -> Filter {
    Filter::Equals {
        field: field.into(),
        value: FieldValue::Text(value.into()),
    }
}

fn ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

fn bench_line(name: &str, started: Instant, pages: usize, worst_ms: f64, reads: u64, n: usize) {
    println!(
        "BENCH {name}: records {n}, total {:.1} ms, pages {pages}, worst page {worst_ms:.2} ms, \
         stored records read {reads}",
        ms(started)
    );
}

/// One page of the exact walk: (objectIDs, more, match count).
fn new_page(
    manager: &IndexManager,
    filter: Option<&Filter>,
    (after, limit): (Option<&str>, usize),
    known: Option<usize>,
) -> (Vec<String>, bool, usize) {
    let opts = SearchOptions {
        filter,
        ..Default::default()
    };
    let page = manager
        .browse_page("bench", "", &opts, (after, limit), known)
        .unwrap();
    let ids = page.documents.into_iter().map(|doc| doc.id).collect();
    (ids, page.more, page.count)
}

/// One page of main's way: (returned, total).
fn main_page(
    manager: &IndexManager,
    (offset, limit): (usize, usize),
    filter: Option<&Filter>,
) -> (usize, usize) {
    let result = manager
        .search_with_options(
            "bench",
            "",
            &SearchOptions {
                filter,
                limit,
                offset,
                requires_todays_ranking: true,
                ..Default::default()
            },
        )
        .unwrap();
    (result.documents.len(), result.total)
}

fn browse_cursor(manager: &IndexManager, records: usize) {
    let (started, reads) = (Instant::now(), stored_reads());
    let (mut after, mut known, mut pages, mut seen, mut worst) =
        (None::<String>, None, 0, 0, 0.0f64);
    loop {
        let page_started = Instant::now();
        let (ids, more, count) = new_page(manager, None, (after.as_deref(), PAGE), known);
        worst = worst.max(ms(page_started));
        (pages, seen, known) = (pages + 1, seen + ids.len(), Some(count));
        after = ids.last().cloned();
        if !more {
            break;
        }
    }
    assert_eq!(seen, records);
    let reads = stored_reads() - reads;
    bench_line("browse cursor", started, pages, worst, reads, records);
}

/// Main's way over every page of `filter`, or only its last page at size.
fn main_full(
    manager: &IndexManager,
    name: &str,
    filter: Option<&Filter>,
    matches: usize,
    n: usize,
) {
    let (started, reads) = (Instant::now(), stored_reads());
    if n > env("FLAPJACK_BROWSE_BENCH_MAIN_MAX", 200_000) {
        main_page(manager, (matches - PAGE, PAGE), filter);
        let reads = stored_reads() - reads;
        let name = format!("{name}, last page only");
        bench_line(&name, started, 1, ms(started), reads, n);
        return;
    }
    let (mut offset, mut pages, mut worst) = (0, 0, 0.0f64);
    loop {
        let page_started = Instant::now();
        let (returned, total) = main_page(manager, (offset, PAGE), filter);
        worst = worst.max(ms(page_started));
        (pages, offset) = (pages + 1, offset + returned);
        if returned < PAGE || offset >= total {
            break;
        }
    }
    bench_line(name, started, pages, worst, stored_reads() - reads, n);
}

fn delete_ids(manager: &IndexManager, records: usize) {
    let (started, reads) = (Instant::now(), stored_reads());
    let odd = eq("kind", "odd");
    let ids = manager
        .matching_object_ids("bench", &odd, None)
        .unwrap()
        .unwrap();
    assert_eq!(ids.len(), records / 2);
    let reads = stored_reads() - reads;
    bench_line(
        "deleteByQuery ids cursor",
        started,
        1,
        ms(started),
        reads,
        records,
    );
    main_full(
        manager,
        "deleteByQuery ids main",
        Some(&odd),
        records / 2,
        records,
    );
}

/// First and middle page of a selective filter, both ways.
fn selective(manager: &IndexManager, records: usize) {
    let some = records.div_ceil(100) - records.div_ceil(10_000);
    for (name, field, value, matches) in [
        ("0.01%", "tier", "rare", records.div_ceil(10_000)),
        ("1%", "tier", "some", some),
        ("50%", "kind", "odd", records / 2),
    ] {
        let filter = eq(field, value);
        let limit = (matches / 10).clamp(1, PAGE);
        let last = matches.div_ceil(limit) - 1;
        let (mut after, mut known, mut seen) = (None::<String>, None, 0);
        for page in 0..=last {
            let started = Instant::now();
            let (ids, more, count) =
                new_page(manager, Some(&filter), (after.as_deref(), limit), known);
            let new_ms = ms(started);
            assert_eq!(count, matches);
            assert_eq!(more, page < last);
            seen += ids.len();
            (after, known) = (ids.last().cloned(), Some(count));
            if page == 0 || page == last / 2 || page == last {
                let started = Instant::now();
                main_page(manager, (page * limit, limit), Some(&filter));
                println!(
                    "BENCH browse {name} filter ({matches} matches, hitsPerPage {limit}) \
                     page {} of {}: records {records}, new {new_ms:.2} ms, main {:.2} ms",
                    page + 1,
                    last + 1,
                    ms(started)
                );
            }
        }
        assert_eq!(seen, matches);
    }
}

#[tokio::test]
#[ignore = "timing harness: FLAPJACK_BROWSE_BENCH_RECORDS=<n> --ignored --nocapture"]
async fn exact_walks_at_size() {
    let records = env("FLAPJACK_BROWSE_BENCH_RECORDS", 100_000);
    let dir = tempfile::TempDir::new().unwrap();
    let manager = build(dir.path(), records);
    selective(&manager, records);
    if env("FLAPJACK_BROWSE_BENCH_SELECTIVE_ONLY", 0) == 0 {
        browse_cursor(&manager, records);
        main_full(&manager, "browse main", None, records, records);
        delete_ids(&manager, records);
    }
}
