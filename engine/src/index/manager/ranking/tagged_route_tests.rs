//! Test 1, `route_cases`: one row per numbered route condition. Each row is a
//! pair through `IndexManager::search_with_options`: the base word is routed,
//! the same request with the condition is not.
use super::tagged_route::{todays_path, RouteFacts, TodaysPath};
use super::GlobalRankingPlan;
use crate::index::settings::IndexSettings;
use crate::index::SearchOptions;
use crate::query::geo::{GeoParams, GeoPoint};
use crate::query::plurals::IgnorePluralsValue;
use crate::types::{Document, SearchResult};
use crate::IndexManager;
use serde_json::{json, Value};
use std::sync::Arc;

pub(super) async fn fixture(
    settings: IndexSettings,
    records: Vec<Value>,
) -> (tempfile::TempDir, Arc<IndexManager>) {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    manager.create_tenant("t").unwrap();
    settings.save(temp.path().join("t/settings.json")).unwrap();
    manager.invalidate_settings_cache("t");
    let docs = records
        .iter()
        .map(|record| Document::from_json(record).unwrap())
        .collect();
    manager.add_documents_sync("t", docs).await.unwrap();
    (temp, manager)
}

/// The last execution of the search was ranked from tags.
pub(super) fn routed(result: &SearchResult) -> bool {
    result
        .tag_report
        .as_ref()
        .is_some_and(|report| report.executions.last().is_some_and(|e| e.routed))
}

pub(super) fn ids(result: &SearchResult) -> Vec<String> {
    result
        .documents
        .iter()
        .map(|d| d.document.id.clone())
        .collect()
}

fn lamps() -> Vec<Value> {
    (0..12)
        .map(|i| {
            let titles = [
                "red lamp",
                "lamp",
                "blue lamp shade",
                "cats",
                "cat",
                "seaside",
                "sea",
                "side",
            ];
            let bodies = ["a lamp for reading", "lighthouse lamp", "sea side lamp"];
            let (title, body, brand) = (titles[i % 8], bodies[i % 3], ["acme", "zeta"][i % 2]);
            json!({
                "objectID": format!("r{i:02}"),
                "title": title,
                "body": body,
                "brand": brand,
                "price": i,
                "_geoloc": {"lat": 40.0 + i as f64 / 100.0, "lng": -70.0},
            })
        })
        .collect()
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

/// Asserts one row: routed without the condition, today's path with it.
fn pair(name: &str, plain: &SearchResult, with: &SearchResult) {
    assert!(routed(plain), "{name}: the base word must be routed");
    assert!(
        !routed(with),
        "{name}: the condition must keep today's path"
    );
}

#[tokio::test]
async fn route_cases() {
    let (_t, m) = fixture(IndexSettings::default(), lamps()).await;
    let plain = search(&m, "lamp", &base());
    assert!(plain.total > 0);

    // R3: no token, a CJK token alone or among words.
    pair("R3 empty", &plain, &search(&m, "", &base()));
    pair("R3 CJK", &plain, &search(&m, "東", &base()));
    pair(
        "R3 CJK among words",
        &plain,
        &search(&m, "lamp 東", &base()),
    );

    // R5: plural forms exist for the word.
    let plurals = IgnorePluralsValue::All;
    let with = SearchOptions {
        ignore_plurals: Some(&plurals),
        ..base()
    };
    pair(
        "R5 plurals",
        &search(&m, "cat", &base()),
        &search(&m, "cat", &with),
    );

    // R6: a stemmer, from a non-CJK index language.
    {
        let (_t, s) = fixture(
            IndexSettings {
                index_languages: vec!["en".into()],
                ..Default::default()
            },
            lamps(),
        )
        .await;
        pair("R6", &plain, &search(&s, "lamp", &base()));
    }

    // R7: a synonym pair; and the split second run.
    {
        let (temp, s) = fixture(IndexSettings::default(), lamps()).await;
        let plain = search(&s, "lamp", &base());
        std::fs::write(
            temp.path().join("t/synonyms.json"),
            json!([{"objectID": "s1", "type": "synonym", "synonyms": ["lamp", "light"]}])
                .to_string(),
        )
        .unwrap();
        s.invalidate_synonyms_cache("t");
        pair("R7 synonyms", &plain, &search(&s, "lamp", &base()));
    }
    let split = search(&m, "seaside", &base());
    let today = search(
        &m,
        "seaside",
        &SearchOptions {
            requires_todays_ranking: true,
            ..base()
        },
    );
    let executions = &split
        .tag_report
        .as_ref()
        .expect("first execution routed")
        .executions;
    assert_eq!(executions.len(), 2, "R7 split: two executions");
    assert!(
        executions[0].routed && !executions[1].routed,
        "R7 split: {executions:?}"
    );
    assert_eq!(
        (split.total, ids(&split)),
        (today.total, ids(&today)),
        "R7 split answer"
    );

    // R8 all words optional; R9 strictness; R10 geo.
    pair(
        "R8",
        &plain,
        &search(
            &m,
            "lamp",
            &SearchOptions {
                all_query_words_optional: true,
                ..base()
            },
        ),
    );
    let strict = search(
        &m,
        "lamp",
        &SearchOptions {
            relevancy_strictness: Some(50),
            ..base()
        },
    );
    pair("R9", &plain, &strict);
    assert_eq!(strict.total, plain.total, "R9: total equal to today's");
    let geo = GeoParams {
        around: Some(GeoPoint {
            lat: 40.0,
            lng: -70.0,
        }),
        ..Default::default()
    };
    pair(
        "R10",
        &plain,
        &search(
            &m,
            "lamp",
            &SearchOptions {
                geo: Some(&geo),
                ..base()
            },
        ),
    );

    // R12, R13, R26 arrive as the HTTP layer's request: today's ranking.
    pair(
        "R12/R13/R26 option",
        &plain,
        &search(
            &m,
            "lamp",
            &SearchOptions {
                requires_todays_ranking: true,
                ..base()
            },
        ),
    );

    // R15 typo tolerance off; R16 typo disabled on words or attributes.
    pair(
        "R15",
        &plain,
        &search(
            &m,
            "lamp",
            &SearchOptions {
                typo_tolerance: Some(false),
                ..base()
            },
        ),
    );
    for (name, settings) in [
        (
            "R16 words",
            IndexSettings {
                disable_typo_tolerance_on_words: Some(vec!["lamp".into()]),
                ..Default::default()
            },
        ),
        (
            "R16 attributes",
            IndexSettings {
                disable_typo_tolerance_on_attributes: Some(vec!["title".into()]),
                ..Default::default()
            },
        ),
    ] {
        let (_t, s) = fixture(settings, lamps()).await;
        pair(name, &plain, &search(&s, "lamp", &base()));
    }

    // R17: a prefix word over twenty letters.
    let long = "pneumonoultramicroscopic"[..21].to_string();
    let mut records = lamps();
    records[0]["title"] = json!("pneumonoultramicroscopicsilicovolcanoconiosis");
    records[1]["title"] = json!("pneumonoultramicroscop");
    let (_t, l) = fixture(IndexSettings::default(), records).await;
    pair(
        "R17",
        &search(&l, "pneumonoultramicrosc", &base()),
        &search(&l, &long, &base()),
    );

    // R18: tokenisation settings, and a decompounded query.
    let separators = IndexSettings {
        separators_to_index: "+".into(),
        ..Default::default()
    };
    let diacritics = IndexSettings {
        keep_diacritics_on_characters: "é".into(),
        ..Default::default()
    };
    let normalization = IndexSettings {
        custom_normalization: Some(
            [(
                "default".to_string(),
                [("ä".to_string(), "ae".to_string())].into_iter().collect(),
            )]
            .into_iter()
            .collect(),
        ),
        ..Default::default()
    };
    let camel = IndexSettings {
        camel_case_attributes: vec!["title".into()],
        ..Default::default()
    };
    let decompounded = IndexSettings {
        decompounded_attributes: Some(
            [("de".to_string(), vec!["title".to_string()])]
                .into_iter()
                .collect(),
        ),
        ..Default::default()
    };
    for (name, settings) in [
        ("R18 separatorsToIndex", separators),
        ("R18 keepDiacriticsOnCharacters", diacritics),
        ("R18 customNormalization", normalization),
        ("R18 camelCaseAttributes", camel),
        ("R18 decompoundedAttributes", decompounded),
    ] {
        let (_t, s) = fixture(settings, lamps()).await;
        pair(name, &plain, &search(&s, "lamp", &base()));
    }
    let german = vec!["de".to_string()];
    pair(
        "R18 decompounded query",
        &plain,
        &search(
            &m,
            "lamp",
            &SearchOptions {
                query_languages: Some(&german),
                ..base()
            },
        ),
    );

    // R19 advanced syntax; R20 optional filters; R22 distinct.
    pair(
        "R19",
        &plain,
        &search(
            &m,
            "lamp",
            &SearchOptions {
                advanced_syntax: Some(true),
                ..base()
            },
        ),
    );
    let optional = vec![vec![("brand".to_string(), "acme".to_string(), 1.0f32)]];
    pair(
        "R20",
        &plain,
        &search(
            &m,
            "lamp",
            &SearchOptions {
                optional_filter_specs: Some(&optional),
                ..base()
            },
        ),
    );
    {
        let (_t, s) = fixture(
            IndexSettings {
                attribute_for_distinct: Some("brand".into()),
                ..Default::default()
            },
            lamps(),
        )
        .await;
        pair(
            "R22",
            &plain,
            &search(
                &s,
                "lamp",
                &SearchOptions {
                    distinct: Some(1),
                    ..base()
                },
            ),
        );
    }

    // R21: a rule that pins, hides, rewrites the query or restricts attributes.
    for (name, consequence) in [
        (
            "R21 pin",
            json!({"promote": [{"objectID": "r03", "position": 0}]}),
        ),
        ("R21 hide", json!({"hide": [{"objectID": "r01"}]})),
        ("R21 rewrite", json!({"params": {"query": "lamp"}})),
        (
            "R21 restrict",
            json!({"params": {"restrictSearchableAttributes": ["title"]}}),
        ),
    ] {
        let (temp, s) = fixture(IndexSettings::default(), lamps()).await;
        std::fs::write(
            temp.path().join("t/rules.json"),
            json!([{
                "objectID": "rule",
                "conditions": [{"pattern": "lamp", "anchoring": "is"}],
                "consequence": consequence,
            }])
            .to_string(),
        )
        .unwrap();
        s.invalidate_rules_cache("t");
        pair(name, &plain, &search(&s, "lamp", &base()));
    }

    // R23: 65 string attributes, no searchableAttributes.
    let wide: Vec<Value> = (0..4)
        .map(|i| {
            let mut record = json!({"objectID": format!("w{i}")});
            for a in 0..65 {
                record[format!("a{a:02}")] = json!(format!("lamp {a}"));
            }
            record
        })
        .collect();
    let narrow: Vec<Value> = wide
        .iter()
        .map(|r| json!({"objectID": r["objectID"], "a00": "lamp"}))
        .collect();
    let (_t, w) = fixture(IndexSettings::default(), wide).await;
    let (_t2, n) = fixture(IndexSettings::default(), narrow).await;
    pair(
        "R23",
        &search(&n, "lamp", &base()),
        &search(&w, "lamp", &base()),
    );

    // R24: a 1-2 letter word whose expansion differs from its prefix flag.
    for (name, query, query_type) in [
        ("R24 prefixNone", "li", "prefixNone"),
        ("R24 prefixAll", "sh ", "prefixAll"),
    ] {
        let with = search(
            &m,
            query,
            &SearchOptions {
                query_type: Some(query_type),
                ..base()
            },
        );
        let today = search(
            &m,
            query,
            &SearchOptions {
                query_type: Some(query_type),
                requires_todays_ranking: true,
                ..base()
            },
        );
        pair(name, &search(&m, query.trim(), &base()), &with);
        assert_eq!(with.total, today.total, "{name}: nbHits equal to today's");
    }

    // R29: the fast ranker cannot prepare (sixteen key parts).
    {
        let custom: Vec<String> = (0..16).map(|i| format!("desc(price{i})")).collect();
        let (_t, s) = fixture(
            IndexSettings {
                custom_ranking: Some(custom),
                ..Default::default()
            },
            lamps(),
        )
        .await;
        pair("R29", &plain, &search(&s, "lamp", &base()));
    }

    // R31: the search's own upper bound exceeds the whole budget.
    {
        let (_t, s) = fixture(IndexSettings::default(), lamps()).await;
        let plain = search(&s, "lamp", &base());
        s.tag_budget.set_limit(
            super::tagged_route::upper_bound(&s.get_or_load("t").unwrap().reader().searcher()) - 1,
        );
        pair("R31", &plain, &search(&s, "lamp", &base()));
        assert_eq!(s.tag_budget.used(), 0);
    }
}

pub(super) fn plan(query: &str, query_type: &str) -> GlobalRankingPlan {
    let paths = vec!["title".to_string()];
    GlobalRankingPlan::new(super::Stage2RankingContext {
        query_text: query,
        searchable_paths: &paths,
        settings: None,
        synonym_store: None,
        plural_map: None,
        query_type,
        optional_filter_groups: None,
        sum_or_filters_scores: false,
        exact_on_single_word_query: "attribute",
        disable_exact_on_attributes: &[],
        custom_normalization: &[],
        keep_diacritics_on_characters: "",
        camel_case_attributes: &[],
        all_query_words_optional: false,
        relevancy_strictness: None,
        min_proximity: None,
    })
}

fn facts(token: &str, prefix: bool) -> RouteFacts {
    RouteFacts {
        variants: 1,
        tokens: vec![token.to_string()],
        prefixes: vec![prefix],
        query_type: "prefixLast".into(),
        typo_tolerance: true,
        ..Default::default()
    }
}

/// R4 and R30 cannot be reached through a request once R3 takes CJK: the
/// parser and the ranker split alike. They are rows of the route function.
#[test]
fn route_function_rows() {
    assert_eq!(
        todays_path(&facts("lamp", true), &plan("lamp", "prefixLast")),
        None
    );
    assert_eq!(
        todays_path(&facts("lamp", true), &plan("", "prefixLast")),
        Some(TodaysPath::RankerTerms),
        "R4: ranker terms []"
    );
    assert_eq!(
        todays_path(&facts("lamp", true), &plan("lamb", "prefixLast")),
        Some(TodaysPath::RankerTerms),
        "R4: another token"
    );
    assert_eq!(
        todays_path(&facts("lamp", true), &plan("lamp", "prefixNone")),
        Some(TodaysPath::PrefixFlag),
        "R30: parser prefix, ranker not"
    );
}

fn every_and_rare() -> Vec<Value> {
    (0..400)
        .map(|i| {
            json!({
                "objectID": format!("e{i:03}"),
                "title": if i == 7 { "lamp zephyrus".to_string() } else { format!("lamp {i}") },
                "body": "common words here",
            })
        })
        .collect()
}

/// Test 8: the budget returns to zero after success, after an error inside
/// the route and after a state dropped unfinished; a word on every record
/// builds dense tags and a rare word sparse ones. Tags are built only when
/// count, then rank falls back: it is off here.
#[tokio::test]
async fn tag_budget_returns_to_zero_and_reports_layouts() {
    let (_t, m) = fixture(IndexSettings::default(), every_and_rare()).await;
    super::count_rank::OFF.with(|off| off.set(true));
    let every = search(&m, "lamp", &base());
    let execution = every.tag_report.as_ref().unwrap().executions[0];
    assert!(execution.routed && execution.dense > 0, "{execution:?}");
    assert_eq!(m.tag_budget.used(), 0, "after success");
    let rare = search(&m, "zephyrus", &base());
    let execution = rare.tag_report.as_ref().unwrap().executions[0];
    assert!(
        execution.sparse > 0 && execution.dense == 0,
        "{execution:?}"
    );
    assert_eq!(rare.total, 1);
    assert_eq!(m.tag_budget.used(), 0);
    super::count_rank::OFF.with(|off| off.set(false));

    super::tagged_word::FAIL_PLAN.with(|fail| fail.set(true));
    let failed = m.search_with_options("t", "lamp", &base());
    super::tagged_word::FAIL_PLAN.with(|fail| fail.set(false));
    assert!(failed.is_err());
    assert_eq!(m.tag_budget.used(), 0, "after an error inside the route");

    let budget = Arc::new(crate::index::tag_budget::TagBudget::with_limit(1 << 20));
    let charge = budget.charge(4096, std::time::Duration::ZERO).unwrap();
    let state = super::tagged_word::TagState::new(
        super::tagged_word::WordSpec::for_tests("lamp"),
        super::tagged_word::TagConfig::default(),
    );
    state.hold(Some(charge), None);
    assert_eq!(budget.used(), 4096);
    drop(state);
    assert_eq!(budget.used(), 0, "after a state dropped unfinished");
}

/// Test 8: a waiter proceeds when the holder releases while it waits, and
/// otherwise the search answers 503 with `Retry-After: 1` after the wait.
/// No real-time window: the holder releases only once the waiter is
/// waiting (under a wait no runner outlasts), and the 503 arm's holder
/// never releases.
#[tokio::test]
async fn tag_budget_wait_is_bounded_then_503() {
    let (_t, m) = fixture(IndexSettings::default(), every_and_rare()).await;
    let limit = m.tag_budget.limit();
    let blocker = m
        .tag_budget
        .charge(limit, std::time::Duration::ZERO)
        .unwrap();
    m.tag_budget.set_wait(std::time::Duration::from_secs(600));
    let budget = Arc::clone(&m.tag_budget);
    let released = std::thread::spawn(move || {
        while budget.waiting() == 0 {
            std::thread::yield_now();
        }
        drop(blocker);
    });
    let waited = search(&m, "lamp", &base());
    released.join().unwrap();
    assert!(routed(&waited));
    assert_eq!(m.tag_budget.exhausted_searches(), 0);

    m.tag_budget.set_wait(crate::index::tag_budget::CHARGE_WAIT);
    let _held = m
        .tag_budget
        .charge(limit, std::time::Duration::ZERO)
        .unwrap();
    let started = std::time::Instant::now();
    let error = m.search_with_options("t", "lamp", &base()).unwrap_err();
    assert!(started.elapsed() >= crate::index::tag_budget::CHARGE_WAIT);
    assert!(matches!(
        error,
        crate::error::FlapjackError::SearchBudgetExhausted
    ));
    assert_eq!(error.status_code().as_u16(), 503);
    assert_eq!(error.retry_after(), Some(std::time::Duration::from_secs(1)));
    assert_eq!(m.tag_budget.exhausted_searches(), 1);
}

/// B2: one multi-query request whose bounds sum past the budget: its
/// sub-searches queue behind each other, and every answer is today's.
#[tokio::test]
async fn multi_query_over_the_budget_completes_with_every_answer_correct() {
    let (_t, m) = fixture(IndexSettings::default(), every_and_rare()).await;
    let bound = super::tagged_route::upper_bound(&m.get_or_load("t").unwrap().reader().searcher());
    // Two bounds never fit at once; eight of them sum far past the budget.
    m.tag_budget.set_limit(bound + bound / 2);
    let group = Arc::new(crate::index::tag_budget::TagFanOut::new());
    let queries = [
        "lamp", "zephyrus", "common", "words", "lamp", "here", "lamps", "commons",
    ];
    let answers: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = queries
            .iter()
            .map(|query| {
                let (m, group) = (&m, &group);
                scope.spawn(move || {
                    let opts = SearchOptions {
                        tag_fan_out: Some(group),
                        ..base()
                    };
                    m.search_with_options("t", query, &opts).unwrap()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(group.running(), 0);
    assert_eq!(m.tag_budget.used(), 0);
    for (query, answer) in queries.iter().zip(&answers) {
        let today = search(
            &m,
            query,
            &SearchOptions {
                requires_todays_ranking: true,
                ..base()
            },
        );
        assert!(routed(answer), "{query}");
        assert_eq!(
            (answer.total, ids(answer)),
            (today.total, ids(&today)),
            "{query}"
        );
    }
}

/// Test 7, route half: an unstamped index, then stamped records, then a
/// merge are not routed and answer as today; once every record is
/// rewritten and merged, the index is routed.
#[tokio::test]
async fn unstamped_segments_keep_todays_path_until_fully_stamped() {
    use crate::index::manager::recovery::tag_writer_tests::{segment_stamps, write_unstamped};
    let records = lamps();
    let temp = tempfile::TempDir::new().unwrap();
    let m = IndexManager::new(temp.path());
    m.create_tenant("t").unwrap();
    let index = m.get_or_load("t").unwrap();
    let today = SearchOptions {
        requires_todays_ranking: true,
        ..base()
    };
    let check = |step: &str, expect_routed: bool| {
        let new = search(&m, "lamp", &base());
        let old = search(&m, "lamp", &today);
        assert_eq!(routed(&new), expect_routed, "{step}");
        assert_eq!((new.total, ids(&new)), (old.total, ids(&old)), "{step}");
    };
    let unstamped_count = || {
        m.tag_budget
            .todays_path_counts()
            .into_iter()
            .find(|(reason, _)| reason == "Unstamped")
            .map(|(_, count)| count)
    };
    write_unstamped(&index, &records[..6], None);
    let before = unstamped_count();
    check("unstamped", false);
    // `check` runs one search that the route sees and one it does not.
    assert_eq!(unstamped_count(), before.map(|count| count + 1));
    let docs = records[6..]
        .iter()
        .map(|r| Document::from_json(r).unwrap())
        .collect();
    m.add_documents_sync("t", docs).await.unwrap();
    assert_eq!(segment_stamps(&index), vec![false, true]);
    check("unstamped and stamped segments", false);
    m.compact_index_sync("t").await.unwrap();
    assert_eq!(segment_stamps(&index), vec![false]);
    check("merged", false);
    let docs = records
        .iter()
        .map(|r| Document::from_json(r).unwrap())
        .collect();
    m.add_documents_sync("t", docs).await.unwrap();
    m.compact_index_sync("t").await.unwrap();
    assert_eq!(segment_stamps(&index), vec![true]);
    check("fully stamped", true);
}

/// The stamp check counts live records only: old records merged beside
/// stamped ones and then re-saved stay in the segment as deleted records,
/// under the re-merge line, and must not keep the index on today's path.
#[tokio::test]
async fn deleted_unstamped_records_do_not_keep_todays_path() {
    use crate::index::manager::recovery::tag_writer_tests::write_unstamped;
    let records = every_and_rare();
    let temp = tempfile::TempDir::new().unwrap();
    let m = IndexManager::new(temp.path());
    m.create_tenant("t").unwrap();
    let index = m.get_or_load("t").unwrap();
    write_unstamped(&index, &records[..20], None);
    let to_docs = |records: &[Value]| {
        records
            .iter()
            .map(|r| Document::from_json(r).unwrap())
            .collect()
    };
    m.add_documents_sync("t", to_docs(&records[20..]))
        .await
        .unwrap();
    m.compact_index_sync("t").await.unwrap();
    m.add_documents_sync("t", to_docs(&records[..20]))
        .await
        .unwrap();
    index.reload().unwrap().build();
    let searcher = index.reader().searcher();
    assert!(
        searcher
            .segment_readers()
            .iter()
            .any(|reader| reader.num_deleted_docs() == 20 && reader.num_docs() == 380),
        "the merged segment must still hold the 20 deleted old records"
    );
    let new = search(&m, "lamp", &base());
    let old = search(
        &m,
        "lamp",
        &SearchOptions {
            requires_todays_ranking: true,
            ..base()
        },
    );
    assert!(routed(&new), "every live record is stamped");
    assert_eq!((new.total, ids(&new)), (old.total, ids(&old)));
}

/// Test 7: customer attributes named like the tag keys change no route and
/// no rank.
#[tokio::test]
async fn attributes_named_like_tag_keys_change_no_route_and_no_rank() {
    let named: Vec<Value> = lamps()
        .into_iter()
        .enumerate()
        .map(|(i, mut record)| {
            if i % 2 == 0 {
                record["\u{2}alone"] = json!({"title": "zzz"});
                record["\u{2}tags"] = json!("yyy");
            }
            record
        })
        .collect();
    let (_t, plain) = fixture(IndexSettings::default(), lamps()).await;
    let (_t2, odd) = fixture(IndexSettings::default(), named).await;
    for query in ["lamp", "lam", "cat", "seaside", "red"] {
        let a = search(&plain, query, &base());
        let b = search(&odd, query, &base());
        assert_eq!(routed(&a), routed(&b), "{query}");
        assert_eq!((a.total, ids(&a)), (b.total, ids(&b)), "{query}");
    }
}

/// The facet cache key carries the route: a second identical routed search
/// reads the routed entry; a routed entry never answers today's path, and
/// today's entry never answers a routed search.
#[tokio::test]
async fn facet_cache_entries_follow_the_route() {
    use crate::index::manager::search_phases::ROUTED_FACET_CACHE_READS;
    let (_t, m) = fixture(
        IndexSettings {
            attributes_for_faceting: vec!["brand".into()],
            ..Default::default()
        },
        lamps(),
    )
    .await;
    let facets = [crate::types::FacetRequest {
        field: "brand".into(),
        path: "/brand".into(),
        value_query: None,
    }];
    let with_facets = SearchOptions {
        facets: Some(&facets),
        ..base()
    };
    let today_opts = SearchOptions {
        requires_todays_ranking: true,
        ..with_facets
    };
    let keys = |m: &IndexManager| -> Vec<bool> {
        let mut tagged: Vec<bool> = m.facet_cache.iter().map(|e| e.key().is_tagged()).collect();
        tagged.sort();
        tagged
    };
    let reads = || ROUTED_FACET_CACHE_READS.with(|reads| reads.get());
    let counts = |r: &SearchResult| -> Vec<(String, String, u64)> {
        let mut all: Vec<_> = r
            .facets
            .iter()
            .flat_map(|(f, values)| {
                values
                    .iter()
                    .map(move |v| (f.clone(), v.path.clone(), v.count))
            })
            .collect();
        all.sort();
        all
    };

    let start = reads();
    let first = search(&m, "lamp", &with_facets);
    assert!(routed(&first));
    assert_eq!(keys(&m), vec![true]);
    assert_eq!(reads(), start, "the first routed search counts");
    let second = search(&m, "lamp", &with_facets);
    assert!(routed(&second));
    assert_eq!(reads(), start + 1, "the second reads the routed entry");
    assert_eq!(counts(&second), counts(&first));
    assert!(!counts(&first).is_empty());

    let today = search(&m, "lamp", &today_opts);
    assert!(!routed(&today));
    assert_eq!(
        reads(),
        start + 1,
        "today's path never reads the routed entry"
    );
    assert_eq!(keys(&m), vec![false, true]);
    assert_eq!(counts(&first), counts(&today));

    m.invalidate_facet_cache("t");
    search(&m, "lamp", &today_opts);
    assert_eq!(keys(&m), vec![false]);
    let routed_after_today = search(&m, "lamp", &with_facets);
    assert!(routed(&routed_after_today));
    assert_eq!(
        reads(),
        start + 1,
        "today's entry never answers a routed search"
    );
    assert_eq!(keys(&m), vec![false, true]);
}

/// Test 5: 20 search threads while one writer adds, updates, deletes and
/// commits, then merges. A comparison counts only when both paths ran on one
/// searcher generation. No real-time window: after each step the writer
/// waits until a comparison ran on that step's generation or a later one,
/// and after the merge until one ran on a single segment in the generation
/// read after the compaction or a later one (the fixture's own first
/// segment is single too, so an earlier comparison proves nothing).
#[test]
fn tagged_word_under_commit_and_merge() {
    #[derive(Default)]
    struct Seen {
        generations: std::collections::BTreeSet<u64>,
        routed: usize,
        // Generations compared while the searcher held one segment.
        single: std::collections::BTreeSet<u64>,
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (_t, m) = runtime.block_on(fixture(IndexSettings::default(), every_and_rare()));
    let index = m.get_or_load("t").unwrap();
    let done = std::sync::atomic::AtomicBool::new(false);
    let compared = (
        std::sync::Mutex::new(Seen::default()),
        std::sync::Condvar::new(),
    );
    // Waits for `until`; the long guard only turns a hang into a failure.
    let wait_for = |what: &str, until: &dyn Fn(&Seen) -> bool| {
        let (seen, changed) = &compared;
        let (seen, timeout) = changed
            .wait_timeout_while(
                seen.lock().unwrap(),
                std::time::Duration::from_secs(300),
                |seen| !until(seen),
            )
            .unwrap();
        assert!(
            !timeout.timed_out(),
            "{what}: generations {:?}",
            seen.generations
        );
    };
    let mut merged_at = None;
    std::thread::scope(|scope| {
        for thread in 0..20 {
            let (m, index, done, compared) = (&m, &index, &done, &compared);
            scope.spawn(move || {
                let queries = ["lamp", "zephyrus", "common", "lamps", "wordz"];
                let mut n = thread;
                while !done.load(std::sync::atomic::Ordering::Acquire) {
                    let query = queries[n % queries.len()];
                    n += 1;
                    let before = index.reader().searcher();
                    let new = search(m, query, &base());
                    let old = search(
                        m,
                        query,
                        &SearchOptions {
                            requires_todays_ranking: true,
                            ..base()
                        },
                    );
                    let after = index.reader().searcher();
                    if before.generation().generation_id() != after.generation().generation_id() {
                        continue;
                    }
                    assert_eq!((new.total, ids(&new)), (old.total, ids(&old)), "{query}");
                    let (seen, changed) = compared;
                    let mut seen = seen.lock().unwrap();
                    seen.generations.insert(before.generation().generation_id());
                    seen.routed += usize::from(routed(&new));
                    if before.segment_readers().len() == 1 {
                        seen.single.insert(before.generation().generation_id());
                    }
                    changed.notify_all();
                }
            });
        }
        let generation = || index.reader().searcher().generation().generation_id();
        for round in 0..6 {
            let docs = (0..40)
                .map(|i| {
                    let id = format!("e{:03}", (round * 37 + i) % 450);
                    Document::from_json(
                        &json!({"objectID": id, "title": format!("lamp round {round}")}),
                    )
                    .unwrap()
                })
                .collect();
            runtime.block_on(m.add_documents_sync("t", docs)).unwrap();
            let gone = (0..5).map(|i| format!("e{:03}", round * 11 + i)).collect();
            runtime
                .block_on(m.delete_documents_sync("t", gone))
                .unwrap();
            let step = generation();
            wait_for(&format!("round {round}"), &|seen| {
                seen.generations.last().is_some_and(|last| *last >= step)
            });
            if round == 4 {
                runtime.block_on(m.compact_index_sync("t")).unwrap();
                let compacted = generation();
                merged_at = Some(compacted);
                wait_for("merge", &|seen| {
                    seen.single.range(compacted..).next().is_some()
                });
            }
        }
        done.store(true, std::sync::atomic::Ordering::Release);
    });
    let seen = compared.0.lock().unwrap();
    assert!(
        seen.generations.len() >= 3,
        "generations searched: {:?}",
        seen.generations
    );
    assert!(seen.routed > 0, "no routed comparison");
    let merged_at = merged_at.expect("the compaction ran");
    assert!(
        seen.single.range(merged_at..).next().is_some(),
        "no single segment searched at or after generation {merged_at}: {:?}",
        seen.single
    );
}

/// One product in the shape of `engine/tests/search_speed/run.py`.
fn product(i: usize) -> Value {
    const WORDS: [&str; 10] = [
        "amber", "birch", "cedar", "denim", "ebony", "forest", "granite", "hazel", "indigo", "jade",
    ];
    let word = WORDS[i % WORDS.len()];
    let rare = if i % 50_000 == 7 { " zephyrus" } else { "" };
    json!({
        "objectID": i.to_string(),
        "name": format!("{word} artisan reading lamp edition {i}{rare}"),
        "brand": format!("{} studio", WORDS[(i * 7 + 3) % 10]),
        "material": format!("{} finish on recycled aluminium", WORDS[(i + 3) % 10]),
        "collection": format!("{word} workshop collection model {i}"),
        "description": format!(
            "The {word} collection brings comfortable light to a reading corner. Product {i} \
             has a hand finished shade and an adjustable solid base. Designed for everyday use \
             in a living room, bedroom or quiet workspace, this durable lamp combines careful \
             engineering with simple controls. Workshop batch {}, serial {i}.",
            i / 30
        ),
        "price": 25 + i % 500,
    })
}

fn timed_build(m: &IndexManager, tenant: &str, records: usize, stamped: bool) -> (f64, u64) {
    m.create_tenant(tenant).unwrap();
    if stamped {
        // The hosted rows rank with custom ranking, as most catalogs do.
        IndexSettings {
            custom_ranking: Some(vec!["desc(price)".into()]),
            ..Default::default()
        }
        .save(m.base_path.join(tenant).join("settings.json"))
        .unwrap();
        m.invalidate_settings_cache(tenant);
    }
    let index = m.get_or_load(tenant).unwrap();
    let started = std::time::Instant::now();
    let mut writer = index.writer().unwrap();
    for i in 0..records {
        let doc = Document::from_json(&product(i)).unwrap();
        let converted = if stamped {
            index.converter().to_tantivy(&doc, None)
        } else {
            index.converter().to_tantivy_unstamped(&doc, None)
        };
        writer.add_document(converted.unwrap()).unwrap();
    }
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    let seconds = started.elapsed().as_secs_f64();
    let bytes = walk_bytes(&m.base_path.join(tenant));
    (seconds, bytes)
}

fn walk_bytes(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| {
                    let path = entry.path();
                    if path.is_dir() {
                        walk_bytes(&path)
                    } else {
                        entry.metadata().map(|m| m.len()).unwrap_or(0)
                    }
                })
                .sum()
        })
        .unwrap_or(0)
}

fn percentile(samples: &mut [f64], p: f64) -> f64 {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    samples[((samples.len() as f64 * p).ceil() as usize).clamp(1, samples.len()) - 1]
}

/// Numbers for the pull request, not a pass/fail gate. Run on a release
/// build: `cargo test --release -p flapjack --lib tagged_word_gate_rows --
/// --ignored --nocapture`; `FLAPJACK_GATE_RECORDS` sets the corpus size.
#[test]
#[ignore]
fn tagged_word_gate_rows() {
    let records: usize = std::env::var("FLAPJACK_GATE_RECORDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(200_000);
    // The manager's task queue needs a runtime; the searches stay synchronous.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _enter = runtime.enter();
    let temp = tempfile::TempDir::new().unwrap();
    let m = IndexManager::new(temp.path());
    let (plain_seconds, plain_bytes) = timed_build(&m, "plain", records, false);
    let (tag_seconds, tag_bytes) = timed_build(&m, "t", records, true);
    let load = || {
        std::process::Command::new("sysctl")
            .args(["-n", "vm.loadavg"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    };
    println!("records {records}; load at start {}", load());
    println!("| Index | Indexing s | Size bytes |\n|---|---:|---:|");
    println!("| without marker and stamp | {plain_seconds:.1} | {plain_bytes} |");
    println!("| with marker and stamp | {tag_seconds:.1} | {tag_bytes} |");
    println!(
        "| Row | Path | alone p50 ms | alone p99 ms | 20 at once p99 ms | hits | position reads |"
    );
    println!("|---|---|---:|---:|---:|---:|---:|");
    let today = SearchOptions {
        requires_todays_ranking: true,
        ..base()
    };
    for (row, query) in [
        ("word on every record", "lamp"),
        ("two letters", "la"),
        ("one letter", "a"),
        ("rare word of 4+ letters", "zephyrus"),
        ("two common words", "reading lamp"),
        ("two words, 2-letter last", "reading la"),
        ("two words, 1-letter last", "reading l"),
        ("three common words", "reading lamp shade"),
        ("two words, last by typo", "reading lamx"),
    ] {
        for (path, opts) in [("tags", base()), ("today", today)] {
            let first = search(&m, query, &opts);
            assert_eq!(routed(&first), path == "tags", "{row} {path}");
            let mut alone: Vec<f64> = (0..30)
                .map(|_| {
                    let started = std::time::Instant::now();
                    search(&m, query, &opts);
                    started.elapsed().as_secs_f64() * 1e3
                })
                .collect();
            let mut together: Vec<f64> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..20)
                    .map(|_| {
                        let m = &m;
                        scope.spawn(move || {
                            (0..5)
                                .map(|_| {
                                    let started = std::time::Instant::now();
                                    search(m, query, &opts);
                                    started.elapsed().as_secs_f64() * 1e3
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .flat_map(|h| h.join().unwrap())
                    .collect()
            });
            println!(
                "| {row} | {path} | {:.1} | {:.1} | {:.1} | {} | {} |",
                percentile(&mut alone, 0.5),
                percentile(&mut alone, 0.99),
                percentile(&mut together, 0.99),
                first.total,
                first.tag_report.as_ref().map_or(0, |r| r
                    .executions
                    .iter()
                    .map(|e| e.position_reads)
                    .sum())
            );
        }
    }
    println!("load at end {}", load());
}

/// B1: the list-map allowance charged before planning, measured on the
/// typo walks of test corpora (the parity generator's records and the
/// product shape): the largest planned list map must sit well under it.
#[tokio::test]
async fn route_allowance_covers_the_typo_walk_map() {
    use rand::SeedableRng;
    let mut records: Vec<Value> = (0..20_000).map(product).collect();
    let mut rng = rand::rngs::StdRng::seed_from_u64(3);
    records.extend(
        (0..2_000)
            .map(|i| super::performance_tests::random_record(&mut rng, &format!("g{i}"), true)),
    );
    let (_t, m) = fixture(IndexSettings::default(), records).await;
    let mut largest = 0;
    for query in [
        "lighthousx",
        "anchxr",
        "seasidx",
        "harbxur",
        "workshxp",
        "collectixn",
        "aluminixm",
        "engineerinx",
        "comfortabxe",
        "adjustablx",
        "complemenxs",
        "illustratex",
    ] {
        let result = search(&m, query, &base());
        let execution = result.tag_report.as_ref().expect("routed").executions[0];
        largest = largest.max(execution.list_map_bytes);
    }
    println!("largest planned list map of a typo walk: {largest} bytes");
    assert!(largest > 0);
    assert!(
        largest * 8 < super::tagged_route::LIST_MAP_ALLOWANCE,
        "allowance {} leaves under 8x headroom over {largest}",
        super::tagged_route::LIST_MAP_ALLOWANCE
    );
}
