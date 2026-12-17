//! Top bucket, then walk: searches whose count finished with more matches
//! than the work W ranks. The tags' path (`count_rank::OFF`) ranks every
//! match exactly and is the reference. Work is counted, never timed.
use super::count_rank::{Limits, NO_TOP, WALK};
use super::count_rank_tests::{
    catalog, chunked_fixture, custom, first, planned, run, run_once, settle, sweep_settings,
    tags_only, with_limits,
};
use super::performance_tests::{random_query, random_record};
use super::prepared::SORTED_HERE;
use super::tagged_route::CAPTURE;
use super::tagged_route_tests::{fixture, ids};
use super::walk::{Part, Walked, MUTANT, WALKED};
use crate::index::settings::IndexSettings;
use crate::index::SearchOptions;
use crate::types::{Filter, TagExecution};
use crate::IndexManager;
use rand::rngs::StdRng;
use rand::SeedableRng;
use serde_json::{json, Value};

/// How the routed execution was answered.
fn stop(execution: &TagExecution) -> &'static str {
    match (
        execution.ranked_all,
        execution.stop_top,
        execution.stop_proved,
        execution.stop_budget,
    ) {
        (1, 0, 0, 0) => "all",
        (0, 1, 0, 0) => "top",
        (0, 0, 1, 0) => "proved",
        (0, 0, 0, 1) => "budget",
        _ => "tags",
    }
}

fn walked() -> Vec<Walked> {
    WALKED.with(|walked| walked.borrow().clone())
}

/// Searches in `run` walk whenever their count finished over the work,
/// whatever the tags would cost: these tests are about the walk itself.
fn walking<T>(run: impl FnOnce() -> T) -> T {
    WALK.with(|walk| walk.set(true));
    let out = run();
    WALK.with(|walk| walk.set(false));
    out
}

fn lamp_settings() -> IndexSettings {
    IndexSettings {
        searchable_attributes: Some(
            ["title", "subtitle", "description", "category", "notes"]
                .map(String::from)
                .to_vec(),
        ),
        ..custom("sales")
    }
}

/// 24,000 lighting records over five searchable attributes. Every third
/// holds `white`, `table` and `lamp` (8,000), spread over the attributes;
/// with the others' words every word has a list on most attributes, so
/// 8,000 matches do not fit W. Every
/// 90th holds all three in the title, apart (T, 267 records), and record
/// 9,000 is the zero-sales "White Table Lamp - Linen". The others hold two
/// of the words.
fn lamp(i: usize) -> Value {
    let mut record = json!({
        "objectID": format!("w{i:05}"),
        "title": format!("item {i}"),
        "sales": if i == 9_000 { 0 } else { 1 + (i * 7_919) % 100_000 },
    });
    let fields: Vec<(&str, String)> = match (i % 3, (i / 3) % 5) {
        (0, _) if i == 9_000 => vec![("title", "White Table Lamp - Linen".into())],
        (0, _) if i.is_multiple_of(90) => vec![("title", format!("white {i} table {i} lamp"))],
        (0, 0) => vec![
            ("title", format!("white {i}")),
            ("subtitle", "table".into()),
            ("description", "lamp".into()),
        ],
        (0, 1) => vec![("category", "white".into()), ("notes", "table lamp".into())],
        (0, 2) => vec![("description", "lamp with a white base for any table".into())],
        (0, 3) => vec![
            ("notes", "white".into()),
            ("title", format!("table {i}")),
            ("category", "lamp".into()),
        ],
        (0, _) => vec![
            ("title", format!("lamp {i}")),
            ("description", "white table".into()),
        ],
        (1, _) => vec![
            ("title", format!("white table {i}")),
            ("subtitle", "plain white".into()),
            ("category", "table".into()),
        ],
        _ => vec![
            ("description", format!("table lamp {i}")),
            ("subtitle", "lamp shade".into()),
            ("category", "lamp".into()),
        ],
    };
    for (field, text) in fields {
        record[field] = json!(text);
    }
    record
}

async fn lamp_fixture() -> (tempfile::TempDir, std::sync::Arc<IndexManager>) {
    fixture(lamp_settings(), (0..24_000).map(lamp).collect()).await
}

/// Red (a): 8,000 matches of three common words over enough lists that
/// they do not fit W. T (the words in the title) is ranked first, so the
/// zero-sales "White Table Lamp - Linen", last by custom ranking, is first,
/// as on the tags; nbHits is exact and no tag is built.
#[tokio::test]
async fn white_table_lamp_8000_ranks_the_top_bucket_first() {
    let (_t, m) = lamp_fixture().await;
    let opts = SearchOptions {
        limit: 20,
        ..Default::default()
    };
    CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
    let (new, _) = walking(|| run(&m, "white table lamp", &opts));
    let plan = planned(&m);
    let (old, _) = tags_only(&m, "white table lamp", &opts);
    let execution = first(&new);
    assert!(
        ["top", "proved", "budget"].contains(&stop(&execution)),
        "{execution:?}"
    );
    // c_m at K lists: 8,000 of them exceed W = 20M units.
    let cost = |(k, _, positions): &(u64, u64, u64)| k * 130 + positions * 21 + 400;
    assert!(
        plan.iter()
            .all(|segment| 8_000 * cost(segment) > 20_000_000),
        "{plan:?}"
    );
    assert_eq!(
        (execution.counted, execution.builds),
        (1, 0),
        "{execution:?}"
    );
    assert_eq!((new.total, old.total), (8_000, 8_000));
    assert_eq!(ids(&new)[0], "w09000");
    assert_eq!(ids(&old)[0], "w09000");
    let top: u64 = walked().iter().map(|segment| segment.top).sum();
    assert_eq!(top, 267, "T ranked first: {:?}", walked());
}

/// What one walk sweep compared.
#[derive(Default, Debug)]
struct Sweep {
    walks: usize,
    proved: usize,
    budget: usize,
    differ: Vec<String>,
}

/// The sweep's settings with the static half varied by seed: descending,
/// ascending (`rank`, 1,000 values), two static parts, and a sort-by
/// attribute ahead of the text criteria (with a custom ranking after them).
fn walk_settings(seed: u64) -> IndexSettings {
    let names = |names: &[&str]| {
        names
            .iter()
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
    };
    let (custom_ranking, ranking) = match seed % 4 {
        0 => (names(&["desc(price)"]), None),
        1 => (names(&["asc(rank)"]), None),
        2 => (names(&["desc(price)", "asc(tie)"]), None),
        _ => (
            names(&["desc(price)"]),
            Some(names(&[
                "asc(rank)",
                "typo",
                "geo",
                "words",
                "filters",
                "proximity",
                "attribute",
                "exact",
                "custom",
            ])),
        ),
    };
    IndexSettings {
        custom_ranking: Some(custom_ranking),
        ranking,
        ..sweep_settings(seed)
    }
}

const MUTANTS: [Option<Part>; 7] = [
    None,
    Some(Part::Typo),
    Some(Part::Proximity),
    Some(Part::Attribute),
    Some(Part::Exact),
    Some(Part::ExactAtAnyTypo),
    Some(Part::Static),
];

/// One search at W 20k, 200k and 2M, walked under each mutant: proved pages
/// that differ from the tags' page are noted in that mutant's sweep.
fn compare(m: &IndexManager, query: &str, opts: &SearchOptions<'_>, sweeps: &mut [Sweep]) {
    let (_, old) = tags_only(m, query, opts);
    for work in [20_000, 200_000, 2_000_000] {
        let limits = Limits {
            work,
            ..Limits::DESIGN
        };
        for (sweep, mutant) in sweeps.iter_mut().zip(MUTANTS) {
            MUTANT.with(|cell| cell.set(mutant));
            let (new, pages) = walking(|| with_limits(limits, || run(m, query, opts)));
            MUTANT.with(|cell| cell.set(None));
            let how = stop(&first(&new));
            sweep.walks += usize::from(how != "all" && how != "tags");
            sweep.budget += usize::from(how == "budget");
            if how == "top" || how == "proved" {
                sweep.proved += 1;
                if pages.first() != old.first() {
                    sweep.differ.push(format!(
                        "q={query:?} window={} work={work}: {:?} != tags {:?}",
                        opts.limit + opts.offset,
                        pages.first(),
                        old.first()
                    ));
                }
            }
        }
    }
}

/// Red (b): on #381's parity corpora (8 seeds × 40 generator queries at
/// 600 records over 3 segments, every 9th deleted, windows 3, 7, 14 and
/// 20; static parts as `walk_settings`) with W lowered so that most
/// searches walk, every proved page equals the tags' page. Each mutant that
/// makes one part of the floor tighter than true proves some page wrongly:
/// a text part at its worst, the exact floor without `typo == 0`, the first
/// static part's value dropped. A last corpus (`typo_corpus`)
/// holds the shape where only the typo-0 condition keeps the exact floor
/// sound.
#[tokio::test]
async fn walk_equals_the_tags_when_proved() {
    let mut sweeps: Vec<Sweep> = MUTANTS.iter().map(|_| Sweep::default()).collect();
    for seed in 0..8u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let records: Vec<Value> = (0..600)
            .map(|i| {
                let mut record = random_record(&mut rng, &format!("r{i:03}"), seed % 4 == 3);
                record["rank"] = json!((i * 7_919) % 1_000);
                record
            })
            .collect();
        let (_t, m) = fixture(walk_settings(seed), records[..200].to_vec()).await;
        for batch in [&records[200..400], &records[400..]] {
            let docs = batch
                .iter()
                .map(|record| crate::types::Document::from_json(record).unwrap())
                .collect();
            m.add_documents_sync("t", docs).await.unwrap();
        }
        let deleted: Vec<String> = (0..600).step_by(9).map(|i| format!("r{i:03}")).collect();
        m.delete_documents_sync("t", deleted).await.unwrap();
        for _ in 0..40 {
            let query = random_query(&mut rng);
            for (limit, offset) in [(3, 0), (7, 0), (7, 7), (20, 0)] {
                let opts = SearchOptions {
                    limit,
                    offset,
                    distinct: (seed % 2 == 1).then_some(0),
                    ..Default::default()
                };
                compare(&m, &query, &opts, &mut sweeps);
            }
        }
    }
    let (_t, m) = fixture(custom("sales"), (0..400).map(typo_corpus).collect()).await;
    for limit in [3, 7, 20] {
        let opts = SearchOptions {
            limit,
            ..Default::default()
        };
        compare(&m, "cobalx harb", &opts, &mut sweeps);
    }
    for (sweep, mutant) in sweeps.iter().zip(MUTANTS) {
        println!(
            "{mutant:?}: {} walks, {} proved, {} budget, {} proved wrongly",
            sweep.walks,
            sweep.proved,
            sweep.budget,
            sweep.differ.len()
        );
    }
    let exact = &sweeps[0];
    assert!(
        exact.differ.is_empty(),
        "{} differ:\n{}",
        exact.differ.len(),
        exact.differ.join("\n")
    );
    assert!(exact.proved >= 20, "{exact:?}");
    for (sweep, mutant) in sweeps.iter().zip(MUTANTS).skip(1) {
        assert!(!sweep.differ.is_empty(), "mutant {mutant:?} was not caught");
    }
}

/// For `cobalx harb`: the first word matches only at typo 1 (`cobalt`), so
/// every match has typo 1. `cobalt harbor` (high sales) completes the last
/// word as a prefix at typo 0 without being that word: inexact.
/// `cobalt hard` (the last 10 by sales) matches it only at typo 1, so it is
/// not inexact and ranks above them all. The walk meets them last.
fn typo_corpus(i: usize) -> Value {
    json!({
        "objectID": format!("x{i:03}"),
        "title": if i % 40 == 7 { "cobalt hard" } else { "cobalt harbor" },
        "sales": if i % 40 == 7 { i } else { 1_000 + i },
    })
}

/// Red (c): a budget stop ranks one fixed set (T and P_s walked records
/// per segment, independent of the window), so the pages of windows 20, 40
/// and 60 are prefixes of one order: three pages of 20 are disjoint and
/// together the first 60. That order is the full key's (text first, custom
/// ranking for ties): the ids keep the tags' relative order.
#[tokio::test]
async fn budget_pages_are_prefixes_of_one_order() {
    let (_t, m) = lamp_fixture().await;
    let search = |offset, limit| {
        let opts = SearchOptions {
            limit,
            offset,
            ..Default::default()
        };
        let (result, _) = walking(|| run(&m, "white table lamp", &opts));
        assert_eq!(stop(&first(&result)), "budget", "{:?}", first(&result));
        ids(&result)
    };
    let pages: Vec<String> = [0, 20, 40]
        .into_iter()
        .flat_map(|offset| search(offset, 20))
        .collect();
    let whole = search(0, 60);
    assert_eq!(pages, whole);
    let opts = SearchOptions {
        limit: 1_000,
        ..Default::default()
    };
    let exact = ids(&tags_only(&m, "white table lamp", &opts).0);
    let at: Vec<usize> = whole
        .iter()
        .map(|id| {
            exact
                .iter()
                .position(|e| e == id)
                .expect("in the tags' top 1,000")
        })
        .collect();
    assert!(at.windows(2).all(|pair| pair[0] < pair[1]), "{at:?}");
}

/// Red (d): with W so small that P_s walks fewer matches than the window,
/// the budget stop still returns min(window, matches): it walks past P_s
/// until the page is full.
#[tokio::test]
async fn a_budget_stop_still_fills_the_page() {
    let (_t, m) = chunked_fixture().await;
    let opts = SearchOptions {
        limit: 100,
        ..Default::default()
    };
    let limits = Limits {
        work: 20_000,
        ..Limits::DESIGN
    };
    super::walk::RANKER_OPENS.with(|n| n.set(0));
    let (new, _) = walking(|| with_limits(limits, || run(&m, "samsung toaster", &opts)));
    assert_eq!(stop(&first(&new)), "budget", "{:?}", first(&new));
    assert_eq!((ids(&new).len(), new.total), (100, 1_006));
    let [segment] = walked()[..] else {
        panic!("one segment")
    };
    assert!(segment.walked > segment.budget, "{segment:?}");
    assert_eq!(segment.ranked, 100, "{segment:?}");
    assert_eq!(
        super::walk::RANKER_OPENS.with(std::cell::Cell::get),
        1,
        "page fill must retain the full probe opened before the budget stop"
    );
}

/// Red (e): the count opens every list cursor and filter scorer at most
/// once (T marking reads its own cursors over the same chunks), and the
/// walk tests membership with M bits only: its probes seek at most K lists
/// per ranked record, though it walks many more records than it ranks.
#[tokio::test]
async fn the_walk_reads_membership_from_the_count() {
    let (_t, m) = chunked_fixture().await;
    let range = Filter::Range {
        field: "sales".into(),
        min: 0.0,
        max: 998.0,
    };
    let opts = SearchOptions {
        limit: 20,
        filter: Some(&range),
        ..Default::default()
    };
    let limits = Limits {
        work: 200_000,
        chunk: 700,
        ..Limits::DESIGN
    };
    CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
    let (new, _) = walking(|| with_limits(limits, || run(&m, "samsung toaster", &opts)));
    let [(k, lists, _)] = planned(&m)[..] else {
        panic!("one segment")
    };
    let execution = first(&new);
    assert!(
        ["top", "proved", "budget"].contains(&stop(&execution)),
        "{execution:?}"
    );
    assert!(execution.count_opens <= 2 * lists + 1, "{execution:?}");
    let [segment] = walked()[..] else {
        panic!("one segment")
    };
    let ranked = segment.ranked + segment.top;
    assert!(segment.walked > 2 * segment.ranked, "{segment:?}");
    assert_eq!(execution.walked, segment.walked);
    assert!(
        execution.probe_seeks <= k * ranked,
        "{execution:?} {segment:?}"
    );
}

/// Red (f): every segment walks at most P_s records, and P_s is the same
/// for 20 and 200 hits per page.
#[tokio::test]
async fn the_walk_budget_ignores_the_window() {
    let (_t, m) = chunked_fixture().await;
    let limits = Limits {
        work: 600_000,
        ..Limits::DESIGN
    };
    let budgets: Vec<Vec<u64>> = [20, 200]
        .into_iter()
        .map(|limit| {
            let opts = SearchOptions {
                limit,
                ..Default::default()
            };
            let (new, _) = walking(|| with_limits(limits, || run(&m, "samsung toaster", &opts)));
            assert!(
                ["top", "proved", "budget"].contains(&stop(&first(&new))),
                "{:?}",
                first(&new)
            );
            assert_eq!(ids(&new).len(), limit);
            let segments = walked();
            assert!(
                segments.iter().all(|s| s.walked <= s.budget),
                "{segments:?}"
            );
            segments.iter().map(|s| s.budget).collect()
        })
        .collect();
    assert!(budgets[0].iter().all(|&budget| budget > 0), "{budgets:?}");
    assert_eq!(budgets[0], budgets[1]);
}

/// Red: a walk-shaped search whose segment has no sorted static order
/// answers by the tags (exactly) and sorts nothing on its own thread; the
/// order is sorted in the background, and the next search walks.
#[tokio::test]
async fn an_unconfigured_order_takes_the_tags_and_sorts_in_the_background() {
    let (_t, m) = chunked_fixture().await;
    // The primary's configured desc(sales) order is now prepared with its
    // arrays. A request override still has to exercise the lazy-order path.
    let settings = IndexSettings {
        custom_ranking: Some(vec!["asc(sales)".into()]),
        ..custom("sales")
    };
    let opts = SearchOptions {
        settings_override: Some(&settings),
        limit: 20,
        ..Default::default()
    };
    let limits = Limits {
        work: 200_000,
        ..Limits::DESIGN
    };
    let search = || walking(|| with_limits(limits, || run_once(&m, "samsung toaster", &opts)));
    let sorted = SORTED_HERE.with(std::cell::Cell::get);
    let (cold, _) = search();
    let execution = first(&cold);
    assert_eq!(
        (stop(&execution), execution.counted),
        ("tags", 1),
        "{execution:?}"
    );
    assert_eq!(
        SORTED_HERE.with(std::cell::Cell::get),
        sorted,
        "sorted on the search thread"
    );
    assert_eq!(ids(&cold), ids(&tags_only(&m, "samsung toaster", &opts).0));
    settle();
    // `run` again after a miss: sorts are capped process-wide.
    let (warm, _) = walking(|| with_limits(limits, || run(&m, "samsung toaster", &opts)));
    assert!(
        ["top", "proved", "budget"].contains(&stop(&first(&warm))),
        "{:?}",
        first(&warm)
    );
    assert_eq!(
        SORTED_HERE.with(std::cell::Cell::get),
        sorted,
        "sorted on the search thread"
    );
}

/// Red: T marking has its own entries and cap, so a count whose own
/// entries end just under the entry cap still finishes, with T marked and
/// ranked first.
#[tokio::test]
async fn t_marking_never_stops_a_count() {
    let (_t, m) = lamp_fixture().await;
    let opts = SearchOptions {
        limit: 20,
        ..Default::default()
    };
    let limits = Limits {
        chunk: 700,
        ..Limits::DESIGN
    };
    let search = |limits| walking(|| with_limits(limits, || run(&m, "white table lamp", &opts)));
    NO_TOP.with(|off| off.set(true));
    let (plain, _) = search(limits);
    NO_TOP.with(|off| off.set(false));
    let own = first(&plain).count_entries;
    assert!(
        ["top", "proved", "budget"].contains(&stop(&first(&plain))),
        "{:?}",
        first(&plain)
    );
    let (marked, _) = search(Limits {
        entries: own + 1,
        ..limits
    });
    let execution = first(&marked);
    assert!(
        ["top", "proved", "budget"].contains(&stop(&execution)),
        "{execution:?}"
    );
    assert_eq!(execution.count_entries, own);
    let top: u64 = walked().iter().map(|segment| segment.top).sum();
    assert_eq!(top, 267, "{:?}", walked());
}

/// Red: the walk runs only when the tags' path would cost more than the
/// work it may spend. With W = 8M, the 8,000-match lamp shape at 24,000
/// records exceeds W ranked by probe, but its tags cost about 4.3M units:
/// the tags answer, exactly. Four times the records (32,000 matches, four
/// times the entries and keys) cost the tags about 17M: it walks.
#[tokio::test]
async fn the_walk_runs_only_when_the_tags_cost_more() {
    let opts = SearchOptions {
        limit: 20,
        ..Default::default()
    };
    let limits = Limits {
        work: 8_000_000,
        ..Limits::DESIGN
    };
    let (_small_dir, small) = lamp_fixture().await;
    // Its count finishes over the work: forced, it walks.
    let (forced, _) = walking(|| with_limits(limits, || run(&small, "white table lamp", &opts)));
    assert!(
        ["top", "proved", "budget"].contains(&stop(&first(&forced))),
        "{:?}",
        first(&forced)
    );
    let (new, _) = with_limits(limits, || run(&small, "white table lamp", &opts));
    let execution = first(&new);
    assert_eq!(
        (stop(&execution), execution.counted),
        ("tags", 1),
        "{execution:?}"
    );
    assert_eq!(new.total, 8_000);
    assert_eq!(
        ids(&new),
        ids(&tags_only(&small, "white table lamp", &opts).0)
    );
    let (_large_dir, large) = fixture(lamp_settings(), (0..96_000).map(lamp).collect()).await;
    let (new, _) = with_limits(limits, || run(&large, "white table lamp", &opts));
    let execution = first(&new);
    assert!(
        ["top", "proved", "budget"].contains(&stop(&execution)),
        "{execution:?}"
    );
    assert_eq!(new.total, 32_000);
}

/// The walk declines a search the tags answer within its budget: forced, it
/// walks (its count is over W); unforced, the tags answer exactly.
fn declines(m: &IndexManager, query: &str, limits: Limits, total: usize) {
    let opts = SearchOptions {
        limit: 20,
        ..Default::default()
    };
    let (forced, _) = walking(|| with_limits(limits, || run(m, query, &opts)));
    assert!(
        ["top", "proved", "budget"].contains(&stop(&first(&forced))),
        "{:?}",
        first(&forced)
    );
    let (new, _) = with_limits(limits, || run(m, query, &opts));
    let execution = first(&new);
    assert_eq!(
        (stop(&execution), execution.counted),
        ("tags", 1),
        "{execution:?}"
    );
    assert_eq!(new.total, total);
    assert_eq!(ids(&new), ids(&tags_only(m, query, &opts).0));
}

/// Red: one common word alone (hosted `amber`): 16,000 matches of `lamp`
/// cost over W = 6M by probe (K lists each), but a single word's tags cost
/// 400 key units a match, about 4.8M units: the tags answer.
#[tokio::test]
async fn the_walk_declines_one_common_word() {
    let (_t, m) = lamp_fixture().await;
    let limits = Limits {
        work: 6_000_000,
        ..Limits::DESIGN
    };
    declines(&m, "lamp", limits, 16_000);
}

/// Red: the 600k density corpus (`count_rank_tests::catalog`, hosted
/// `density-8000-at-600k`) at a tenth of its size, with W at a twentieth:
/// 800 matches of `ivory desk light` cost about 3M by probe, their tags
/// about 0.3M: the tags answer.
#[tokio::test]
async fn the_walk_declines_the_density_corpus() {
    let (_t, m) = fixture(custom("sales"), (0..60_000).map(catalog).collect()).await;
    let limits = Limits {
        work: 1_000_000,
        ..Limits::DESIGN
    };
    declines(&m, "ivory desk light", limits, 800);
}

#[tokio::test]
async fn walk_reuses_one_ranker_per_segment_across_rounds() {
    let (_t, m) = lamp_fixture().await;
    let opts = SearchOptions {
        limit: 200,
        ..Default::default()
    };
    // Complete membership, but no top bucket: exercise several static batches.
    NO_TOP.with(|v| v.set(true));
    let _ = walking(|| run(&m, "white table lamp", &opts));
    super::walk::RANKER_OPENS.with(|n| n.set(0));
    super::tagged_proximity::POSITION_WORK.with(|n| n.set((0, 0)));
    let (new, _) = walking(|| run(&m, "white table lamp", &opts));
    NO_TOP.with(|v| v.set(false));
    let execution = first(&new);
    assert!(execution.walk_rounds > 2, "{execution:?}");
    let opens = super::walk::RANKER_OPENS.with(std::cell::Cell::get);
    assert!(opens <= walked().len() as u64, "{opens}");
    let position_work = super::tagged_proximity::POSITION_WORK.with(std::cell::Cell::get);
    assert_eq!(position_work.0, 0, "duplicate position seeks");
    assert!(position_work.1 > 0, "exercise shared position decoding");
    let (reference, _) = tags_only(&m, "white table lamp", &opts);
    let flags = |r| {
        let (_, count, hits, facets, rules) = super::count_rank_tests::page(r);
        (count, hits, facets, rules)
    };
    let mut expected_flags = flags(&reference);
    expected_flags.1 &= execution.stop_budget == 0;
    assert_eq!(flags(&new), expected_flags);
    // Every retained key must keep the scalar comparator's order, even on a
    // bounded page; proved pages must also keep exactly the same records.
    let expected = ids(&reference);
    let actual = ids(&new);
    if execution.stop_budget == 0 {
        assert_eq!(actual, expected);
    }
    let all = tags_only(
        &m,
        "white table lamp",
        &SearchOptions {
            limit: 8_000,
            ..Default::default()
        },
    )
    .0;
    let mut remaining = ids(&all).into_iter();
    assert!(actual.iter().all(|id| remaining.any(|next| next == *id)));
}

#[tokio::test]
async fn walk_decodes_global_keys_only_for_local_winners() {
    use super::fast::{ALL_KEYS, GLOBAL_KEYS};
    let (_t, m) = lamp_fixture().await;
    let opts = SearchOptions {
        limit: 20,
        ..Default::default()
    };
    NO_TOP.with(|v| v.set(true));
    let _ = walking(|| run(&m, "white table lamp", &opts));
    GLOBAL_KEYS.with(|n| n.set(0));
    let (new, _) = walking(|| run(&m, "white table lamp", &opts));
    let ranked: u64 = walked().iter().map(|w| w.ranked).sum();
    let converted = GLOBAL_KEYS.with(std::cell::Cell::get);
    assert!(ranked > 1000);
    assert!(
        converted < ranked as usize / 4,
        "decoded {converted} global keys for {ranked} candidates"
    );
    ALL_KEYS.with(|v| v.set(true));
    let (old, _) = walking(|| run(&m, "white table lamp", &opts));
    ALL_KEYS.with(|v| v.set(false));
    NO_TOP.with(|v| v.set(false));
    assert_eq!(
        super::count_rank_tests::page(&new),
        super::count_rank_tests::page(&old)
    );
}

#[tokio::test]
async fn cold_facets_keep_exact_counts_without_ranking_every_match() {
    use crate::types::{FacetRequest, FieldValue};
    let settings = IndexSettings {
        attributes_for_faceting: vec!["brand".into(), "tags".into(), "price".into()],
        attribute_for_distinct: Some("brand".into()),
        ..custom("sales")
    };
    let records = (0..5000)
        .map(|i| {
            json!({
                "objectID": format!("r{i:04}"), "title": "lamp product",
                "sales": (i*7919)%10000,
                "price": if i%5==0 { Value::Null } else { json!(i%17) },
                "brand": if i%2==0 { "A" } else { "B" },
                "tags": ["blue", "blue", "green"]
            })
        })
        .collect();
    let (_t, m) = fixture(settings, records).await;
    let index = m.get_or_load("t").unwrap();
    index.reload().unwrap().build();
    let converter = index.converter();
    let facets: Vec<_> = ["brand", "tags", "price"]
        .map(|field| FacetRequest {
            field: field.into(),
            path: format!("/{field}"),
            value_query: None,
        })
        .into();
    let filter = Filter::Equals {
        field: "brand".into(),
        value: FieldValue::Text("A".into()),
    };
    for deleted in [false, true] {
        if deleted {
            m.delete_documents_sync(
                "t",
                (0..5000).step_by(7).map(|i| format!("r{i:04}")).collect(),
            )
            .await
            .unwrap();
            index.reload().unwrap().build();
        }
        for forced_filter in [None, Some(&filter)] {
            // Distinct is a collector-only control; it does not prove the facet walk.
            for distinct in [None, Some(1)] {
                m.facet_cache.clear();
                let opts = SearchOptions {
                    limit: 20,
                    facets: Some(&facets),
                    forced_filter,
                    distinct,
                    ..Default::default()
                };
                let before = converter.rank_batch_counts().0;
                let keys = super::fast::KEY_ROWS.with(std::cell::Cell::get);
                let new = m.search_with_options("t", "lamp", &opts).unwrap();
                if distinct.is_none() {
                    assert!(super::fast::KEY_ROWS.with(std::cell::Cell::get) - keys < 200);
                    assert!(first(&new).stop_proved > 0);
                    assert!(
                        converter.rank_batch_counts().0 - before < 10,
                        "cold facet page must be bounded"
                    );
                }
                m.facet_cache.clear();
                let old = m
                    .search_with_options(
                        "t",
                        "lamp",
                        &SearchOptions {
                            requires_todays_ranking: true,
                            ..opts
                        },
                    )
                    .unwrap();
                assert_eq!(
                    super::count_rank_tests::page(&new),
                    super::count_rank_tests::page(&old)
                );
                let counts = |r: &crate::types::SearchResult| {
                    r.facets
                        .iter()
                        .map(|(field, values)| {
                            (
                                field.clone(),
                                values
                                    .iter()
                                    .map(|v| (v.path.clone(), v.count))
                                    .collect::<Vec<_>>(),
                            )
                        })
                        .collect::<std::collections::BTreeMap<_, _>>()
                };
                assert_eq!(counts(&new), counts(&old));
                assert_eq!(new.facets_stats, old.facets_stats);
                assert!(new.exhaustive_facets_count && new.exhaustive_nb_hits);
            }
        }
    }
}

#[tokio::test]
async fn native_page_reuses_the_complete_membership() {
    use std::sync::Arc;
    let (_t, m) = lamp_fixture().await;
    let limits = Limits {
        work: 6_000_000,
        ..Limits::DESIGN
    };
    CAPTURE.with(|v| *v.borrow_mut() = Some(Vec::new()));
    let _ = walking(|| {
        with_limits(limits, || {
            run(
                &m,
                "lamp",
                &SearchOptions {
                    limit: 20,
                    ..Default::default()
                },
            )
        })
    });
    let (states, plan) = CAPTURE
        .with(|v| v.borrow_mut().take().unwrap())
        .pop()
        .unwrap();
    let index = m.get_or_load("t").unwrap();
    let searcher = index.reader().searcher();
    let computer = super::fast::FastRankingComputer::prepare_tagged(
        plan,
        &searcher,
        &index.converter(),
        &index.inner().schema(),
    )
    .unwrap()
    .unwrap()
    .with_tags(states.clone());
    let routed = super::tagged_route::Routed {
        states,
        computer,
        count: Arc::new(Default::default()),
        filter: None,
        estimates: true,
    };
    let query = routed.query();
    let reused = super::count_rank::NATIVE_REUSES.with(std::cell::Cell::get);
    let answer = with_limits(limits, || {
        routed.count_then_rank(&searcher, query.as_ref(), 20)
    })
    .unwrap();
    assert_eq!(
        super::count_rank::NATIVE_REUSES.with(std::cell::Cell::get) - reused,
        1,
        "this request must select NativeTagsCheaper, not the cheap-count branch"
    );
    assert!(answer.is_some(), "reuse membership instead of rescanning");
    let (records, page) = answer.unwrap();
    let (exact_count, exact_page) = searcher
        .search(
            query.as_ref(),
            &(tantivy::collector::Count, routed.computer.collector(20)),
        )
        .unwrap();
    assert_eq!((records, page), (exact_count, exact_page));
}

/// Three explicit commits, interleaved objectIDs and seven custom-score ties.
async fn r21e_tied_segments() -> (tempfile::TempDir, std::sync::Arc<IndexManager>) {
    let temp = tempfile::TempDir::new().unwrap();
    let settings = IndexSettings {
        attributes_for_faceting: vec!["brand".into(), "sales".into()],
        ..lamp_settings()
    };
    let batches: Vec<Vec<Value>> = (0..3).map(|segment| (0..2000).map(|i| {
        let mut record = json!({"objectID":format!("r{:06}",i*3+segment),"sales":i%7,"brand":if i%2==0 {"A"} else {"B"}});
        for field in ["title","subtitle","description","category","notes"] { record[field]=json!("white spacer table spacer lamp"); }
        if i==0 { record["title"]=json!("lamp"); }
        record
    }).collect()).collect();
    super::static_ranks_tests::stored_index(temp.path(), "t", &settings, &batches).await;
    let m = IndexManager::new(temp.path());
    let index = m.get_or_load("t").unwrap();
    index.reload().unwrap().build();
    assert_eq!(index.reader().searcher().segment_readers().len(), 3);
    (temp, m)
}
pub(super) fn r21e_same_page_and_facets(
    new: &crate::types::SearchResult,
    old: &crate::types::SearchResult,
) {
    assert_eq!(
        super::count_rank_tests::page(new),
        super::count_rank_tests::page(old)
    );
    let counts = |r: &crate::types::SearchResult| {
        r.facets
            .iter()
            .map(|(field, values)| {
                (
                    field.clone(),
                    values
                        .iter()
                        .map(|v| (v.path.clone(), v.count))
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    assert_eq!(counts(new), counts(old));
    assert_eq!(new.facets_stats, old.facets_stats);
    assert_eq!(new.exhaustive_facets_count, old.exhaustive_facets_count);
}
#[tokio::test]
async fn r21e_facet_fallback_reuses_membership_after_decline_and_budget_stop() {
    use crate::query::executor::COLLECTOR_PASSES;
    let (_t, m) = r21e_tied_segments().await;
    let facets = [crate::types::FacetRequest {
        field: "brand".into(),
        path: "/brand".into(),
        value_query: None,
    }];
    let opts = SearchOptions {
        limit: 20,
        offset: 40,
        facets: Some(&facets),
        ..Default::default()
    };
    let mut passes = Vec::new();
    for work in [1, 60_000] {
        m.facet_cache.clear();
        let before = COLLECTOR_PASSES.with(std::cell::Cell::get);
        let new = with_limits(
            Limits {
                work,
                ..Limits::DESIGN
            },
            || m.search_with_options("t", "lamp", &opts),
        )
        .unwrap();
        passes.push(COLLECTOR_PASSES.with(std::cell::Cell::get) - before);
        if work > 1 {
            assert_eq!(first(&new).stop_budget, 1, "must exercise the spent walk");
        }
        m.facet_cache.clear();
        let old = m
            .search_with_options(
                "t",
                "lamp",
                &SearchOptions {
                    requires_todays_ranking: true,
                    ..opts
                },
            )
            .unwrap();
        r21e_same_page_and_facets(&new, &old);
        assert!(
            new.exhaustive_nb_hits && new.exhaustive_facets_count,
            "the exact facet fallback completed the page after the walk stopped"
        );
    }
    assert_eq!(
        passes,
        [1, 1],
        "facet count collects membership once; ranking must not re-run the query"
    );
}
#[tokio::test]
async fn r21e_facet_walk_handles_segment_order_ties_and_offset() {
    let (_t, m) = r21e_tied_segments().await;
    let facets = [
        crate::types::FacetRequest {
            field: "brand".into(),
            path: "/brand".into(),
            value_query: None,
        },
        crate::types::FacetRequest {
            field: "sales".into(),
            path: "/sales".into(),
            value_query: None,
        },
    ];
    let opts = SearchOptions {
        limit: 20,
        offset: 40,
        facets: Some(&facets),
        ..Default::default()
    };
    m.facet_cache.clear();
    let new = m.search_with_options("t", "lamp", &opts).unwrap();
    assert!(first(&new).stop_proved > 0);
    assert_eq!(new.total, 6000);
    m.facet_cache.clear();
    let old = m
        .search_with_options(
            "t",
            "lamp",
            &SearchOptions {
                requires_todays_ranking: true,
                ..opts
            },
        )
        .unwrap();
    r21e_same_page_and_facets(&new, &old);
}
#[tokio::test]
async fn r21e_segment_winners_keep_exact_tied_offset_pages() {
    use super::fast::{ALL_KEYS, GLOBAL_KEYS};
    let (_t, m) = r21e_tied_segments().await;
    NO_TOP.with(|v| v.set(true));
    let limits = Limits {
        work: 9_000_000,
        ..Limits::DESIGN
    };
    for (offset, limit) in [(40, 20), (0, 0)] {
        let opts = SearchOptions {
            offset,
            limit,
            ..Default::default()
        };
        GLOBAL_KEYS.with(|v| v.set(0));
        let (new, _) = with_limits(limits, || walking(|| run(&m, "white table lamp", &opts)));
        let converted = GLOBAL_KEYS.with(std::cell::Cell::get);
        if limit > 0 {
            let ranked: u64 = walked().iter().map(|w| w.ranked).sum();
            assert!(walked().len() == 3 && ranked > 1000);
            assert!(
                converted < ranked as usize / 4,
                "decoded {converted} of {ranked}"
            );
        } else {
            assert_eq!(converted, 0, "count-only must decode no full ranking keys");
        }
        ALL_KEYS.with(|v| v.set(true));
        let (all, _) = with_limits(limits, || walking(|| run(&m, "white table lamp", &opts)));
        ALL_KEYS.with(|v| v.set(false));
        let exact = m
            .search_with_options(
                "t",
                "white table lamp",
                &SearchOptions {
                    requires_todays_ranking: true,
                    ..opts
                },
            )
            .unwrap();
        assert_eq!(
            super::count_rank_tests::page(&new),
            super::count_rank_tests::page(&all)
        );
        let mut expected = super::count_rank_tests::page(&exact);
        expected.2 &= first(&new).stop_budget == 0;
        assert_eq!(super::count_rank_tests::page(&new), expected);
    }
    NO_TOP.with(|v| v.set(false));
}
