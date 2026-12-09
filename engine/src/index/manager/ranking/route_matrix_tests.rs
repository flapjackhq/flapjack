//! The routing table as a test: one case per feature that can change which
//! records match, their order or their counts, run through the full search
//! path, asserting the route every query execution took.
//!
//! A label is the ranked route (`Route::as_str`: `fast`, `static` or
//! `collector:<reason>`) when the execution reached `execute_global_ranking`,
//! otherwise `path:<execution path>` (field sort or count only). The corpus
//! holds 30 records, fewer than the 50-record search window, so a query of
//! several words also runs the under-page split/concatenation re-run, which
//! is routed again: that is the "then" in a row.
//!
//! `ROUTE_TABLE=<file> cargo test ... route_matrix` writes the table from
//! this list.
use crate::index::rules::RuleStore;
use crate::index::settings::IndexSettings;
use crate::index::synonyms::SynonymStore;
use crate::index::SearchOptions;
use crate::query::geo::{BoundingBox, GeoParams, GeoPoint};
use crate::types::{Document, FacetRequest, FieldValue, Filter, SearchResult, Sort, SortOrder};
use crate::IndexManager;
use serde_json::{json, Value};

type Run = fn(&IndexManager, &str) -> crate::error::Result<SearchResult>;

#[derive(Clone, Copy, PartialEq)]
enum Docs {
    /// 30 records: text `title` and `brand`, numeric `price`, `color`, geo.
    Text,
    /// `title` holds an array of strings in some records.
    Array,
    /// `title` holds a nested object in some records.
    Nested,
    /// `title` holds a number in some records.
    Numeric,
    /// Chinese text in `title`.
    Cjk,
    /// Some records have no text in any searchable attribute.
    NoText,
    /// Text records plus one written without an `_id` column value.
    NoId,
}

struct Case {
    feature: &'static str,
    /// Where the code reads the feature or decides the route.
    sites: &'static str,
    /// What the code does, for the table.
    note: &'static str,
    settings: fn(&mut IndexSettings),
    docs: Docs,
    /// Rules (JSON) and synonyms (JSON) stored with the index.
    rules: &'static [&'static str],
    synonyms: &'static [&'static str],
    run: Run,
    facet_table_ready: Option<bool>,
    /// One label per query execution, in order.
    expect: &'static [&'static str],
}

fn plain(_: &mut IndexSettings) {}

fn custom(settings: &mut IndexSettings) {
    settings.custom_ranking = Some(vec!["desc(price)".into()]);
}

fn search(manager: &IndexManager, tenant: &str, query: &str) -> crate::error::Result<SearchResult> {
    manager.search_with_options(tenant, query, &SearchOptions::with_limit(20))
}

fn anchor(manager: &IndexManager, tenant: &str) -> crate::error::Result<SearchResult> {
    search(manager, tenant, "anchor")
}

fn empty(manager: &IndexManager, tenant: &str) -> crate::error::Result<SearchResult> {
    search(manager, tenant, "")
}

fn empty_brand_facets(manager: &IndexManager, tenant: &str) -> crate::error::Result<SearchResult> {
    let facets = [FacetRequest {
        field: "brand".into(),
        path: "/brand".into(),
        value_query: None,
    }];
    manager.search_with_options(
        tenant,
        "",
        &SearchOptions {
            facets: Some(&facets),
            max_values_per_facet: Some(2),
            ..SearchOptions::with_limit(20)
        },
    )
}

const BASE: Case = Case {
    feature: "",
    sites: "",
    note: "",
    settings: plain,
    docs: Docs::Text,
    rules: &[],
    synonyms: &[],
    run: anchor,
    facet_table_ready: None,
    expect: &["fast"],
};

fn docs(kind: Docs) -> Vec<Value> {
    (0..30)
        .map(|i| {
            let title = match kind {
                Docs::Array if i % 3 == 0 => json!(["anchor harbor", format!("word{i}")]),
                Docs::Nested if i % 3 == 0 => json!({"main": "anchor harbor"}),
                Docs::Numeric if i % 3 == 0 => json!(i),
                Docs::Cjk => json!(format!("东京 anchor 港口 {i}")),
                Docs::NoText if i % 3 == 0 => Value::Null,
                _ => json!(format!("anchor word{i} harbor")),
            };
            let brand = ["acme", "bolt", "core"][i % 3];
            json!({
                "objectID": format!("r{i:02}"),
                "title": title,
                "brand": brand,
                "price": i,
                "color": if i % 2 == 0 { "red" } else { "blue" },
                "_geoloc": {"lat": 40.0 + i as f64 * 0.01, "lng": -73.0},
            })
        })
        .collect()
}

fn settings(case: &Case) -> IndexSettings {
    let mut settings = IndexSettings {
        searchable_attributes: Some(vec!["title".into(), "brand".into()]),
        attributes_for_faceting: vec!["brand".into(), "color".into()],
        ..Default::default()
    };
    (case.settings)(&mut settings);
    settings
}

async fn labels(
    manager: &IndexManager,
    root: &std::path::Path,
    n: usize,
    case: &Case,
) -> Vec<String> {
    let tenant = format!("case{n}");
    let facet_hold = (case.facet_table_ready == Some(false)).then(|| {
        super::prepared::hold_static_rank_builds_for_test(&format!("facet-table:{tenant}"))
    });
    manager.create_tenant(&tenant).unwrap();
    let dir = root.join(&tenant);
    settings(case).save(dir.join("settings.json")).unwrap();
    if !case.rules.is_empty() {
        let mut store = RuleStore::new();
        for rule in case.rules {
            store.insert(serde_json::from_str(rule).unwrap());
        }
        store.save(&dir.join("rules.json")).unwrap();
    }
    if !case.synonyms.is_empty() {
        let mut store = SynonymStore::new();
        for synonym in case.synonyms {
            store.insert(serde_json::from_str(synonym).unwrap());
        }
        store.save(dir.join("synonyms.json")).unwrap();
    }
    manager.invalidate_settings_cache(&tenant);
    let documents = docs(case.docs)
        .iter()
        .map(|doc| Document::from_json(doc).unwrap())
        .collect();
    manager
        .add_documents_sync(&tenant, documents)
        .await
        .unwrap();
    if case.docs == Docs::NoId {
        write_record_without_id(manager, &dir, &tenant).await;
    }
    if case.facet_table_ready == Some(true) {
        assert!(manager.wait_for_facet_table_for_test(&tenant));
    }
    let (result, reports) =
        crate::query::executor::capture_query_phase_reports(|| (case.run)(manager, &tenant));
    drop(facet_hold);
    let mut labels: Vec<String> = reports
        .iter()
        .map(|report| match report.ranking_route {
            "none" => format!("path:{}", report.execution_path),
            route => route.to_string(),
        })
        .collect();
    // A search that routes and then fails is a row too (a record without an
    // `_id` value cannot be returned); any other failure is a broken case.
    if let Err(error) = result {
        assert!(case.docs == Docs::NoId, "{}: {error}", case.feature);
        labels.push("error".into());
    }
    labels
}

/// Appends a record whose `_id` column has no value (its stored JSON keeps
/// the objectID), so that segment's `_id` column is not Full.
async fn write_record_without_id(manager: &IndexManager, dir: &std::path::Path, tenant: &str) {
    // The quiesce guard closes the tenant's writer and fences new writes
    // until it is dropped, so this test can hold the index lock.
    let quiesce = manager.quiesce_tenant(&tenant.to_string()).await.unwrap();
    {
        let index = crate::Index::open(dir).unwrap();
        let id_field = index.inner().schema().get_field("_id").unwrap();
        let document = Document::from_json(&json!({"objectID": "z99", "title": "anchor"})).unwrap();
        let full = index.converter().to_tantivy(&document, None).unwrap();
        let mut written = tantivy::TantivyDocument::new();
        for (field, value) in full.field_values() {
            if field != id_field {
                written.add_field_value(field, &tantivy::schema::OwnedValue::from(value));
            }
        }
        let mut writer = index
            .inner()
            .writer_with_num_threads(1, 31_000_000)
            .unwrap();
        writer.add_document(written).unwrap();
        writer.commit().unwrap();
    }
    drop(quiesce);
    manager.get_or_load(tenant).unwrap();
}

fn cases() -> Vec<Case> {
    vec![
        // ---- Typos
        Case {
            feature: "typoTolerance false (request)",
            sites: "hs/single_support.rs:132-138 (only false is passed); ps/building.rs typo clauses",
            note: "changes matching only",
            run: |m, t| {
                m.search_with_options(
                    t,
                    "anchr",
                    &SearchOptions {
                        typo_tolerance: Some(false),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "minWordSizefor1Typo / minWordSizefor2Typos",
            sites: "sp/search_helpers.rs (parser); rk/mod.rs GlobalRankingPlan::new",
            note: "typo tiers in the key; no route effect",
            settings: |s| {
                s.min_word_size_for_1_typo = 3;
                s.min_word_size_for_2_typos = 5;
            },
            run: |m, t| search(m, t, "anchr"),
            ..BASE
        },
        Case {
            feature: "disableTypoToleranceOnWords / OnAttributes",
            sites: "ps/building.rs typo clauses; not read by rk/",
            note: "parser only; the ranker ignores them",
            settings: |s| {
                s.disable_typo_tolerance_on_words = Some(vec!["anchor".into()]);
                s.disable_typo_tolerance_on_attributes = Some(vec!["brand".into()]);
            },
            ..BASE
        },
        Case {
            feature: "first-character typo fallback",
            sites: "ps/building.rs first-letter fallback clause",
            note: "matching only",
            run: |m, t| search(m, t, "bnchor"),
            ..BASE
        },
        Case {
            feature: "query word over 20 letters",
            sites: "ps/building.rs MAX_INDEXED_PREFIX_CHARS (prefix-eligible words only)",
            note: "matching only",
            run: |m, t| search(m, t, "anchorwordharborlongerthantwentyletters"),
            expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "queryType prefixNone",
            sites: "sp/mod.rs queryType; rk/mod.rs prefix_eligible",
            note: "matching and typo tiers",
            run: |m, t| {
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        query_type: Some("prefixNone"),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            ..BASE
        },
        Case {
            feature: "queryType prefixAll",
            sites: "sp/mod.rs queryType; rk/mod.rs prefix_eligible",
            note: "matching and typo tiers",
            run: |m, t| {
                m.search_with_options(
                    t,
                    "anch harb",
                    &SearchOptions {
                        query_type: Some("prefixAll"),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "exactOnSingleWordQuery word",
            sites: "sp/mod.rs; rk/criteria.rs exact",
            note: "exact criterion only",
            run: |m, t| {
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        exact_on_single_word_query: Some("word"),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            ..BASE
        },
        Case {
            feature: "alternativesAsExact (settings)",
            sites: "rk/mod.rs build_term_alternatives",
            note: "exact criterion only",
            settings: |s| s.alternatives_as_exact = vec!["ignorePlurals".into()],
            ..BASE
        },
        Case {
            feature: "request alternativesAsExact",
            sites: "flapjack-http/src/dto.rs: validated, never passed to the engine",
            note: "ignored; the engine reads only the setting",
            ..BASE
        },
        Case {
            feature: "advancedSyntax quoted phrase",
            sites: "sp/search_helpers.rs advanced syntax; ps/building.rs phrase",
            note: "matching only",
            run: |m, t| {
                m.search_with_options(
                    t,
                    "\"anchor word1\"",
                    &SearchOptions {
                        advanced_syntax: Some(true),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "advancedSyntax exclusion",
            sites: "ps/building.rs exclusion clause",
            note: "a MustNot clause: the query is not all-matches",
            run: |m, t| {
                m.search_with_options(
                    t,
                    "anchor -word1",
                    &SearchOptions {
                        advanced_syntax: Some(true),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "advancedSyntaxFeatures",
            sites: "sp/search_helpers.rs advanced_syntax_features",
            note: "decides whether phrase or exclusion applies",
            run: |m, t| {
                let features = vec!["exactPhrase".to_string()];
                m.search_with_options(
                    t,
                    "anchor -word1",
                    &SearchOptions {
                        advanced_syntax: Some(true),
                        advanced_syntax_features: Some(&features),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "synonyms, one-word",
            sites: "sp/mod.rs synonym expansion; sp/query_execution.rs one execution per variant",
            note: "the variants run as one query",
            synonyms: &[r#"{"type":"synonym","objectID":"s1","synonyms":["anchor","mooring"]}"#],
            ..BASE
        },
        Case {
            feature: "synonyms, multi-word",
            sites: "sp/mod.rs synonym expansion",
            note: "the variants run as one query",
            synonyms: &[r#"{"type":"synonym","objectID":"s2","synonyms":["anchor harbor","dock"]}"#],
            run: |m, t| search(m, t, "anchor harbor"),
expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "enableSynonyms false",
            sites: "sp/mod.rs enable_synonyms",
            note: "no variants",
            synonyms: &[r#"{"type":"synonym","objectID":"s1","synonyms":["anchor","mooring"]}"#],
            run: |m, t| {
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        enable_synonyms: Some(false),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            ..BASE
        },
        Case {
            feature: "ignorePlurals",
            sites: "sp/plural_expansion.rs; ps/building.rs plural forms",
            note: "matching; plural forms in the exact criterion",
            settings: |s| s.ignore_plurals = crate::query::plurals::IgnorePluralsValue::All,
            run: |m, t| search(m, t, "anchors"),
            ..BASE
        },
        Case {
            feature: "removeStopWords, queryLanguages",
            sites: "sp/mod.rs stop-word removal",
            note: "routed on the words left",
            settings: |s| {
                s.remove_stop_words = crate::query::stopwords::RemoveStopWordsValue::All;
                s.query_languages = vec!["en".into()];
            },
            run: |m, t| search(m, t, "the anchor"),
            ..BASE
        },
        Case {
            feature: "indexLanguages (stemming)",
            sites: "sp/search_helpers.rs stemmer; src/index/mod.rs tokenizers",
            note: "index tokens only",
            settings: |s| s.index_languages = vec!["en".into()],
            run: |m, t| search(m, t, "anchoring"),
            expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "query decompounding",
            sites: "sp/mod.rs decompound_query",
            note: "the query parts are searched",
            settings: |s| s.query_languages = vec!["de".into()],
            run: |m, t| {
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        decompound_query: Some(true),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            ..BASE
        },
        Case {
            feature: "decompoundedAttributes (index time)",
            sites: "src/index/document.rs decompound expansion",
            note: "index tokens only; the ranker reads raw values",
            settings: |s| {
                s.decompounded_attributes =
                    Some([("de".to_string(), vec!["title".to_string()])].into());
            },
            ..BASE
        },
        Case {
            feature: "similarQuery, one word",
            sites: "hs/single_support.rs similarQuery: prefixNone, stop words, all words optional",
            note: "the Words part joins the key",
            run: |m, t| {
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        query_type: Some("prefixNone"),
                        all_query_words_optional: true,
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            ..BASE
        },
        Case {
            feature: "similarQuery, several words",
            sites: "hs/single_support.rs similarQuery; rk/fast.rs complex text",
            note: "the several-word text key",
            run: |m, t| {
                m.search_with_options(
                    t,
                    "anchor harbor word1",
                    &SearchOptions {
                        query_type: Some("prefixNone"),
                        all_query_words_optional: true,
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "optionalWords",
            sites: "src/index/settings.rs: stored only",
            note: "no read in search",
            settings: |s| s.optional_words = vec!["harbor".into()],
            run: |m, t| search(m, t, "anchor harbor"),
expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "removeWordsIfNoResults lastWords",
            sites: "mgr/search.rs; sp/mod.rs reruns",
            note: "each rerun is routed afresh",
            run: |m, t| {
                m.search_with_options(
                    t,
                    "anchor zzzz",
                    &SearchOptions {
                        remove_words_if_no_results: Some("lastWords"),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            expect: &["fast", "fast"],
            ..BASE
        },
        Case {
            feature: "empty query, no formula",
            sites: "sp/mod.rs default objectID sort",
            note: "field sort by objectID",
            run: empty,
            expect: &["path:sort_fast"],
            ..BASE
        },
        Case {
            feature: "empty query, customRanking",
            sites: "ex/ranking.rs Route::Static",
            note: "the cached static order",
            settings: custom,
            run: empty,
            expect: &["static"],
            ..BASE
        },
        Case {
            feature: "empty query, customRanking, filter",
            sites: "rk/route.rs: not all-matches",
            note: "a static-only key on the fast collector",
            settings: custom,
            run: |m, t| {
                let filter = Filter::Equals {
                    field: "brand".into(),
                    value: FieldValue::Text("acme".into()),
                };
                m.search_with_options(
                    t,
                    "",
                    &SearchOptions {
                        filter: Some(&filter),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            ..BASE
        },
        Case {
            feature: "empty query with geo",
            sites: "sp/mod.rs (no default sort with geo); rk/route.rs geo",
            note: "no default sort; the plan has geo",
            run: |m, t| {
                let geo = GeoParams {
                    around: Some(GeoPoint { lat: 40.0, lng: -73.0 }),
                    ..Default::default()
                };
                m.search_with_options(
                    t,
                    "",
                    &SearchOptions {
                        geo: Some(&geo),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            expect: &["collector:geo"],
            ..BASE
        },
        Case {
            feature: "several query words",
            sites: "rk/fast.rs complex text",
            note: "the several-word text key",
            run: |m, t| search(m, t, "anchor harbor"),
expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "more than 32 words",
            sites: "rk/route.rs MAX_TERMS",
            note: "the stored-record collector",
            run: |m, t| search(m, t, &["anchor"; 33].join(" ")),
            expect: &["collector:too_many_words"],
            ..BASE
        },
        Case {
            feature: "one-letter word",
            sites: "ps/building.rs short placeholder; ex/mod.rs expansion",
            note: "matching only",
            run: |m, t| search(m, t, "a"),
            ..BASE
        },
        Case {
            feature: "two-letter word, also as the last of several",
            sites: "ps/building.rs short placeholder",
            note: "matching only",
            run: |m, t| search(m, t, "harbor an"),
expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "split / concatenated alternatives (second run)",
            sites: "sp/query_execution.rs under-page re-run",
            note: "fewer hits than the window: alternatives appended, executed again",
            run: |m, t| search(m, t, "anchorword1"),
            expect: &["fast", "fast"],
            ..BASE
        },
        Case {
            feature: "two-word query whose last word splits",
            sites: "sp/query_execution.rs structured split; ps/building.rs phrase",
            note: "the two halves are adjacent exact words; one original and one added execution",
            run: |m,t| {
                let result=search(m,t,"harbor anchorword1")?;
                assert_eq!(result.total,1);
                Ok(result)
            },
            expect: &["fast","fast"],
            ..BASE
        },
        // ---- Text normalisation
        Case {
            feature: "camelCaseAttributes",
            sites: "src/index/document.rs camel-case split; rk/mod.rs",
            note: "index tokens and the ranker's tokeniser",
            settings: |s| s.camel_case_attributes = vec!["title".into()],
            ..BASE
        },
        Case {
            feature: "customNormalization, keepDiacriticsOnCharacters",
            sites: "sp/mod.rs normalisation; rk/mod.rs",
            note: "index tokens and the ranker's tokeniser",
            settings: |s| s.keep_diacritics_on_characters = "é".into(),
            ..BASE
        },
        Case {
            feature: "separatorsToIndex",
            sites: "sp/search_helpers.rs; ps/mod.rs",
            note: "index tokens; the ranker ignores separators",
            settings: |s| s.separators_to_index = "#".into(),
            ..BASE
        },
        Case {
            feature: "CJK text",
            sites: "ps/mod.rs CJK split; src/index/mod.rs (empty indexLanguages counts as CJK)",
            note: "the parser splits single characters",
            docs: Docs::Cjk,
            run: |m, t| search(m, t, "东京"),
            ..BASE
        },
        // ---- Searchable attributes
        Case {
            feature: "searchableAttributes order, unordered()",
            sites: "sp/mod.rs; rk/mod.rs attribute configs",
            note: "attribute criterion",
            settings: |s| {
                s.searchable_attributes = Some(vec!["unordered(title)".into(), "brand".into()])
            },
            ..BASE
        },
        Case {
            feature: "no searchableAttributes set",
            sites: "rk/criteria.rs drops the attribute criterion",
            note: "fewer key parts",
            settings: |s| s.searchable_attributes = None,
            ..BASE
        },
        Case {
            feature: "restrictSearchableAttributes (request)",
            sites: "sp/mod.rs restricted paths reach the ranker",
            note: "the ranker gets the restricted list",
            run: |m, t| {
                let attrs = vec!["title".to_string()];
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        restrict_searchable_attrs: Some(&attrs),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            ..BASE
        },
        Case {
            feature: "array text attribute, one word",
            sites: "rk/tagged_route.rs decide; rk/fast.rs prepare_tagged",
            note: "the tag route opens no text column, so the fast key ranks it",
            docs: Docs::Array,
            ..BASE
        },
        Case {
            feature: "array text attribute, two words",
            sites: "rk/tagged_route.rs decide; rk/fast_text.rs searchable_text_columns (multivalued)",
            note: "the words rank from tags; no indexed join or split exists, so there is no second run",
            docs: Docs::Array,
            run: |m, t| search(m, t, "anchor harbor"),
            expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "nested text attribute, one word",
            sites: "rk/tagged_route.rs decide; rk/fast.rs prepare_tagged",
            note: "the tag route opens no text column, so the fast key ranks it",
            docs: Docs::Nested,
            ..BASE
        },
        Case {
            feature: "nested text attribute, two words",
            sites: "rk/tagged_route.rs decide; rk/fast_text.rs searchable_text_columns (subpaths)",
            note: "the words rank from tags; no indexed join or split exists, so there is no second run",
            docs: Docs::Nested,
            run: |m, t| search(m, t, "anchor harbor"),
            expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "numbers or booleans in a searchable attribute, one word",
            sites: "rk/tagged_route.rs decide; rk/fast.rs prepare_tagged",
            note: "the tag route opens no text column, so the fast key ranks it",
            docs: Docs::Numeric,
            ..BASE
        },
        Case {
            feature: "numbers or booleans in a searchable attribute, two words",
            sites: "rk/tagged_route.rs decide; rk/fast_text.rs searchable_text_columns (non-text column)",
            note: "the words rank from tags; no indexed join or split exists, so there is no second run",
            docs: Docs::Numeric,
            run: |m, t| search(m, t, "anchor harbor"),
            expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "array attribute, existing joined word",
            sites: "sp/query_execution.rs explicit second-run refusal; rk/fast_text.rs searchable columns",
            note: "a nchor joins to indexed anchor; the second run must retain the stored-record collector",
            docs: Docs::Array,
            run: |m, t| search(m, t, "a nchor"),
            expect: &["collector:searchable_columns", "collector:searchable_columns"],
            ..BASE
        },
        Case {
            feature: "nested attribute, existing joined word",
            sites: "sp/query_execution.rs explicit second-run refusal; rk/fast_text.rs searchable columns",
            note: "a nchor joins to indexed anchor; the second run must retain the stored-record collector",
            docs: Docs::Nested,
            run: |m, t| search(m, t, "a nchor"),
            expect: &["collector:searchable_columns", "collector:searchable_columns"],
            ..BASE
        },
        Case {
            feature: "numeric attribute, existing joined word",
            sites: "sp/query_execution.rs explicit second-run refusal; rk/fast_text.rs searchable columns",
            note: "a nchor joins to indexed anchor; the second run must retain the stored-record collector",
            docs: Docs::Numeric,
            run: |m, t| search(m, t, "a nchor"),
            expect: &["collector:searchable_columns", "collector:searchable_columns"],
            ..BASE
        },
        Case {
            feature: "record with no text in any searchable attribute",
            sites: "rk/mod.rs; rk/fast.rs untagged record read from the store",
            note: "read from its stored record, on the fast route",
            docs: Docs::NoText,
            ..BASE
        },
        Case {
            feature: "attributeCriteriaComputedByMinProximity, minProximity",
            sites: "rk/mod.rs plan; rk/criteria.rs",
            note: "key values only",
            settings: |s| {
                s.attribute_criteria_computed_by_min_proximity = Some(true);
                s.min_proximity = Some(2);
            },
            run: |m, t| search(m, t, "anchor harbor"),
expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "disableExactOnAttributes",
            sites: "sp/mod.rs; rk/criteria.rs exact",
            note: "exact criterion only",
            settings: |s| s.disable_exact_on_attributes = Some(vec!["title".into()]),
            ..BASE
        },
        // ---- Filters
        Case {
            feature: "filters, facetFilters, numericFilters, tagFilters",
            sites: "flapjack-http dto filter parsing; ex/mod.rs apply_filter",
            note: "Tantivy matches; counts from the masked pass",
            run: |m, t| {
                let filter = Filter::GreaterThan {
                    field: "price".into(),
                    value: FieldValue::Integer(10),
                };
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        filter: Some(&filter),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            ..BASE
        },
        Case {
            feature: "optionalFilters, sumOrFiltersScores",
            sites: "hs/single_support.rs; rk/fast.rs Filters part; POST re-sort hs/transforms.rs -> hs/reranking.rs (skipped for interleaving, hybrid, geo; overrides a request sort)",
            note: "the Filters part on the fast key; the HTTP layer re-sorts the window afterwards",
            run: |m, t| {
                let groups = vec![vec![("brand".to_string(), "acme".to_string(), 1.0)]];
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        optional_filter_specs: Some(&groups),
                        sum_or_filters_scores: true,
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            ..BASE
        },
        // ---- Geo
        Case {
            feature: "aroundLatLng (and aroundLatLngViaIP when the lookup succeeds)",
            sites: "src/query/geo.rs has_geo_filter; rk/route.rs geo",
            note: "the stored-record collector",
            run: |m, t| {
                let geo = GeoParams {
                    around: Some(GeoPoint { lat: 40.0, lng: -73.0 }),
                    ..Default::default()
                };
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        geo: Some(&geo),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            expect: &["collector:geo"],
            ..BASE
        },
        Case {
            feature: "insideBoundingBox / insidePolygon",
            sites: "src/query/geo.rs has_geo_filter; rk/route.rs geo",
            note: "the stored-record collector",
            run: |m, t| {
                let geo = GeoParams {
                    bounding_boxes: vec![BoundingBox {
                        p1_lat: 41.0,
                        p1_lng: -74.0,
                        p2_lat: 39.0,
                        p2_lng: -72.0,
                    }],
                    ..Default::default()
                };
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        geo: Some(&geo),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            expect: &["collector:geo"],
            ..BASE
        },
        Case {
            feature: "aroundRadius / aroundPrecision without a point",
            sites: "src/query/geo.rs has_geo_filter is false",
            note: "routes nothing",
            run: |m, t| {
                let geo = GeoParams {
                    around_radius: Some(crate::query::geo::AroundRadius::Meters(1000)),
                    ..Default::default()
                };
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        geo: Some(&geo),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            ..BASE
        },
        // ---- Formula
        Case {
            feature: "relevancyStrictness other than 100 (request or virtual replica)",
            sites: "hs/single_support.rs (request, then replica override); rk/route.rs strictness",
            note: "the stored-record collector with two scalar passes",
            run: |m, t| {
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        relevancy_strictness: Some(50),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            expect: &["collector:strictness"],
            ..BASE
        },
        Case {
            feature: "request sort, with query text",
            sites: "sp/search_helpers.rs (no plan); ex/sorting.rs",
            note: "relevance-first field sort",
            run: |m, t| {
                let sort = Sort::ByField {
                    field: "price".into(),
                    order: SortOrder::Asc,
                };
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        sort: Some(&sort),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            expect: &["path:sort_fallback"],
            ..BASE
        },
        Case {
            feature: "request sort, empty query",
            sites: "sp/search_helpers.rs (no plan); ex/sorting.rs",
            note: "field sort",
            run: |m, t| {
                let sort = Sort::ByField {
                    field: "price".into(),
                    order: SortOrder::Asc,
                };
                m.search_with_options(
                    t,
                    "",
                    &SearchOptions {
                        sort: Some(&sort),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            expect: &["path:sort_fast"],
            ..BASE
        },
        Case {
            feature: "replica, standard",
            sites: "flapjack-http replicas.rs: its own index and ranking",
            note: "routed by its own settings",
            settings: |s| s.ranking = Some(vec!["desc(price)".into(), "typo".into()]),
            ..BASE
        },
        Case {
            feature: "reordered ranking, asc(x)/desc(x), customRanking",
            sites: "rk/criteria.rs; rk/fast.rs key in formula order",
            note: "static parts on the fast key",
            settings: custom,
            ..BASE
        },
        Case {
            feature: "16 or more key parts",
            sites: "rk/route.rs KEY_WIDTH",
            note: "the stored-record collector",
            settings: |s| {
                s.custom_ranking = Some((0..14).map(|i| format!("desc(f{i})")).collect());
            },
            expect: &["collector:key_too_wide"],
            ..BASE
        },
        // ---- Rules
        Case {
            feature: "pin, hide, filterPromotes",
            sites: "ex/rules.rs; sp/mod.rs (window widened by hides)",
            note: "after ranking",
            rules: &[
                r#"{"objectID":"pin","conditions":[{"pattern":"anchor","anchoring":"contains"}],"consequence":{"promote":[{"objectID":"r05","position":0}],"hide":[{"objectID":"r01"}]}}"#,
            ],
            ..BASE
        },
        Case {
            feature: "pins or hides at limit 0",
            sites: "sp/mod.rs count_ordinary_rule_effects cancels count-only",
            note: "a ranked execution: the window is at least 50 (sp/search_helpers.rs build_execution_limits)",
            rules: &[
                r#"{"objectID":"hide","conditions":[{"pattern":"anchor","anchoring":"contains"}],"consequence":{"hide":[{"objectID":"r01"}]}}"#,
            ],
            run: |m, t| m.search_with_options(t, "anchor", &SearchOptions::with_limit(0)),
            expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "rule filters, automatic facet filters",
            sites: "mgr/query.rs rule params",
            note: "as request filters",
            rules: &[
                r#"{"objectID":"flt","conditions":[{"pattern":"anchor","anchoring":"contains"}],"consequence":{"params":{"filters":"brand:acme"}}}"#,
            ],
            ..BASE
        },
        Case {
            feature: "rule boosts (optional filters)",
            sites: "mgr/query.rs rule optionalFilters",
            note: "as optionalFilters",
            rules: &[
                r#"{"objectID":"opt","conditions":[{"pattern":"anchor","anchoring":"contains"}],"consequence":{"params":{"optionalFilters":["brand:acme"]}}}"#,
            ],
            ..BASE
        },
        Case {
            feature: "rule query rewrite",
            sites: "src/index/rules/evaluation.rs; the empty-query sort reads the text before the rewrite (sp/mod.rs)",
            note: "routed on the rewritten query",
            rules: &[
                r#"{"objectID":"rw","conditions":[{"pattern":"mooring","anchoring":"is"}],"consequence":{"params":{"query":"anchor"}}}"#,
            ],
            run: |m, t| search(m, t, "mooring"),
            ..BASE
        },
        Case {
            feature: "rule geo",
            sites: "sp/mod.rs rule around overrides",
            note: "as request geo",
            rules: &[
                r#"{"objectID":"geo","conditions":[{"pattern":"anchor","anchoring":"contains"}],"consequence":{"params":{"aroundLatLng":"40.0,-73.0"}}}"#,
            ],
            expect: &["collector:geo"],
            ..BASE
        },
        Case {
            feature: "rule restrictSearchableAttributes",
            sites: "mgr/query.rs rule restrict",
            note: "the ranker gets the restricted list",
            rules: &[
                r#"{"objectID":"rsa","conditions":[{"pattern":"anchor","anchoring":"contains"}],"consequence":{"params":{"restrictSearchableAttributes":["title"]}}}"#,
            ],
            ..BASE
        },
        Case {
            feature: "rule hitsPerPage; secured-key cap; settings hitsPerPage",
            sites: "mgr/query.rs window setters; hs/single_execution.rs",
            note: "change the window only",
            rules: &[
                r#"{"objectID":"hpp","conditions":[{"pattern":"anchor","anchoring":"contains"}],"consequence":{"params":{"hitsPerPage":5}}}"#,
            ],
            ..BASE
        },
        Case {
            feature: "enableRules false, ruleContexts",
            sites: "sp/mod.rs rule selection",
            note: "which rules apply",
            rules: &[
                r#"{"objectID":"geo","conditions":[{"pattern":"anchor","anchoring":"contains"}],"consequence":{"params":{"aroundLatLng":"40.0,-73.0"}}}"#,
            ],
            run: |m, t| {
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        enable_rules: Some(false),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            ..BASE
        },
        // ---- After ranking
        Case {
            feature: "distinct, facetingAfterDistinct",
            sites: "ex/facets.rs distinct; hs/transforms.rs",
            note: "after ranking",
            settings: |s| {
                s.attribute_for_distinct = Some("brand".into());
                s.distinct = Some(crate::index::settings::DistinctValue::Integer(1));
            },
            ..BASE
        },
        Case {
            feature: "facets, maxValuesPerFacet, sortFacetValuesBy",
            sites: "ex/facets.rs facet collector beside the key collector; hs/response.rs",
            note: "while the table is unready, facets cancel the static route",
            settings: custom,
            facet_table_ready: Some(false),
            run: empty_brand_facets,
            ..BASE
        },
        Case {
            feature: "empty-query facets from a ready table",
            sites: "sp/facet_table.rs; rk/prepared/facet_table.rs",
            note: "prepared counts leave the empty-query page on its static route",
            settings: custom,
            facet_table_ready: Some(true),
            run: empty_brand_facets,
            expect: &["static"],
            ..BASE
        },
        Case {
            feature: "personalisation; dynamic re-ranking; hybrid and A/B interleaving keyword legs",
            sites: "hs/single_support.rs window widening (offset 0, limit offset+hits+50); hs/personalization.rs, hs/reranking.rs, hs/hybrid.rs, hs/single_interleaving.rs after the engine",
            note: "a wider window on the same route; reordered after ranking",
            run: |m, t| m.search_with_options(t, "anchor", &SearchOptions::with_limit(110)),
            ..BASE
        },
        // ---- Pagination and counts
        Case {
            feature: "page, hitsPerPage, offset, length",
            sites: "sp/search_helpers.rs window (minimum 50)",
            note: "the window only",
            run: |m, t| {
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        offset: 10,
                        ..SearchOptions::with_limit(5)
                    },
                )
            },
            ..BASE
        },
        Case {
            feature: "hitsPerPage 0, or paginationLimitedTo exceeded",
            sites: "sp/mod.rs zero-limit search; hs/single_interleaving.rs runs limit 0 then clears hits",
            note: "count only",
            run: |m, t| m.search_with_options(t, "anchor", &SearchOptions::with_limit(0)),
            expect: &["path:count_only"],
            ..BASE
        },
        Case {
            feature: "hitsPerPage 0 with geo",
            sites: "sp/mod.rs (geo cancels count-only); sp/search_helpers.rs window at least 50; rk/route.rs geo",
            note: "a ranked execution (window at least 50), routed by geo",
            run: |m, t| {
                let geo = GeoParams {
                    around: Some(GeoPoint { lat: 40.0, lng: -73.0 }),
                    ..Default::default()
                };
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        geo: Some(&geo),
                        ..SearchOptions::with_limit(0)
                    },
                )
            },
            expect: &["collector:geo"],
            ..BASE
        },
        Case {
            feature: "attributesToHighlight, attributesToSnippet, getRankingInfo",
            sites: "hs/response.rs",
            note: "no route effect",
            settings: |s| s.attributes_to_highlight = Some(vec!["title".into()]),
            ..BASE
        },
        // ---- Other entry points
        Case {
            feature: "browse, empty query",
            sites: "flapjack-http browse.rs: search_with_options, limit hitsPerPage (max 1000), offset from the cursor",
            note: "field sort by objectID",
            run: |m, t| m.search_with_options(t, "", &SearchOptions::with_limit(1000)),
            expect: &["path:sort_fast"],
            ..BASE
        },
        Case {
            feature: "browse, empty query, customRanking",
            sites: "flapjack-http browse.rs",
            note: "the cached static order",
            settings: custom,
            run: |m, t| m.search_with_options(t, "", &SearchOptions::with_limit(1000)),
            expect: &["static"],
            ..BASE
        },
        Case {
            feature: "search for facet values",
            sites: "flapjack-http facets.rs: query \"\", default limit 20, one facet, hits discarded",
            note: "with customRanking: facets cancel static, so the fast route; without a formula it is the field sort of the empty-query row",
            settings: custom,
            run: |m, t| {
                let facets = [FacetRequest {
                    field: "brand".into(),
                    path: "/brand".into(),
                    value_query: Some("ac".into()),
                }];
                m.search_with_options(
                    t,
                    "",
                    &SearchOptions {
                        facets: Some(&facets),
                        max_values_per_facet: Some(1000),
                        ..Default::default()
                    },
                )
            },
            ..BASE
        },
        Case {
            feature: "recommend lookingSimilar (keyword fallback)",
            sites: "src/recommend/looking_similar.rs: at most 25 seed terms, all optional, prefixNone, typo off, rules and synonyms off, limit 50",
            note: "the several-word text key; 25 terms never reach the 32-word limit",
            run: |m, t| {
                let attrs = vec!["title".to_string(), "brand".to_string()];
                m.search_with_options(
                    t,
                    "anchor harbor word1 acme",
                    &SearchOptions {
                        all_query_words_optional: true,
                        query_type: Some("prefixNone"),
                        typo_tolerance: Some(false),
                        enable_rules: Some(false),
                        enable_synonyms: Some(false),
                        restrict_searchable_attrs: Some(&attrs),
                        ..SearchOptions::with_limit(50)
                    },
                )
            },
expect: &["fast"],
            ..BASE
        },
        Case {
            feature: "federated / multi-index; A/B test overrides; naturalLanguages",
            sites: "flapjack-http federation.rs, experiments.rs, single_support.rs: each query runs the single-search pipeline",
            note: "each sub-search routed alone, merged after",
            run: |m, t| {
                let languages = vec!["en".to_string()];
                m.search_with_options(
                    t,
                    "anchor",
                    &SearchOptions {
                        query_languages: Some(&languages),
                        ..SearchOptions::with_limit(20)
                    },
                )
            },
            ..BASE
        },
        Case {
            feature: "a record without an _id column value",
            sites: "rk/fast.rs SegmentIds::open in prepare",
            note: "decided per segment in prepare; the search then fails ('Missing required field: _id'): normal writes always set _id",
            docs: Docs::NoId,
            expect: &["collector:id_column", "error"],
            ..BASE
        },
    ]
}

/// Routes that need more data than a unit test builds; each is returned at
/// one line of `FastRankingComputer::prepare` and counted.
const NOT_RUN: [(&str, &str, &str, &str); 3] = [
    (
        "window 0 at the executor",
        "ex/ranking.rs; rk/route.rs window 0",
        "collector:count_only",
        "search_with_options ranks at least 50 (sp/search_helpers.rs build_execution_limits) and sends limit 0 without geo or rule effects to the count-only path; only a direct executor call with limit 0 reaches it",
    ),
    (
        "optional-filter summaries over 32 MiB",
        "rk/fast_filters.rs OptionalColumns::prepare budget",
        "collector:optional_filter_columns",
        "needs optional-filter dictionaries over 32 MiB",
    ),
    (
        "a segment without a rank array: build running, never started, unsupported values, failed, refused",
        "rk/prepared/background.rs lookup",
        "collector:ranks_building, _unbuilt, _unsupported, _failed, _refused",
        "needs a held, failed or refused background build; run in background_build_tests",
    ),
];

/// `flapjack_ranking_route_total` per route label.
fn route_counts() -> std::collections::HashMap<String, u64> {
    crate::query::executor::gather_query_phase_metric_families()
        .into_iter()
        .filter(|family| family.get_name() == "flapjack_ranking_route_total")
        .flat_map(|family| {
            family
                .get_metric()
                .iter()
                .map(|metric| {
                    (
                        metric.get_label()[0].get_value().to_string(),
                        metric.get_counter().get_value() as u64,
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

#[tokio::test]
async fn route_matrix() {
    let counted_before = route_counts();
    let mut taken = std::collections::HashMap::<String, u64>::new();
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    let cases = cases();
    let mut wrong = Vec::new();
    let mut rows = Vec::new();
    for (n, case) in cases.iter().enumerate() {
        let got = labels(&manager, temp.path(), n, case).await;
        for label in got
            .iter()
            .filter(|label| !label.starts_with("path:") && *label != "error")
        {
            *taken.entry(label.clone()).or_default() += 1;
        }
        if got != case.expect {
            wrong.push(format!(
                "{}: got {got:?}, want {:?}",
                case.feature, case.expect
            ));
        }
        rows.push(format!(
            "| {} | {} | {} | {} |",
            case.feature,
            got.join(", then "),
            case.sites,
            case.note
        ));
    }
    for (feature, sites, route, why) in NOT_RUN {
        rows.push(format!(
            "| {feature} | {route} (not run: {why}) | {sites} | |"
        ));
    }
    if let Ok(path) = std::env::var("ROUTE_TABLE") {
        let table = format!(
            "| Feature | Route today, per execution | Read or decided at | What it does |\n|---|---|---|---|\n{}\n",
            rows.join("\n")
        );
        std::fs::write(path, table).unwrap();
    }
    assert_eq!(wrong, Vec::<String>::new());
    // Every ranked execution is counted under its route. Tests running
    // alongside can only add to the shared counter, so compare at least.
    let counted_after = route_counts();
    for (route, times) in taken {
        let counted = counted_after.get(&route).copied().unwrap_or(0)
            - counted_before.get(&route).copied().unwrap_or(0);
        assert!(
            counted >= times,
            "{route}: counted {counted}, taken {times}"
        );
    }
}
