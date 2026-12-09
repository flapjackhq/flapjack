//! Count, then rank: a routed search counts its matches in record order and,
//! when ranking them all is cheap, ranks every match by seeking its lists
//! (no tag build). Every answer equals the tags' answer (#381's path, forced
//! here through `count_rank::OFF`). Work is counted, never timed.
use super::count_rank::{Limits, Pages, FILTER_DROVE, LIMITS, OFF, PAGES};
use super::performance_tests::{random_query, random_record};
use super::prepared::{MISSED_HERE, SORTS};
use super::tagged_parity_tests::{exact_and_attribute_settings, groups};
use super::tagged_route::CAPTURE;
use super::tagged_route_tests::{fixture, ids};
use crate::index::settings::IndexSettings;
use crate::index::SearchOptions;
use crate::types::{FieldValue, Filter, SearchResult, TagExecution};
use crate::IndexManager;
use rand::rngs::StdRng;
use rand::SeedableRng;
use serde_json::{json, Value};

/// The search, and the pages its routed executions ranked. Under 50 hits a
/// several-word search runs again on today's path (R7), which answers; the
/// first execution's page is then visible only here.
/// One search; when it found a static order unsorted (it then took the
/// tags and the order is sorted in the background), the same search again
/// once the sorts are done, as a later search would run.
pub(super) fn run(
    manager: &IndexManager,
    query: &str,
    opts: &SearchOptions<'_>,
) -> (SearchResult, Pages) {
    let mut missed = MISSED_HERE.with(std::cell::Cell::get);
    let mut out = run_once(manager, query, opts);
    // Sorts are capped process-wide, so a miss may start none: try again.
    for _ in 0..50 {
        if MISSED_HERE.with(std::cell::Cell::get) == missed {
            break;
        }
        missed = MISSED_HERE.with(std::cell::Cell::get);
        settle();
        // The plans captured are the cold search's (its tags consumed them).
        CAPTURE.with(|capture| capture.borrow_mut().as_mut().map(Vec::clear));
        out = run_once(manager, query, opts);
    }
    out
}

/// Waits for every background static order sort to finish.
pub(super) fn settle() {
    let started = std::time::Instant::now();
    while SORTS.load(std::sync::atomic::Ordering::SeqCst) > 0 {
        assert!(
            started.elapsed().as_secs() < 60,
            "static order sorts never finished"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

pub(super) fn run_once(
    manager: &IndexManager,
    query: &str,
    opts: &SearchOptions<'_>,
) -> (SearchResult, Pages) {
    PAGES.with(|pages| *pages.borrow_mut() = Some(Vec::new()));
    let result = manager.search_with_options("t", query, opts);
    let pages = PAGES.with(|pages| pages.borrow_mut().take()).unwrap();
    (result.unwrap(), pages)
}

/// The same search on #381's path: count, then rank switched off.
pub(super) fn tags_only(
    manager: &IndexManager,
    query: &str,
    opts: &SearchOptions<'_>,
) -> (SearchResult, Pages) {
    OFF.with(|off| off.set(true));
    let out = run(manager, query, opts);
    OFF.with(|off| off.set(false));
    out
}

pub(super) fn with_limits<T>(limits: Limits, run: impl FnOnce() -> T) -> T {
    LIMITS.with(|cell| cell.set(Some(limits)));
    let out = run();
    LIMITS.with(|cell| cell.set(None));
    out
}

/// The first execution: the routed one.
pub(super) fn first(result: &SearchResult) -> TagExecution {
    result
        .tag_report
        .as_ref()
        .and_then(|report| report.executions.first().copied())
        .unwrap_or_default()
}

/// The first execution counted, then ranked every match.
fn answered(result: &SearchResult) -> bool {
    let execution = first(result);
    execution.routed && execution.ranked_all == 1
}

/// Everything a customer reads from the answer: ids in order, nbHits, flags.
pub(super) fn page(result: &SearchResult) -> (Vec<String>, usize, bool, bool, bool) {
    (
        ids(result),
        result.total,
        result.exhaustive_nb_hits,
        result.exhaustive_facet_values,
        result.exhaustive_rules_match,
    )
}

pub(super) fn custom(field: &str) -> IndexSettings {
    IndexSettings {
        searchable_attributes: Some(vec!["title".into(), "description".into()]),
        custom_ranking: Some(vec![format!("desc({field})")]),
        ..Default::default()
    }
}

/// 6,000 appliances: `samsung` and `toaster` each on 1,525 records, both on
/// 25 (every 240th), placed differently so the text criteria separate them.
fn appliance(i: usize) -> Value {
    let (title, description) = match (i % 240, i % 4) {
        (0, _) if i.is_multiple_of(480) => {
            ("samsung toaster".to_string(), format!("two slots {i}"))
        }
        (0, _) => (format!("toaster {i}"), "made by samsung".to_string()),
        (_, 1) => (format!("samsung fridge {i}"), "cold".to_string()),
        (_, 2) => (format!("toaster oven {i}"), "warm".to_string()),
        _ => (format!("kettle {i}"), "boils".to_string()),
    };
    json!({
        "objectID": format!("a{i:05}"),
        "title": title,
        "description": description,
        "sales": (i * 37) % 1000,
    })
}

/// The search's list count per segment at most, from its captured plan:
/// the K of the design's cost (one seek per list and match).
fn lists_per_segment(manager: &IndexManager) -> usize {
    let captured = CAPTURE.with(|capture| capture.borrow_mut().take()).unwrap();
    let (states, _) = captured.first().expect("a routed execution");
    let index = manager.get_or_load("t").unwrap();
    let searcher = index.reader().searcher();
    searcher
        .segment_readers()
        .iter()
        .map(|reader| {
            states
                .iter()
                .map(|state| state.planned_lists(reader).map_or(0, |lists| lists.len()))
                .sum::<usize>()
        })
        .max()
        .unwrap_or(0)
}

/// Red 1: 25 of 6,000 records hold two common words. Under 50 hits the
/// response is R7's second run on today's path, so the routed execution's
/// page is read through the test-only capture (`run`). The search counts,
/// then ranks the 25 with at most 25 x K list seeks and no tag build; its
/// page and nbHits are the tags' own. Text ranks first: the 13 records with
/// `samsung toaster` side by side lead, whatever their sales.
#[tokio::test]
async fn samsung_toaster() {
    let (_t, m) = fixture(custom("sales"), (0..6_000).map(appliance).collect()).await;
    let opts = SearchOptions {
        limit: 30,
        ..Default::default()
    };
    CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
    let (new, pages) = run(&m, "samsung toaster", &opts);
    let lists = lists_per_segment(&m);
    let (old, old_pages) = tags_only(&m, "samsung toaster", &opts);
    assert_eq!(pages[0], old_pages[0], "the routed execution's page");
    assert_eq!(pages[0].1, 25);
    assert_eq!(page(&new), page(&old));
    let adjacent: std::collections::BTreeSet<String> = (0..6_000)
        .step_by(480)
        .map(|i| format!("a{i:05}"))
        .collect();
    assert_eq!(
        pages[0].0[..13]
            .iter()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        adjacent
    );
    let execution = first(&new);
    assert_eq!(
        (execution.counted, execution.ranked_all),
        (1, 1),
        "{execution:?}"
    );
    assert_eq!(
        (execution.builds, execution.dense, execution.sparse),
        (0, 0, 0),
        "no tag built: {execution:?}"
    );
    assert!(lists > 0);
    assert!(
        execution.probe_seeks <= (25 * lists) as u64,
        "{} seeks for 25 matches of {lists} lists",
        execution.probe_seeks
    );
}

/// 6,000 appliances: `samsung` and `kettle` each on 1,560 records, both on
/// 60 (every 100th), half of them side by side in the title.
fn kettle(i: usize) -> Value {
    let (title, description) = match (i % 100, i % 4) {
        (0, _) if i.is_multiple_of(200) => ("samsung kettle".to_string(), format!("steel {i}")),
        (0, _) => (format!("kettle {i}"), "made by samsung".to_string()),
        (_, 1) => (format!("samsung fridge {i}"), "cold".to_string()),
        (_, 2) => (format!("kettle glass {i}"), "warm".to_string()),
        _ => (format!("toaster {i}"), "crisp".to_string()),
    };
    json!({
        "objectID": format!("k{i:05}"),
        "title": title,
        "description": description,
        "sales": (i * 37) % 1000,
    })
}

/// 60 matches of two common words, end to end: 50 hits or more, so there
/// is no second run on today's path (R7) and the response is the routed
/// execution's own page. It was counted and every match ranked (no tag
/// built), and it equals the tags' response.
#[tokio::test]
async fn samsung_kettle_60_answers_from_the_count() {
    let (_t, m) = fixture(custom("sales"), (0..6_000).map(kettle).collect()).await;
    let opts = SearchOptions {
        limit: 20,
        ..Default::default()
    };
    let all = m.tag_budget.ranked_all_searches();
    let new = m.search_with_options("t", "samsung kettle", &opts).unwrap();
    let executions = &new.tag_report.as_ref().expect("routed").executions;
    assert_eq!(executions.len(), 1, "no second run: {executions:?}");
    let execution = executions[0];
    assert_eq!(
        (execution.counted, execution.ranked_all),
        (1, 1),
        "{execution:?}"
    );
    assert_eq!((execution.builds, execution.dense), (0, 0), "{execution:?}");
    assert_eq!(m.tag_budget.ranked_all_searches(), all + 1);
    assert_eq!(new.total, 60);
    let old = tags_only(&m, "samsung kettle", &opts).0;
    assert_eq!(page(&new), page(&old));
    // Text first: the 30 side-by-side titles lead, whatever their sales.
    assert!(ids(&new)
        .iter()
        .all(|id| id[1..].parse::<usize>().unwrap() % 200 == 0));
}

/// 12,000 lighting records: `white`, `table` and `lamp` each on 9,000, all
/// three on 3,000, never side by side, except the zero-sales "White Table
/// Lamp - Linen".
fn lighting(i: usize) -> Value {
    let (title, description) = match i % 4 {
        _ if i == 4_000 => (
            "White Table Lamp - Linen".to_string(),
            "lamp with a white base for any table".to_string(),
        ),
        0 => (
            format!("lighting {i}"),
            "lamp with a white base for any table".to_string(),
        ),
        1 => (format!("white table {i}"), "wood".to_string()),
        2 => (format!("white lamp {i}"), "glass".to_string()),
        _ => (format!("table lamp {i}"), "brass".to_string()),
    };
    json!({
        "objectID": format!("l{i:05}"),
        "title": title,
        "description": description,
        "sales": if i == 4_000 { 0 } else { 1 + (i * 7) % 5_000 },
    })
}

/// Red 2: 3,000 matches of three common words, every match ranked: the
/// zero-sales record holding the words side by side in the title is first
/// (text ranks before custom ranking), as on the tags.
#[tokio::test]
async fn white_table_lamp_3000() {
    let (_t, m) = fixture(custom("sales"), (0..12_000).map(lighting).collect()).await;
    let opts = SearchOptions {
        limit: 20,
        ..Default::default()
    };
    let (new, _) = run(&m, "white table lamp", &opts);
    let (old, _) = tags_only(&m, "white table lamp", &opts);
    assert_eq!(new.total, 3_000);
    assert!(answered(&new), "{:?}", new.tag_report);
    assert_eq!(first(&new).builds, 0);
    assert_eq!(ids(&new)[0], "l04000");
    assert_eq!(page(&new), page(&old));
}

/// Matches that do not fit the work walk (`walk_tests`): no tag is built
/// and nothing falls back. The design's work ranks them all.
#[tokio::test]
async fn matches_over_the_work_walk() {
    let (_t, m) = fixture(custom("sales"), (0..12_000).map(lighting).collect()).await;
    let opts = SearchOptions {
        limit: 20,
        ..Default::default()
    };
    let (old, _) = tags_only(&m, "white table lamp", &opts);
    // 3,000 matches cost over 3,000 x 400 units to rank by probe, and the
    // tags about 1.1M (`TAG_KEY_MILLIUNITS`): 200k fits neither.
    let limits = Limits {
        work: 200_000,
        ..Limits::DESIGN
    };
    // The first such search sorts the static order in the background and
    // takes the tags (`a_cold_order_takes_the_tags_and_sorts_in_the_background`).
    with_limits(limits, || run_once(&m, "white table lamp", &opts));
    settle();
    let (fallbacks, all) = (
        m.tag_budget.count_fallbacks(),
        m.tag_budget.ranked_all_searches(),
    );
    let (new, _) = with_limits(limits, || run_once(&m, "white table lamp", &opts));
    let execution = first(&new);
    assert_eq!((execution.counted, execution.ranked_all), (1, 0));
    assert_eq!(
        execution.stop_top + execution.stop_proved + execution.stop_budget,
        1,
        "{execution:?}"
    );
    assert_eq!(execution.builds, 0, "no tag built: {execution:?}");
    assert_eq!(new.total, old.total);
    assert_eq!(m.tag_budget.count_fallbacks(), fallbacks);
    assert_eq!(m.tag_budget.ranked_all_searches(), all);
    // The design's work ranks them all.
    assert!(answered(&run(&m, "white table lamp", &opts).0));
    assert_eq!(m.tag_budget.ranked_all_searches(), all + 1);
}

/// Red 5: a count that stops on its entry or match cap (both lowered) has
/// not finished: the search falls back to the tags and stays exact.
#[tokio::test]
async fn a_small_stopped_sample_keeps_the_exact_fallback() {
    // Samples large enough for pagination may now estimate. Keep this guard
    // about the remaining exact fallback, with every original page assertion.
    let settings = IndexSettings {
        pagination_limited_to: 4_000,
        ..custom("sales")
    };
    let (_t, m) = fixture(settings, (0..12_000).map(lighting).collect()).await;
    let opts = SearchOptions {
        limit: 20,
        ..Default::default()
    };
    let (old, _) = tags_only(&m, "white table lamp", &opts);
    // At least eight chunks: four spread chunks must still leave an
    // unknown remainder. The old 4096 minimum now covers this fixture fully.
    for limits in [
        Limits {
            entries: 1,
            chunk: 512,
            ..Limits::DESIGN
        },
        Limits {
            matches: 1,
            chunk: 512,
            ..Limits::DESIGN
        },
    ] {
        let fallbacks = m.tag_budget.count_fallbacks();
        let (new, _) = with_limits(limits, || run(&m, "white table lamp", &opts));
        let execution = first(&new);
        assert_eq!(
            (execution.counted, execution.ranked_all),
            (1, 0),
            "{limits:?}"
        );
        assert!(execution.count_entries > 0, "{limits:?}");
        assert_eq!(page(&new), page(&old), "{limits:?}");
        assert_eq!(m.tag_budget.count_fallbacks(), fallbacks + 1, "{limits:?}");
    }
}

/// Settings for one sweep tenant: the parity generator's exact and
/// attribute settings, custom ranking on every third seed, and an
/// `attributeForDistinct` (searched with `distinct: 0`) on odd seeds.
pub(super) fn sweep_settings(seed: u64) -> IndexSettings {
    let base = exact_and_attribute_settings(seed);
    IndexSettings {
        searchable_attributes: base.searchable_attributes.clone().or_else(|| {
            seed.is_multiple_of(2)
                .then(|| vec!["title".into(), "subtitle".into(), "body".into()])
        }),
        custom_ranking: seed.is_multiple_of(3).then(|| vec!["desc(price)".into()]),
        attribute_for_distinct: (seed % 2 == 1).then(|| "tie".into()),
        ..base
    }
}

/// What one sweep compared, every tenant together.
#[derive(Default)]
struct Sweep {
    cases: usize,
    answers: usize,
    filtered: usize,
    typo: usize,
    prefix: usize,
    differ: Vec<String>,
}

impl Sweep {
    /// One search with and without the route: the answers must be equal,
    /// and, when the route ranked, the routed execution's page too (read
    /// through the capture: under 50 hits R7's second run answers).
    fn case(&mut self, m: &IndexManager, key: String, query: &str, opts: &SearchOptions<'_>) {
        let (new, pages) = run(m, query, opts);
        let (old, old_pages) = tags_only(m, query, opts);
        self.cases += 1;
        if page(&new) != page(&old) {
            self.differ
                .push(format!("{key}: {:?} != tags {:?}", page(&new), page(&old)));
        }
        if !answered(&new) {
            return;
        }
        self.answers += 1;
        self.filtered += usize::from(opts.filter.is_some());
        self.typo += usize::from(query.contains('x'));
        self.prefix += usize::from(!query.ends_with(' '));
        if pages.first() != old_pages.first() {
            self.differ.push(format!(
                "{key}: routed page {:?} != tags {:?}",
                pages.first(),
                old_pages.first()
            ));
        }
    }
}

/// Red 3: on #381's parity corpora (the generator's records and queries,
/// at 600 records over three segments with deletions, and the named
/// groups), every routed execution this route answers ranks the tags' ids
/// in the tags' order with the tags' nbHits, and every answer's ids,
/// nbHits and flags are the tags'. Filters, prefix last words, typo words,
/// `distinct: 0`, deleted records and several segments are all answered.
#[tokio::test]
async fn count_then_rank_equals_the_tags() {
    let filter = Filter::Equals {
        field: "tie".into(),
        value: FieldValue::Integer(1),
    };
    let mut sweep = Sweep::default();
    for seed in 0..8u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let records: Vec<Value> = (0..600)
            .map(|i| random_record(&mut rng, &format!("r{i:03}"), seed % 4 == 3))
            .collect();
        let (_t, m) = fixture(sweep_settings(seed), records[..200].to_vec()).await;
        for batch in [&records[200..400], &records[400..]] {
            let docs = batch
                .iter()
                .map(|record| crate::types::Document::from_json(record).unwrap())
                .collect();
            m.add_documents_sync("t", docs).await.unwrap();
        }
        let deleted: Vec<String> = (0..600).step_by(9).map(|i| format!("r{i:03}")).collect();
        m.delete_documents_sync("t", deleted).await.unwrap();
        let segments = m
            .get_or_load("t")
            .unwrap()
            .reader()
            .searcher()
            .segment_readers()
            .len();
        assert!(segments >= 2, "seed {seed}: {segments} segment");
        for _ in 0..40 {
            let query = random_query(&mut rng);
            for (limit, offset) in [(700, 0), (7, 0), (7, 7)] {
                for with_filter in [false, true] {
                    let opts = SearchOptions {
                        limit,
                        offset,
                        filter: with_filter.then_some(&filter),
                        distinct: (seed % 2 == 1).then_some(0),
                        ..Default::default()
                    };
                    let key = format!(
                        "seed={seed} q={query:?} limit={limit} offset={offset} filter={with_filter}"
                    );
                    sweep.case(&m, key, &query, &opts);
                }
            }
        }
    }
    for (name, settings, records, queries) in groups() {
        let (_t, m) = fixture(settings, records).await;
        for query in queries {
            for limit in [23, 7] {
                let opts = SearchOptions {
                    limit,
                    ..Default::default()
                };
                sweep.case(
                    &m,
                    format!("group={name} q={query:?} limit={limit}"),
                    query,
                    &opts,
                );
            }
        }
    }
    let Sweep {
        cases,
        answers,
        filtered,
        typo,
        prefix,
        differ,
    } = sweep;
    println!("{answers} of {cases} answered; filtered {filtered}, typo {typo}, prefix {prefix}");
    assert!(
        differ.is_empty(),
        "{} differ:\n{}",
        differ.len(),
        differ.join("\n")
    );
    assert!(answers * 4 > cases, "{answers} of {cases} answered");
    assert!(filtered > 0 && typo > 0 && prefix > 0);
}

/// A deleted match is neither counted nor ranked, over two segments. 23
/// hits: R7's second run answers, so the routed page is read through the
/// capture.
#[tokio::test]
async fn deleted_matches_leave_the_count_and_the_page() {
    let records: Vec<Value> = (0..6_000).map(appliance).collect();
    let (_t, m) = fixture(custom("sales"), records[..3_000].to_vec()).await;
    let docs = records[3_000..]
        .iter()
        .map(|record| crate::types::Document::from_json(record).unwrap())
        .collect();
    m.add_documents_sync("t", docs).await.unwrap();
    m.delete_documents_sync("t", vec!["a00240".into(), "a04800".into()])
        .await
        .unwrap();
    let opts = SearchOptions {
        limit: 60,
        ..Default::default()
    };
    let (new, pages) = run(&m, "samsung toaster", &opts);
    let (old, old_pages) = tags_only(&m, "samsung toaster", &opts);
    assert!(answered(&new), "{:?}", new.tag_report);
    assert_eq!(pages[0].1, 23);
    assert_eq!(pages[0], old_pages[0]);
    assert_eq!(page(&new), page(&old));
}

/// The records the chunk tests place matches on, with chunks of 700 over
/// 6,000 records (9 chunks, the last of 400): the first record, both sides
/// of the boundaries 699 | 700 and 5,599 | 5,600, the first record of chunk
/// 2, one in the middle chunk (4) and the last record.
pub(super) const PLACED: [usize; 8] = [0, 699, 700, 1_400, 3_150, 5_599, 5_600, 5_999];

/// Chunks of 700 records: one 6,000-record segment counts in 9 chunks.
const NINE_CHUNKS: Limits = Limits {
    chunk: 700,
    ..Limits::DESIGN
};

/// 6,000 records: `samsung` on the even and the placed ones, `toaster` on
/// every third and the placed ones (both: every sixth and the placed, 1,006),
/// `blender` on the placed and every 200th from 7 (all odd: `samsung
/// blender` matches the 8 placed only). `brand` is `zeta` on every 50th,
/// else `acme`; `_tags` is `sale` on every fourth, else `new`.
pub(super) fn chunked(i: usize) -> Value {
    let placed = PLACED.contains(&i);
    let mut words = Vec::new();
    if i.is_multiple_of(2) || placed {
        words.push("samsung");
    }
    if i.is_multiple_of(3) || placed {
        words.push("toaster");
    }
    if placed || i % 200 == 7 {
        words.push("blender");
    }
    json!({
        "objectID": format!("n{i:05}"),
        "title": format!("{} item{i}", words.join(" ")),
        "description": "plain",
        "sales": (i * 37) % 1000,
        "brand": if i.is_multiple_of(50) { "zeta" } else { "acme" },
        "_tags": [if i.is_multiple_of(4) { "sale" } else { "new" }],
    })
}

pub(super) async fn chunked_fixture() -> (tempfile::TempDir, std::sync::Arc<IndexManager>) {
    let settings = IndexSettings {
        attributes_for_faceting: vec!["brand".into()],
        ..custom("sales")
    };
    let (t, m) = fixture(settings, (0..6_000).map(chunked).collect()).await;
    let searcher = m.get_or_load("t").unwrap().reader().searcher();
    let sizes: Vec<u32> = searcher
        .segment_readers()
        .iter()
        .map(|r| r.max_doc())
        .collect();
    assert_eq!(sizes, [6_000], "one segment: record i is doc i");
    (t, m)
}

/// Per segment of the captured routed execution: every planned list (the
/// probe's K), the lists the count reads (matching, not label-only), and
/// the position lists.
pub(super) fn planned(manager: &IndexManager) -> Vec<(u64, u64, u64)> {
    let captured = CAPTURE.with(|capture| capture.borrow_mut().take()).unwrap();
    let (states, _) = captured.first().expect("a routed execution");
    let searcher = manager.get_or_load("t").unwrap().reader().searcher();
    searcher
        .segment_readers()
        .iter()
        .map(|reader| {
            let mut sums = (0, 0, 0);
            for state in states {
                let lists = state.planned_lists(reader).unwrap_or_default();
                sums.0 += lists.len() as u64;
                sums.1 += lists.iter().filter(|list| !list.3).count() as u64;
                sums.2 += state.positions(reader).unwrap().len() as u64;
            }
            sums
        })
        .collect()
}

/// The search counted in nine chunks, with its plan captured: the result,
/// its routed pages, and the plan's lists per segment.
fn counted_in_nine(
    m: &IndexManager,
    query: &str,
    opts: &SearchOptions<'_>,
) -> (SearchResult, Pages, Vec<(u64, u64, u64)>) {
    CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
    let (result, pages) = with_limits(NINE_CHUNKS, || run(m, query, opts));
    (result, pages, planned(m))
}

/// Red: over a segment of 9 chunks the count reads each chunk in record
/// order, so every list cursor is opened at most once and every filter
/// scorer once (a reopened list walks its skip list again; a rebuilt range
/// rescans its column from record 0). With and without a range filter, and
/// with the filter driving the count. Matches in the first, a middle and
/// the last chunk and on both sides of chunk boundaries are all counted
/// and ranked as the tags rank them.
#[tokio::test]
async fn record_order_opens_each_list_and_filter_once() {
    let (_t, m) = chunked_fixture().await;
    // Leaves out sales 999 (records 27, 1,027, ...: none matches), so the
    // range stays a column scan; a range over the whole column is not one.
    let range = Filter::Range {
        field: "sales".into(),
        min: 0.0,
        max: 998.0,
    };
    for (query, filter, hits) in [
        ("samsung toaster", None, 1_006),
        ("samsung toaster", Some(&range), 1_006),
        ("samsung blender", None, 8),
        ("samsung blender", Some(&range), 8),
    ] {
        let opts = SearchOptions {
            limit: 30,
            filter,
            ..Default::default()
        };
        let drove = FILTER_DROVE.with(std::cell::Cell::get);
        let (new, pages, plan) = counted_in_nine(&m, query, &opts);
        let drove = FILTER_DROVE.with(std::cell::Cell::get) - drove;
        let (old, old_pages) = tags_only(&m, query, &opts);
        let case = format!("{query} filter={}", filter.is_some());
        let execution = first(&new);
        assert_eq!(execution.ranked_all, 1, "{case}: {execution:?}");
        assert_eq!((pages[0].1, old_pages[0].1), (hits, hits), "{case}");
        assert_eq!(pages[0], old_pages[0], "{case}");
        assert_eq!(page(&new), page(&old), "{case}");
        let lists: u64 = plan.iter().map(|segment| segment.1).sum();
        let filters = u64::from(filter.is_some()) * plan.len() as u64;
        // T marking reads a subset of the lists again, once, on its own
        // cursors: at most twice the lists.
        assert!(
            execution.count_opens <= 2 * lists + filters,
            "{case}: {} opens of {lists} lists and {filters} filter scorers",
            execution.count_opens
        );
        if query == "samsung blender" {
            let placed: Vec<String> = PLACED.iter().map(|i| format!("n{i:05}")).collect();
            let mut found = pages[0].0.clone();
            found.sort();
            assert_eq!(found, placed, "{case}");
        }
        if query == "samsung toaster" && filter.is_some() {
            assert_eq!(drove, 9, "{case}: the range drives every chunk");
        }
    }
}

/// The two ways a later word tests a chunk's candidates both match the
/// tags: `samsung blender` (38 `blender` records drive, about four a
/// chunk) seeks each candidate in `samsung`'s lists; `samsung toaster`
/// (thousands of candidates) decodes `samsung`'s lists over the chunk.
#[tokio::test]
async fn seek_and_decode_branches_match_the_tags() {
    let (_t, m) = chunked_fixture().await;
    let opts = SearchOptions {
        limit: 30,
        ..Default::default()
    };
    for (query, seeks) in [("samsung blender", true), ("samsung toaster", false)] {
        let (new, pages, _) = counted_in_nine(&m, query, &opts);
        let (old, old_pages) = tags_only(&m, query, &opts);
        let execution = first(&new);
        assert_eq!(execution.ranked_all, 1, "{query}: {execution:?}");
        assert_eq!(
            execution.count_seek_tests > 0,
            seeks,
            "{query}: {execution:?}"
        );
        assert_eq!(pages[0], old_pages[0], "{query}");
        assert_eq!(page(&new), page(&old), "{query}");
    }
}

/// Filters of every kind as a count clause: each search is counted and
/// every match ranked, with the tags' routed page and nbHits. A filter
/// whose size hint is below the words' entries drives the count (a range
/// hints a tenth of the records); the negation is tested by seeking each
/// candidate.
#[tokio::test]
async fn filters_as_count_clauses_match_the_tags() {
    let (_t, m) = chunked_fixture().await;
    let text = |field: &str, value: &str| Filter::Equals {
        field: field.into(),
        value: FieldValue::Text(value.into()),
    };
    let cases = [
        ("facet string", text("brand", "zeta"), true),
        (
            "negation",
            Filter::Not(Box::new(text("brand", "zeta"))),
            false,
        ),
        (
            "or group",
            Filter::Or(vec![text("brand", "zeta"), text("_tags", "sale")]),
            true,
        ),
        ("_tags", text("_tags", "sale"), true),
        (
            "numeric range",
            Filter::Range {
                field: "sales".into(),
                min: 100.0,
                max: 900.0,
            },
            true,
        ),
    ];
    let mut drove = Vec::new();
    for (name, filter, _) in &cases {
        let opts = SearchOptions {
            limit: 20,
            filter: Some(filter),
            ..Default::default()
        };
        let before = FILTER_DROVE.with(std::cell::Cell::get);
        let (new, pages, _) = counted_in_nine(&m, "samsung toaster", &opts);
        drove.push(FILTER_DROVE.with(std::cell::Cell::get) > before);
        let (old, old_pages) = tags_only(&m, "samsung toaster", &opts);
        let execution = first(&new);
        assert_eq!(execution.ranked_all, 1, "{name}: {execution:?}");
        assert!(pages[0].1 > 0, "{name}");
        assert_eq!(pages[0], old_pages[0], "{name}");
        assert_eq!(page(&new), page(&old), "{name}");
    }
    let expected: Vec<bool> = cases.iter().map(|case| case.2).collect();
    assert_eq!(drove, expected, "which filters drove the count");
}

/// Red: the work of ranking every match includes the probe's list opens,
/// K per segment with matches at 130 units each, beside each match's cost
/// (K seeks, the position lists, the key). A work limit that covers the
/// matches but not the opens falls back; one more open's worth answers.
#[tokio::test]
async fn the_probes_list_opens_count_in_the_work() {
    let (_t, m) = chunked_fixture().await;
    let opts = SearchOptions {
        limit: 20,
        ..Default::default()
    };
    CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
    let (new, _) = run(&m, "samsung toaster", &opts);
    assert!(answered(&new));
    let [(k, _, positions)] = planned(&m)[..] else {
        panic!("one segment")
    };
    let matches = 1_006;
    let per_match = matches * (k * 130 + positions * 21 + 400);
    for (work, ranked_all) in [(per_match + k * 130 - 1, 0), (per_match + k * 130, 1)] {
        let limits = Limits {
            work,
            ..Limits::DESIGN
        };
        let (result, _) = with_limits(limits, || run(&m, "samsung toaster", &opts));
        assert_eq!(first(&result).ranked_all, ranked_all, "work {work}, K {k}");
        assert_eq!(result.total, 1_006);
    }
}

/// One record of the measurement catalog (`count_then_rank_rows`). With
/// `n` records: `samsung` on 2%, `toaster` on 1%, both on `n / 24,000`
/// (25 at 600k); `white`, `table`, `lamp` on 2.5% each and all three,
/// apart, on 0.5% (3,000 at 600k), with the zero-sales record 9 holding
/// them side by side; `reading` on half, `shade` on two thirds; `blender`
/// on 1%, with `samsung` on record 101 only; `kettle` on 1%, with `samsung`
/// on `n / 10,000` (60 at 600k). `ivory`, `desk`, `light` on 2.5% each and
/// all three, apart, on 1 in 75 (8,000 at 600k), with the zero-sales
/// record 10 holding them side by side and every 7,500th apart in the
/// title (T); 15 typo neighbours of them on 0.1% each, as a large catalog
/// has, so the three plan enough lists that 8,000 matches exceed W.
pub(super) fn catalog(i: usize) -> Value {
    let mut words: Vec<&str> = Vec::new();
    let mut description = "model".to_string();
    if i % 50 == 1 {
        words.push("samsung");
    }
    if i % 100 == 2 {
        words.push("toaster");
    }
    if i % 24_000 == 5 {
        words.extend(["samsung", "deluxe", "toaster"]);
    }
    match i % 40 {
        3 => words.push("white"),
        4 => words.push("table"),
        5 => words.push("lamp"),
        _ => {}
    }
    if i % 200 == 9 {
        description = "lamp with a white base for any table".into();
    }
    if i == 9 {
        words.extend(["white", "table", "lamp"]);
    }
    match i % 40 {
        6 => words.push("ivory"),
        7 => words.push("desk"),
        8 => words.push("light"),
        _ => {}
    }
    if i % 75 == 10 {
        description = "light with an ivory base for any desk".into();
    }
    if i == 10 {
        words.extend(["ivory", "desk", "light"]);
    } else if i % 7_500 == 10 {
        words.extend(["ivory", "with", "desk", "and", "light"]);
    }
    const NEIGHBOURS: [&str; 15] = [
        "ivorx", "ivary", "ivoru", "dusk", "disk", "deck", "desc", "night", "fight", "might",
        "sight", "tight", "ivori", "dask", "liht",
    ];
    if (20..35).contains(&(i % 1_000)) {
        words.push(NEIGHBOURS[i % 1_000 - 20]);
    }
    if i % 2 == 1 {
        words.push("reading");
    }
    if !i.is_multiple_of(3) {
        words.push("shade");
    }
    if i % 100 == 60 || i == 101 {
        words.push("blender");
    }
    if i % 100 == 70 {
        words.push("kettle");
    }
    if i % 10_000 == 11 {
        words.extend(["samsung", "kettle"]);
    }
    let mut title = words.join(" ");
    title.push_str(&format!(" item{i}"));
    json!({
        "objectID": format!("c{i:07}"),
        "title": title,
        "description": description,
        "sales": if i == 9 || i == 10 { 0 } else { 1 + (i * 7_919) % 100_000 },
    })
}

/// Numbers for the pull request, not a gate. Release build:
/// `FLAPJACK_COUNT_RANK_DIR=<empty folder> FLAPJACK_COUNT_RANK_RECORDS=600000
/// cargo test --release -p flapjack --lib count_then_rank_rows -- --ignored
/// --nocapture`. The catalog is built once into the folder; "tags" is the
/// same search with count, then rank off (#381's path).
#[test]
#[ignore = "measurement; needs FLAPJACK_COUNT_RANK_DIR and --release"]
fn count_then_rank_rows() {
    let dir = std::path::PathBuf::from(std::env::var("FLAPJACK_COUNT_RANK_DIR").unwrap());
    let records: usize = std::env::var("FLAPJACK_COUNT_RANK_RECORDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(600_000);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _enter = runtime.enter();
    let m = IndexManager::new(&dir);
    if !dir.join("t").exists() {
        m.create_tenant("t").unwrap();
        custom("sales").save(dir.join("t/settings.json")).unwrap();
        m.invalidate_settings_cache("t");
        for start in (0..records).step_by(75_000) {
            let docs = (start..(start + 75_000).min(records))
                .map(|i| crate::types::Document::from_json(&catalog(i)).unwrap())
                .collect();
            runtime.block_on(m.add_documents_sync("t", docs)).unwrap();
        }
    }
    let index = m.get_or_load("t").unwrap();
    let searcher = index.reader().searcher();
    let load = || {
        std::process::Command::new("sysctl")
            .args(["-n", "vm.loadavg"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    };
    println!(
        "records {}, segments {}, load {}",
        searcher.num_docs(),
        searcher.segment_readers().len(),
        load()
    );
    let opts = SearchOptions {
        limit: 20,
        ..Default::default()
    };
    // Wait for the rank arrays (R29 sends a search to today's path until then).
    let started = std::time::Instant::now();
    while !first(&run(&m, "white table lamp", &opts).0).routed {
        assert!(started.elapsed().as_secs() < 300, "never routed");
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    // A walk-shaped search forced to walk: its first call meets the static
    // order unsorted (the tags answer and it is sorted in the background),
    // then warm calls stop on the walk's budget.
    super::count_rank::WALK.with(|walk| walk.set(true));
    let started = std::time::Instant::now();
    let (cold, _) = run_once(&m, "ivory desk light", &opts);
    let cold_ms = started.elapsed().as_secs_f64() * 1e3;
    let cold_stop = (first(&cold).stop_budget, first(&cold).counted);
    settle();
    let mut warm: Vec<f64> = (0..21)
        .map(|_| {
            let started = std::time::Instant::now();
            run_once(&m, "ivory desk light", &opts);
            started.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    warm.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let walked = first(&run_once(&m, "ivory desk light", &opts).0);
    super::count_rank::WALK.with(|walk| walk.set(false));
    println!(
        "forced walk of ivory desk light: cold first call {cold_ms:.2} ms (budget stop, counted: {cold_stop:?}), warm p50 {:.2} ms (budget {}, {} walked, {} rounds)",
        warm[warm.len() / 2],
        walked.stop_budget,
        walked.walked,
        walked.walk_rounds
    );
    println!("| Query | Path | hits | routed page hits | answered by | count entries | tag entries, key units | alone p50 ms | alone p90 ms |");
    println!("|---|---|---:|---:|---|---:|---:|---:|---:|");
    for query in [
        "samsung toaster",
        "samsung kettle",
        "white table lamp",
        "ivory desk light",
        "samsung blender",
        "reading lamp",
        "reading shade",
        "white lamp",
        "desk light",
        "reading table",
        "lamp shade",
    ] {
        for off in [false, true] {
            let once = || {
                if off {
                    tags_only(&m, query, &opts)
                } else {
                    run(&m, query, &opts)
                }
            };
            let (result, pages) = once();
            let [tag_entries, keys] = super::count_rank::TAG_PARTS.with(std::cell::Cell::get);
            let execution = first(&result);
            let mut alone: Vec<f64> = (0..40)
                .map(|_| {
                    let started = std::time::Instant::now();
                    once();
                    started.elapsed().as_secs_f64() * 1e3
                })
                .collect();
            alone.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let walk = format!(
                " ({} walked, {} rounds)",
                execution.walked, execution.walk_rounds
            );
            let answered_by = match (
                execution.counted,
                execution.ranked_all,
                execution.stop_top,
                execution.stop_proved,
                execution.stop_budget,
            ) {
                (_, 1, ..) => "count, rank all".to_string(),
                (_, _, 1, ..) => format!("top{walk}"),
                (_, _, _, 1, _) => format!("proved{walk}"),
                (_, _, _, _, 1) => format!("budget{walk}"),
                (1, ..) => "count, then tags".to_string(),
                _ => "tags".to_string(),
            };
            // The parts of one more search, median of 21.
            let mut parts: Vec<Vec<(&str, f64)>> = (0..21)
                .map(|_| {
                    super::tagged_route::TIMES.with(|t| *t.borrow_mut() = Some(Vec::new()));
                    once();
                    super::tagged_route::TIMES
                        .with(|t| t.borrow_mut().take())
                        .unwrap()
                })
                .collect();
            let names: Vec<&str> = parts[0].iter().map(|(name, _)| *name).collect();
            let medians: Vec<String> = (0..names.len())
                .map(|at| {
                    let mut times: Vec<f64> = parts.iter_mut().map(|p| p[at].1).collect();
                    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
                    format!("{} {:.2}", names[at], times[times.len() / 2])
                })
                .collect();
            println!(
                "parts of {query} ({}): {}",
                if off { "tags" } else { "count" },
                medians.join(", ")
            );
            println!(
                "| {query} | {} | {} | {} | {answered_by} | {} | {tag_entries} {keys} | {:.2} | {:.2} |",
                if off {
                    "tags (#381)"
                } else {
                    "count, then rank"
                },
                result.total,
                pages.first().map_or(0, |page| page.1),
                execution.count_entries,
                alone[alone.len() / 2],
                alone[alone.len() * 9 / 10],
            );
        }
    }
    println!("load at end {}", load());
    // A loop for a sampling profiler: FLAPJACK_COUNT_RANK_PROFILE=<query>.
    if let Ok(query) = std::env::var("FLAPJACK_COUNT_RANK_PROFILE") {
        println!("profiling {query:?} in pid {}", std::process::id());
        let started = std::time::Instant::now();
        let mut n = 0;
        while started.elapsed().as_secs() < 20 {
            run(&m, &query, &opts);
            n += 1;
        }
        println!("{n} searches in 20 s: {:.3} ms each", 20_000.0 / n as f64);
    }
}

mod estimate;
