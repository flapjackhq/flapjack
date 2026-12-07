//! Several words ranked from tags (M1): the stored-record decode, each new
//! route row by name, positions, the charge order, and a parity sweep over
//! the slow shapes.
use super::tagged_parity_tests::{Pin, Run, Totals};
use super::tagged_route::{todays_path, RouteFacts, TodaysPath, LIST_MAP_ALLOWANCE};
use super::tagged_route_tests::{fixture, ids, plan, routed};
use crate::index::settings::IndexSettings;
use crate::index::SearchOptions;
use crate::query::plurals::IgnorePluralsValue;
use crate::types::{SearchResult, TagExecution};
use crate::IndexManager;
use serde_json::{json, Value};

const WORDS: [&str; 5] = ["amber", "birch", "cedar", "denim", "ebony"];

#[tokio::test]
async fn m1_r3_one_word_queries_do_no_multiword_work() {
    use super::tagged_route::CAPTURE;
    let records = (0..2048)
        .map(|i| json!({"objectID":format!("p{i:04}"),"title":"word world","rank":i}))
        .collect();
    let (_temp, manager) = fixture(
        IndexSettings {
            searchable_attributes: Some(vec!["title".into()]),
            custom_ranking: Some(vec!["desc(rank)".into()]),
            ..Default::default()
        },
        records,
    )
    .await;
    let mut work = Vec::new();
    for query in ["w", "wo", "wor", "word world"] {
        CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
        let answer = search(&manager, query, &base());
        assert!(routed(&answer), "{query}: {:?}", answer.tag_report);
        assert_eq!(answer.total, 2048);
        assert_eq!(ids(&answer)[0], "p2047");
        let captures = CAPTURE.with(|capture| capture.borrow_mut().take()).unwrap();
        let counts = captures
            .iter()
            .flat_map(|capture| &capture.0)
            .map(|state| state.multiword_work())
            .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        work.push((query, counts));
    }
    assert!(
        work[3].1 .0 >= 2048,
        "the counter must observe multiword per-record work"
    );
    assert_eq!(
        work[3].1 .1, 1,
        "the multiword query must still compose its words"
    );
    assert_eq!(
        &work[..3],
        &[("w", (0, 0)), ("wo", (0, 0)), ("wor", (0, 0))],
        "one-word queries must not zero/aggregate multiword tags or compose a BooleanQuery"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m1_r3_allowance_is_tried_before_waiting_for_a_rare_query() {
    use std::time::Duration;
    let (_temp, manager) = fixture(IndexSettings::default(), (0..6000).map(shaped).collect()).await;
    manager.tag_budget.set_limit(128 * 1024 * 1024);
    manager.tag_budget.set_wait(Duration::from_secs(5));
    assert_eq!(search(&manager, "lamp 2960001", &base()).total, 1);
    let held = manager
        .tag_budget
        .charge(manager.tag_budget.limit(), Duration::ZERO)
        .unwrap();
    let before = reason_count(&manager, TodaysPath::RareWord);
    let (sent, received) = std::sync::mpsc::channel();
    let worker = std::sync::Arc::clone(&manager);
    let thread = std::thread::spawn(move || {
        let answer = worker.search_with_options("t", "lamp 2960001", &base());
        sent.send(answer).unwrap();
    });
    let before_release = received.recv_timeout(Duration::from_secs(1));
    drop(held);
    thread.join().unwrap();
    let answer = before_release
        .expect("the rare query waited on the full budget instead of trying the allowance")
        .unwrap();
    assert_eq!(answer.total, 1);
    assert!(!routed(&answer));
    assert_eq!(manager.tag_budget.exhausted_searches(), 0);
    assert_eq!(reason_count(&manager, TodaysPath::RareWord), before + 1);
}

/// A product with an array, a sub-object and a number in its searchable
/// paths (no `searchableAttributes`: every attribute is searchable). Every
/// third name holds `reading lamp` side by side, every third far apart, the
/// rest only `lamp`; one name holds the rare `2960001`.
fn shaped(i: usize) -> Value {
    let word = WORDS[i % WORDS.len()];
    let name = match (i, i % 3) {
        (4321, _) => format!("{word} lamp 2960001"),
        (_, 0) => format!("{word} reading lamp {i}"),
        (_, 1) => format!("lamp for {word} reading {i}"),
        _ => format!("{word} desk lamp {i}"),
    };
    json!({
        "objectID": format!("p{i:05}"),
        "name": name,
        "tags": [word, "lamp"],
        "spec": {"finish": format!("{word} brass"), "cover": "linen shade"},
        // Every seventh holds `bywords` and no `by`: a short word that is
        // not a prefix must not match it.
        "description": if i.is_multiple_of(7) {
            format!("A {word} shade for reading bywords, item {i}")
        } else {
            format!("A {word} shade for reading by the window, item {i}")
        },
        "price": (i * 7) % 500,
    })
}

fn search(manager: &IndexManager, query: &str, opts: &SearchOptions<'_>) -> SearchResult {
    manager.search_with_options("t", query, opts).unwrap()
}

fn base() -> SearchOptions<'static> {
    SearchOptions {
        limit: 20,
        ..Default::default()
    }
}

fn today() -> SearchOptions<'static> {
    SearchOptions {
        requires_todays_ranking: true,
        ..base()
    }
}

fn execution(result: &SearchResult) -> TagExecution {
    *result
        .tag_report
        .as_ref()
        .and_then(|report| report.executions.last())
        .expect("a routed execution")
}

fn reason_count(manager: &IndexManager, reason: TodaysPath) -> u64 {
    let name = format!("{reason:?}");
    manager
        .tag_budget
        .todays_path_counts()
        .into_iter()
        .find(|(counted, _)| *counted == name)
        .map_or(0, |(_, count)| count)
}

/// Red 1 and 5: on an index with an array, a sub-object and a number in its
/// searchable paths, `reading lamp` routes, decodes only the hits it returns
/// and ranks no stored value; today's path decodes every match. The rare
/// `lamp 2960001` takes today's path (R34). Both answer as today.
#[tokio::test]
async fn several_words_route_and_decode_only_the_hits() {
    let (_t, m) = fixture(IndexSettings::default(), (0..6_000).map(shaped).collect()).await;
    let index = m.get_or_load("t").unwrap();
    let converter = index.converter();
    let decoded = converter.decoded_document_count();
    let old = search(&m, "reading lamp", &today());
    assert!(!routed(&old));
    // Today's path is the stored-record collector here: every match decoded.
    assert!(converter.decoded_document_count() - decoded >= old.total);

    // The window retained is at least 50 records (`build_execution_limits`),
    // so a page of 50 decodes exactly the hits it returns.
    let page = SearchOptions {
        limit: 50,
        ..Default::default()
    };
    let old = search(
        &m,
        "reading lamp",
        &SearchOptions {
            requires_todays_ranking: true,
            ..page
        },
    );
    let (decoded, ranked) = (
        converter.decoded_document_count(),
        converter.ranked_dictionary_value_count(),
    );
    let new = search(&m, "reading lamp", &page);
    assert!(routed(&new), "{:?}", new.tag_report);
    assert_eq!(execution(&new).words, 2);
    assert!(new
        .tag_report
        .as_ref()
        .unwrap()
        .executions
        .iter()
        .all(|e| e.routed));
    assert_eq!(
        converter.decoded_document_count() - decoded,
        new.documents.len(),
        "routed: only the hits returned are decoded"
    );
    assert_eq!(converter.ranked_dictionary_value_count(), ranked);
    assert_eq!((new.total, ids(&new)), (old.total, ids(&old)));

    let rare = reason_count(&m, TodaysPath::RareWord);
    let new = search(&m, "lamp 2960001", &base());
    let old = search(&m, "lamp 2960001", &today());
    assert!(!routed(&new));
    assert_eq!(reason_count(&m, TodaysPath::RareWord), rare + 1);
    assert_eq!((new.total, ids(&new)), (old.total, ids(&old)));
    assert_eq!(new.total, 1);
}

/// Red 4: a last word matched only by typo has no position list, so no
/// position is read; `reading lamp` reads positions for every match (M1
/// has no window bound: that is M2's).
#[tokio::test]
async fn typo_words_read_no_positions() {
    let (_t, m) = fixture(IndexSettings::default(), (0..600).map(shaped).collect()).await;
    let lamx = search(&m, "reading lamx", &base());
    let old = search(&m, "reading lamx", &today());
    assert!(routed(&lamx));
    assert_eq!(execution(&lamx).position_reads, 0);
    assert_eq!((lamx.total, ids(&lamx)), (old.total, ids(&old)));
    let lamp = search(&m, "reading lamp", &base());
    let reads = execution(&lamp).position_reads;
    println!(
        "reading lamp: {reads} position reads for {} matches, window {}",
        lamp.total,
        base().limit
    );
    assert!(reads as usize >= lamp.total);
}

/// Red 2: each several-word route row by name. The base routes; the row's
/// condition alone keeps today's path and counts its reason.
#[tokio::test]
async fn several_word_route_rows() {
    let (_t, m) = fixture(IndexSettings::default(), (0..300).map(shaped).collect()).await;
    let row = |name: &str, reason: TodaysPath, query: &str, opts: &SearchOptions<'_>| {
        assert!(routed(&search(&m, "reading lamp", &base())), "{name}: base");
        let before = reason_count(&m, reason);
        let with = search(&m, query, opts);
        assert!(!routed(&with), "{name}: today's path");
        // Under 50 hits the split-and-join second run counts its reason too.
        assert!(reason_count(&m, reason) > before, "{name}: counted");
    };
    row(
        "R3 CJK among words",
        TodaysPath::NotPlainWords,
        "reading 東",
        &base(),
    );
    let plurals = IgnorePluralsValue::All;
    // The plan holds the plural forms as alternatives: R4 counts it first.
    row(
        "R5 plurals of several words",
        TodaysPath::RankerTerms,
        "reading lamp",
        &SearchOptions {
            ignore_plurals: Some(&plurals),
            ..base()
        },
    );
    row(
        "R17 long last prefix",
        TodaysPath::LongPrefix,
        "reading abcdefghijklmnopqrstuvw",
        &base(),
    );
    let many = vec!["reading"; 33].join(" ");
    row("R32 33 words", TodaysPath::ManyWords, &many, &base());
    row(
        "R34 rare word",
        TodaysPath::RareWord,
        "lamp 2960001",
        &base(),
    );

    // R24 is one word's row: two words with a short last word route under
    // either expansion setting and answer as today.
    for (query, query_type) in [("reading by", "prefixNone"), ("reading by ", "prefixAll")] {
        let opts = SearchOptions {
            query_type: Some(query_type),
            ..base()
        };
        let new = search(&m, query, &opts);
        let old = search(
            &m,
            query,
            &SearchOptions {
                requires_todays_ranking: true,
                ..opts
            },
        );
        assert!(routed(&new), "R24 {query_type}");
        assert_eq!(
            (new.total, ids(&new)),
            (old.total, ids(&old)),
            "{query_type}"
        );
    }

    // R33: the attribute then needs every path's positions.
    // With every attribute searchable the attribute criterion is off, so
    // the row needs `searchableAttributes`.
    let (_t, s) = fixture(
        IndexSettings {
            searchable_attributes: Some(vec!["name".into(), "description".into()]),
            attribute_criteria_computed_by_min_proximity: Some(true),
            ..Default::default()
        },
        (0..300).map(shaped).collect(),
    )
    .await;
    assert!(routed(&search(&s, "lamp", &base())), "R33: one word routes");
    let before = reason_count(&s, TodaysPath::MinProximityAttribute);
    assert!(!routed(&search(&s, "reading lamp", &base())));
    assert_eq!(
        reason_count(&s, TodaysPath::MinProximityAttribute),
        before + 1
    );
}

/// R30 for several words cannot be reached through a request (the parser
/// and the ranker agree); a row of the route function.
#[test]
fn several_word_prefix_flag_row() {
    let facts = RouteFacts {
        variants: 1,
        tokens: vec!["reading".into(), "lamp".into()],
        prefixes: vec![false, true],
        query_type: "prefixLast".into(),
        typo_tolerance: true,
        ..Default::default()
    };
    assert_eq!(
        todays_path(&facts, &plan("reading lamp", "prefixLast")),
        None
    );
    assert_eq!(
        todays_path(&facts, &plan("reading lamp", "prefixNone")),
        Some(TodaysPath::PrefixFlag)
    );
}

/// R31 and W5: several words may charge at most a quarter of the budget. A
/// budget whose quarter holds two words' bounds routes two words; 32 words
/// take today's path; with a budget four times 32 words' bounds, they route.
#[tokio::test]
async fn several_words_charge_at_most_a_quarter_of_the_budget() {
    let (_t, m) = fixture(IndexSettings::default(), (0..300).map(shaped).collect()).await;
    let bound = super::tagged_route::upper_bound(&m.get_or_load("t").unwrap().reader().searcher());
    let long = vec!["reading lamp"; 16].join(" ");
    m.tag_budget.set_limit(4 * 2 * bound);
    assert!(routed(&search(&m, "reading lamp", &base())));
    let before = reason_count(&m, TodaysPath::OverBudget);
    let new = search(&m, &long, &base());
    assert!(!routed(&new));
    assert_eq!(reason_count(&m, TodaysPath::OverBudget), before + 1);
    let old = search(&m, &long, &today());
    assert_eq!((new.total, ids(&new)), (old.total, ids(&old)));
    m.tag_budget.set_limit(4 * 32 * bound);
    let new = search(&m, &long, &base());
    assert!(routed(&new));
    assert_eq!(execution(&new).words, 32);
    assert_eq!((new.total, ids(&new)), (old.total, ids(&old)));
    assert_eq!(m.tag_budget.used(), 0);
}

/// W4a: while words plan, only their list-map allowance is charged. With
/// room for the allowance and no more, a rare-word search ends on today's
/// path without a 503, and a common pair charges its tags after planning.
#[tokio::test]
async fn a_search_that_ends_on_todays_path_never_waits_for_tags() {
    let (_t, m) = fixture(IndexSettings::default(), (0..6_000).map(shaped).collect()).await;
    let bound = super::tagged_route::upper_bound(&m.get_or_load("t").unwrap().reader().searcher());
    m.tag_budget.set_limit(4 * 2 * bound);
    let held = m.tag_budget.limit() - 2 * LIST_MAP_ALLOWANCE;
    let _held = m
        .tag_budget
        .charge(held, std::time::Duration::ZERO)
        .unwrap();
    let exhausted = m.tag_budget.exhausted_searches();
    let new = m
        .search_with_options("t", "lamp 2960001", &base())
        .expect("today's path, not a 503");
    let old = search(&m, "lamp 2960001", &today());
    assert!(!routed(&new));
    assert_eq!((new.total, ids(&new)), (old.total, ids(&old)));
    let pair = search(&m, "reading lamp", &base());
    assert!(routed(&pair), "the tags fit once the allowance is returned");
    assert_eq!(m.tag_budget.exhausted_searches(), exhausted);
    assert_eq!(m.tag_budget.used(), held);
}

/// S2: with the budget full, a search R34 sends to today's path answers
/// there instead of 503 (its words plan within their allowance, uncharged);
/// a common pair, which stays on the tags, answers 503.
#[tokio::test]
async fn a_full_budget_never_answers_503_for_a_search_on_todays_path() {
    let (_t, m) = fixture(IndexSettings::default(), (0..6_000).map(shaped).collect()).await;
    let limit = m.tag_budget.limit();
    let _held = m
        .tag_budget
        .charge(limit, std::time::Duration::ZERO)
        .unwrap();
    let rare = reason_count(&m, TodaysPath::RareWord);
    let new = m
        .search_with_options("t", "lamp 2960001", &base())
        .expect("today's path, not a 503");
    assert_eq!(reason_count(&m, TodaysPath::RareWord), rare + 1);
    let old = search(&m, "lamp 2960001", &today());
    assert_eq!((new.total, ids(&new)), (old.total, ids(&old)));
    assert_eq!(m.tag_budget.exhausted_searches(), 0);
    let error = m
        .search_with_options("t", "reading lamp", &base())
        .unwrap_err();
    assert!(matches!(
        error,
        crate::error::FlapjackError::SearchBudgetExhausted
    ));
    assert_eq!(m.tag_budget.exhausted_searches(), 1);
    assert_eq!(m.tag_budget.used(), limit);
}

/// S1: a filter that leaves few records sends two common words to today's
/// path (R34 takes the filter's bound when it is below the rarest word's
/// entries); the same words without the filter, or with a filter that
/// leaves many, route. Answers equal today's.
#[tokio::test]
async fn a_filter_leaving_few_records_takes_todays_path() {
    use crate::types::{FieldValue, Filter};
    let settings = IndexSettings {
        attributes_for_faceting: vec!["tags".into()],
        ..Default::default()
    };
    // `batch` is held by two records each.
    let records = (0..6_000).map(|i| {
        let mut record = shaped(i);
        record["batch"] = json!(i / 2);
        record
    });
    let (_t, m) = fixture(settings, records.collect()).await;
    let check_query = |query: &str, name: &str, filter: &Filter, expect_routed: bool| {
        let page = |filter| SearchOptions {
            filter: Some(filter),
            limit: 50,
            ..Default::default()
        };
        let rare = reason_count(&m, TodaysPath::RareWord);
        let new = search(&m, query, &page(filter));
        let old = search(
            &m,
            query,
            &SearchOptions {
                requires_todays_ranking: true,
                ..page(filter)
            },
        );
        assert_eq!(
            new.tag_report
                .as_ref()
                .is_some_and(|r| r.executions[0].routed),
            expect_routed,
            "{name}"
        );
        assert_eq!(
            reason_count(&m, TodaysPath::RareWord),
            rare + u64::from(!expect_routed),
            "{name}"
        );
        assert_eq!((new.total, ids(&new)), (old.total, ids(&old)), "{name}");
    };
    let check = |name: &str, filter: &Filter, expect_routed: bool| {
        check_query("reading lamp", name, filter, expect_routed)
    };
    assert!(routed(&search(&m, "reading lamp", &base())));
    // Two records have batch 25: 2 x 3,400 is under the words' entries.
    let batch = |value| Filter::Equals {
        field: "batch".into(),
        value: FieldValue::Integer(value),
    };
    check("batch = 25", &batch(25), false);
    let facet = |value: &str| Filter::Equals {
        field: "tags".into(),
        value: FieldValue::Text(value.into()),
    };
    check(
        "tags:amber AND batch = 25",
        &Filter::And(vec![facet("amber"), batch(25)]),
        false,
    );
    // A fifth of the records: far more than the entries / 3,400.
    check("tags:amber", &facet("amber"), true);
    // Twelve records have price 25: between entries / 3,400 and entries /
    // 820. Words held exactly or by prefix compare at 820 and take today's
    // path; a word matched only by typo keeps 3,400 and routes.
    let price = Filter::Equals {
        field: "price".into(),
        value: FieldValue::Integer(25),
    };
    check("price = 25", &price, false);
    check_query("reading lamx", "price = 25, typo", &price, true);
}

/// Paging: 55 hits for `sony headphones`, `Sony™ headphones` ranking first
/// routed and last today. At 20 a page, every page takes the routed path
/// (the split-and-join second run is decided from 50 hits, not from limit +
/// offset): pages 0 to 2 are disjoint, complete and report one nbHits.
#[tokio::test]
async fn every_page_of_a_query_takes_one_path() {
    let settings = IndexSettings {
        custom_ranking: Some(vec!["desc(pop)".into()]),
        ..Default::default()
    };
    let mut records = vec![json!({"objectID": "s", "title": "Sony™ headphones", "pop": 0})];
    records.extend((0..54).map(
        |i| json!({"objectID": format!("f{i:02}"), "title": "sony big headphones", "pop": i + 1}),
    ));
    let (_t, m) = fixture(settings, records).await;
    let mut seen = std::collections::BTreeSet::new();
    let mut totals = std::collections::BTreeSet::new();
    for page in 0..3 {
        let opts = SearchOptions {
            limit: 20,
            offset: 20 * page,
            ..Default::default()
        };
        let result = search(&m, "sony headphones", &opts);
        totals.insert(result.total);
        for id in ids(&result) {
            assert!(seen.insert(id.clone()), "{id} shown twice (page {page})");
        }
    }
    assert_eq!(totals.into_iter().collect::<Vec<_>>(), [55]);
    assert_eq!(seen.len(), 55);
}

/// S3: `/metrics` counts several-word routed executions and their position
/// reads.
#[tokio::test]
async fn several_word_executions_and_position_reads_are_counted() {
    let (_t, m) = fixture(IndexSettings::default(), (0..600).map(shaped).collect()).await;
    let (several, reads) = (
        m.tag_budget.routed_several_word_searches(),
        m.tag_budget.position_reads(),
    );
    assert!(routed(&search(&m, "lamp", &base())));
    assert_eq!(m.tag_budget.routed_several_word_searches(), several);
    let pair = search(&m, "reading lamp", &base());
    assert_eq!(m.tag_budget.routed_several_word_searches(), several + 1);
    assert_eq!(
        m.tag_budget.position_reads(),
        reads + execution(&pair).position_reads
    );
    assert!(execution(&pair).position_reads > 0);
}

/// `shaped` with the shapes the sweep needs besides: every fifth record holds
/// `lampshade` and no whole `lamp` (the exact criterion separates it), every
/// eleventh repeats `lamp` in its name, every thirteenth has punctuation
/// between its words.
fn swept(i: usize) -> Value {
    let mut record = shaped(i);
    let word = WORDS[i % WORDS.len()];
    if i % 5 == 4 {
        record["name"] = json!(format!("{word} reading lampshade {i}"));
        record["tags"] = json!([word, "shade"]);
    } else if i % 11 == 3 {
        record["name"] = json!(format!("lamp lamp reading {i}"));
    } else if i % 13 == 5 {
        record["name"] = json!(format!("{word}, reading (lamp): {i}"));
    }
    record
}

/// A product corpus in three segments with deletes, for the sweep.
async fn sweep_tenant(
    settings: IndexSettings,
) -> (tempfile::TempDir, std::sync::Arc<IndexManager>) {
    let records: Vec<Value> = (0..900).map(swept).collect();
    let (temp, m) = fixture(settings, records[..300].to_vec()).await;
    for part in [&records[300..600], &records[600..]] {
        let docs = part
            .iter()
            .map(|record| crate::types::Document::from_json(record).unwrap())
            .collect();
        m.add_documents_sync("t", docs).await.unwrap();
    }
    let gone: Vec<String> = (0..900).step_by(11).map(|i| format!("p{i:05}")).collect();
    m.delete_documents_sync("t", gone).await.unwrap();
    let segments = m
        .get_or_load("t")
        .unwrap()
        .reader()
        .searcher()
        .segment_readers()
        .len();
    assert!(segments >= 3, "{segments} segments");
    (temp, m)
}

/// Differences the sweep names; reviewed like `PINS`.
const SWEEP_PINS: &[Pin] = &[];

/// The design's slow shapes against today's path forced on the same index:
/// two and three common words, a typo, a 1- and 2-letter last word, a
/// matching two-word prefix, a word typed twice, four words whose proximity
/// reaches the 255 cap, a word absent from the index (alone with
/// `removeWordsIfNoResults`); with and without custom ranking,
/// `optionalWords`, and `searchableAttributes` ordered and unordered (the
/// attribute criterion live); at `minProximity` 1, 2 and 7; pages of 20
/// and 7 and page 3 of 7. Most queries match over 50 records, so the routed
/// answer is the one compared (under 50 the split-and-join second run
/// answers on today's path, R7).
#[tokio::test]
async fn several_word_shapes_match_todays_path() {
    let queries = [
        "reading lamp",
        "reading lamp shade",
        "lamp reading",
        "reading lamx",
        "reading l",
        "reading la",
        "reading lam",
        "brass reading lamp",
        "reading reading lamp",
        "linen window brass linen",
    ];
    let searchable = |names: &[&str]| IndexSettings {
        searchable_attributes: Some(names.iter().map(|n| n.to_string()).collect()),
        ..Default::default()
    };
    let mut totals = Totals::default();
    for (name, settings) in [
        ("plain", IndexSettings::default()),
        (
            "custom",
            IndexSettings {
                custom_ranking: Some(vec!["desc(price)".into()]),
                ..Default::default()
            },
        ),
        (
            "optional",
            IndexSettings {
                optional_words: vec!["reading".into()],
                ..Default::default()
            },
        ),
        (
            "ordered",
            searchable(&["name", "description", "tags", "spec"]),
        ),
        (
            "unordered",
            searchable(&["unordered(name)", "description", "unordered(tags)", "spec"]),
        ),
    ] {
        let (_temp, m) = sweep_tenant(settings).await;
        let mut run = Run::new(&m);
        let absent = [
            (None, "reading zqzqv"),
            (Some("lastWords"), "reading zqzqv"),
        ];
        for min_proximity in [None, Some(2), Some(7)] {
            let cases = queries.iter().map(|query| (None, *query)).chain(absent);
            for (remove, query) in cases {
                for (limit, offset) in [(20, 0), (7, 0), (7, 14)] {
                    let key = format!(
                        "sweep={name} q={query:?} minProximity={min_proximity:?} remove={remove:?} limit={limit} offset={offset}"
                    );
                    let opts = SearchOptions {
                        limit,
                        offset,
                        min_proximity,
                        remove_words_if_no_results: remove,
                        ..Default::default()
                    };
                    run.case(key, query, opts, false);
                }
            }
        }
        totals.add(run);
    }
    totals.check(SWEEP_PINS);
}
