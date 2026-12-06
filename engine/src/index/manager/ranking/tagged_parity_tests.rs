//! Tests 2, 3 and 4: the one-word route answers as today's path through
//! `IndexManager::search_with_options`, except the pinned, labelled cases.
use super::performance_tests::{random_query, random_record};
use super::tagged_route_tests::{fixture, ids, routed};
use crate::index::settings::IndexSettings;
use crate::index::SearchOptions;
use crate::types::{FacetRequest, FieldValue, Filter, SearchResult};
use crate::IndexManager;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Named differences a pin may carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Label {
    /// D1: today's ranker counts a token whose first letters are within the
    /// typo allowance; no clause reads that token. Proven per case: removing
    /// such tokens from a record's indexed tokens gives the tag exactly.
    PrefixTypo,
    /// D6: words joined by punctuation; the index holds the joined token.
    /// (D7, an object leaf ranked by its own text, changed no answer here;
    /// its tag values are checked record by record below.)
    JoinedWords,
    /// D8: today's ranker counts a token within the allowance by unrestricted
    /// Damerau distance that the automaton's transposition distance puts
    /// outside it. Proven per case as D1 is.
    Damerau,
    /// D9: a symbol folded into a word (`Sony™` is `sonytm` to today's
    /// ranker); the index splits it off. The routed answer is kept.
    SymbolText,
}

/// One reviewed difference: the case, its label, and the routed answer
/// (`ids` in order, space-separated).
struct Pin {
    case: &'static str,
    label: Label,
    total: usize,
    ids: &'static str,
}

/// Every case where the routed answer differs from today's. Listed from this
/// test's first run and reviewed once; a pin that stops differing fails.
const PINS: &[Pin] = &[
    Pin {
        case: "group=joined q=\"tshir\" limit=23",
        label: Label::JoinedWords,
        total: 5,
        ids: "j3 j1 j0 j4 j2",
    },
    Pin {
        case: "group=joined q=\"tshir\" limit=7",
        label: Label::JoinedWords,
        total: 5,
        ids: "j3 j1 j0 j4 j2",
    },
    Pin {
        case: "group=joined q=\"tshirt\" limit=23",
        label: Label::JoinedWords,
        total: 5,
        ids: "j1 j3 j0 j4 j2",
    },
    Pin {
        case: "group=joined q=\"tshirt\" limit=7",
        label: Label::JoinedWords,
        total: 5,
        ids: "j1 j3 j0 j4 j2",
    },
    Pin {
        case: "group=damerau q=\"xxxxxxca \" limit=23",
        label: Label::Damerau,
        total: 4,
        ids: "d3 d2 d1 d0",
    },
    Pin {
        case: "group=damerau q=\"xxxxxxca \" limit=7",
        label: Label::Damerau,
        total: 4,
        ids: "d3 d2 d1 d0",
    },
    Pin {
        case: "group=damerau q=\"xxxxxxca\" limit=23",
        label: Label::Damerau,
        total: 4,
        ids: "d3 d2 d1 d0",
    },
    Pin {
        case: "group=damerau q=\"xxxxxxca\" limit=7",
        label: Label::Damerau,
        total: 4,
        ids: "d3 d2 d1 d0",
    },
    Pin {
        case: "group=symbols q=\"sony \" limit=23",
        label: Label::SymbolText,
        total: 3,
        ids: "y0 y2 y1",
    },
    Pin {
        case: "group=symbols q=\"sony \" limit=7",
        label: Label::SymbolText,
        total: 3,
        ids: "y0 y2 y1",
    },
    Pin {
        case: "seed=0 q=\"ocexn\" limit=123 filter=false",
        label: Label::PrefixTypo,
        total: 41,
        ids: "r119 r114 r108 r101 r096 r085 r084 r079 r073 r071 r048 r040 r022 r015 r014 r013 r001 r090 r087 r086 r081 r067 r057 r053 r049 r037 r034 r006 r000 r113 r103 r100 r099 r093 r066 r064 r062 r020 r018 r009 r008",
    },
    Pin {
        case: "seed=0 q=\"ocexn\" limit=123 filter=true",
        label: Label::PrefixTypo,
        total: 8,
        ids: "r114 r108 r022 r015 r037 r103 r099 r062",
    },
    Pin {
        case: "seed=0 q=\"ocexn\" limit=7 filter=true",
        label: Label::PrefixTypo,
        total: 8,
        ids: "r114 r108 r022 r015 r037 r103 r099",
    },
    Pin {
        case: "seed=0 q=\"tidx\" limit=123 filter=false",
        label: Label::PrefixTypo,
        total: 35,
        ids: "r106 r100 r088 r084 r082 r075 r045 r028 r018 r099 r094 r091 r085 r081 r078 r071 r065 r061 r036 r019 r015 r012 r009 r116 r115 r107 r068 r054 r046 r042 r041 r035 r026 r024 r020",
    },
    Pin {
        case: "seed=0 q=\"tidx\" limit=123 filter=true",
        label: Label::PrefixTypo,
        total: 6,
        ids: "r106 r099 r094 r015 r012 r035",
    },
    Pin {
        case: "seed=0 q=\"tidx\" limit=7 filter=false",
        label: Label::PrefixTypo,
        total: 35,
        ids: "r106 r100 r088 r084 r082 r075 r045",
    },
    Pin {
        case: "seed=0 q=\"tidx\" limit=7 filter=true",
        label: Label::PrefixTypo,
        total: 6,
        ids: "r106 r099 r094 r015 r012 r035",
    },
    Pin {
        case: "seed=2 q=\"cobaxt\" limit=51 filter=false",
        label: Label::PrefixTypo,
        total: 11,
        ids: "r033 r032 r008 r005 r001 r027 r036 r031 r028 r006 r003",
    },
    Pin {
        case: "seed=2 q=\"cobaxt\" limit=7 filter=false",
        label: Label::PrefixTypo,
        total: 11,
        ids: "r033 r032 r008 r005 r001 r027 r036",
    },
    Pin {
        case: "seed=2 q=\"ocexn\" limit=51 filter=false",
        label: Label::PrefixTypo,
        total: 15,
        ids: "r038 r034 r032 r029 r015 r001 r037 r005 r040 r039 r018 r016 r012 r009 r003",
    },
    Pin {
        case: "seed=2 q=\"ocexn\" limit=7 filter=false",
        label: Label::PrefixTypo,
        total: 15,
        ids: "r038 r034 r032 r029 r015 r001 r037",
    },
];

/// A label must fit its case: D1 and D8 only for the same total in another
/// order, with every changed record explained by tokens of that kind; D6 and
/// D9 only in their groups. A 1-2 letter prefix word (D3 before short words
/// were matched in every segment) has no label: it must answer as today.
fn label_fits(label: Label, case: &str, difference: &Difference) -> bool {
    let cause = difference.cause;
    let same_total = difference.total == difference.old_total;
    let explained = !cause.unexplained && !cause.tokenization;
    match label {
        Label::PrefixTypo => same_total && explained && cause.prefix_typo,
        Label::Damerau => same_total && explained && cause.damerau,
        Label::JoinedWords => case.starts_with("group=joined"),
        Label::SymbolText => case.starts_with("group=symbols"),
    }
}

struct Run<'a> {
    manager: &'a IndexManager,
    differences: Differences,
    routed: usize,
    cases: usize,
    max_values: usize,
}

impl Run<'_> {
    fn case(&mut self, key: String, query: &str, opts: SearchOptions<'_>, facets: bool) {
        use super::tagged_route::CAPTURE;
        let requests = [FacetRequest {
            field: "boost".into(),
            path: "/boost".into(),
            value_query: None,
        }];
        // A new maxValuesPerFacet per run: the 5 s facet cache cannot answer.
        self.max_values += 1;
        let opts = SearchOptions {
            facets: facets.then_some(&requests[..]),
            max_values_per_facet: facets.then_some(self.max_values),
            ..opts
        };
        CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
        let new = self.manager.search_with_options("t", query, &opts).unwrap();
        let captured = CAPTURE.with(|capture| capture.borrow_mut().take()).unwrap();
        self.max_values += 1;
        let today_opts = SearchOptions {
            requires_todays_ranking: true,
            max_values_per_facet: facets.then_some(self.max_values),
            ..opts
        };
        let old = self
            .manager
            .search_with_options("t", query, &today_opts)
            .unwrap();
        self.cases += 1;
        let words = query.split_whitespace().count();
        if words > 1 {
            // Test 4: 2a does not cover multi-word.
            assert!(new.tag_report.is_none(), "{key}: multi-word routed");
        }
        if routed(&new) {
            self.routed += 1;
        }
        // Facet counts follow the total: a difference here is a difference
        // of the case, pinned like any other.
        if (new.total, ids(&new), counts(&new)) != (old.total, ids(&old), counts(&old)) {
            let cause = match captured.as_slice() {
                [(state, plan)] => cause(self.manager, state, plan),
                _ => Cause::default(),
            };
            self.differences.insert(
                key,
                Difference {
                    total: new.total,
                    ids: ids(&new),
                    old_total: old.total,
                    old_ids: ids(&old),
                    cause,
                },
            );
        }
    }
}

/// Why a routed case's records rank differently from today's, record by
/// record. A record counts when its tag values differ from today's.
#[derive(Debug, Default, Clone, Copy)]
struct Cause {
    /// Removing its D1 tokens from its indexed tokens gives the tag.
    prefix_typo: bool,
    /// Removing its D8 tokens from its indexed tokens gives the tag.
    damerau: bool,
    /// The ranker over its indexed tokens is not today's value (D6, D7, D9).
    tokenization: bool,
    /// Nothing above gives the tag: a defect, never pinned.
    unexplained: bool,
}

/// A token today's ranker counts for the plan's one word that no routed
/// clause reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unread {
    /// D1: only a prefix of the token is within the typo allowance.
    PrefixTypo,
    /// D8: within the allowance by unrestricted Damerau distance, outside it
    /// by the automaton's (transpositions of adjacent letters only).
    Damerau,
}

fn unread(plan: &super::GlobalRankingPlan, token: &str) -> Option<Unread> {
    let word = plan.query_terms[0].as_str();
    let prefix = plan.prefix_eligible.first().copied().unwrap_or(false);
    let length = word.chars().count();
    let allowed = super::max_allowed_typos_for_term_len(
        length,
        plan.min_word_size_for_1_typo,
        plan.min_word_size_for_2_typos,
    );
    if token == word || (prefix && token.starts_with(word)) {
        return None;
    }
    if strsim::damerau_levenshtein(word, token) <= allowed {
        return (strsim::osa_distance(word, token) > allowed).then_some(Unread::Damerau);
    }
    let head = super::str_prefix_by_chars(token, length);
    (prefix
        && token.chars().count() >= length
        && strsim::damerau_levenshtein(word, &head) <= allowed)
        .then_some(Unread::PrefixTypo)
}

fn cause(
    manager: &IndexManager,
    state: &super::tagged_word::TagState,
    plan: &super::GlobalRankingPlan,
) -> Cause {
    let index = manager.get_or_load("t").unwrap();
    let mut analyzer = index.inner().tokenizers().get("simple").unwrap();
    let schema = index.inner().schema();
    let searcher = index.reader().searcher();
    let mut cause = Cause::default();
    for (ord, reader) in searcher.segment_readers().iter().enumerate() {
        let tags = state.segment(reader).unwrap();
        for doc in reader.doc_ids_alive() {
            let tag = tags.get(doc);
            if tag == 0 {
                continue;
            }
            let stored: tantivy::TantivyDocument = searcher
                .doc(tantivy::DocAddress::new(ord as u32, doc))
                .unwrap();
            let document = index
                .converter()
                .from_tantivy(stored, &schema, String::new())
                .unwrap();
            let by_path = indexed_tokens_by_path(&document, &plan.searchable_paths, &mut analyzer);
            let text = super::tagged_word::text_from_tag(plan, tag);
            let tagged = (text.typo, text.attribute, text.exact);
            let today = today_values(plan, document);
            if tagged == today {
                continue;
            }
            if ranker_values(plan, &by_path) != today {
                cause.tokenization = true;
                continue;
            }
            let mut kinds = Vec::new();
            let read: Vec<(usize, Vec<String>)> = by_path
                .iter()
                .map(|(path, tokens)| {
                    let kept = tokens
                        .iter()
                        .filter(|token| match unread(plan, token) {
                            Some(kind) => {
                                kinds.push(kind);
                                false
                            }
                            None => true,
                        })
                        .cloned()
                        .collect();
                    (*path, kept)
                })
                .filter(|(_, tokens): &(usize, Vec<String>)| !tokens.is_empty())
                .collect();
            if kinds.is_empty() || ranker_values(plan, &read) != tagged {
                cause.unexplained = true;
                continue;
            }
            cause.prefix_typo |= kinds.contains(&Unread::PrefixTypo);
            cause.damerau |= kinds.contains(&Unread::Damerau);
        }
    }
    cause
}

/// Today's typo tier, attribute rank and exact tier for a stored record.
fn today_values(
    plan: &super::GlobalRankingPlan,
    document: crate::types::Document,
) -> (u8, u32, u8) {
    let key = plan.key(crate::types::ScoredDocument {
        document,
        score: 0.0,
    });
    (
        key.typo_bucket,
        key.best_attribute_index as u32,
        key.exact_vs_prefix,
    )
}

fn counts(result: &SearchResult) -> BTreeMap<String, Vec<(String, u64)>> {
    result
        .facets
        .iter()
        .map(|(field, values)| {
            let mut values: Vec<_> = values.iter().map(|v| (v.path.clone(), v.count)).collect();
            values.sort();
            (field.clone(), values)
        })
        .collect()
}

/// Non-default exact and attribute settings on every third seed (1, 4, 7,
/// 10): `disableExactOnAttributes` on a flat attribute, a parent of nested
/// leaves and a dotted nested name, `exactOnSingleWordQuery` "word" and
/// "none", `attributeCriteriaComputedByMinProximity` and `unordered()`.
/// Seed 7 builds object leaves (`title\u{1}inner`), like every `% 4 == 3` seed.
fn exact_and_attribute_settings(seed: u64) -> IndexSettings {
    let names = |names: &[&str]| Some(names.iter().map(|n| n.to_string()).collect());
    let searchable = |names: &[&str]| Some(names.iter().map(|n| n.to_string()).collect());
    match seed {
        1 => IndexSettings {
            disable_exact_on_attributes: names(&["title"]),
            exact_on_single_word_query: "word".into(),
            attribute_criteria_computed_by_min_proximity: Some(true),
            ..Default::default()
        },
        4 => IndexSettings {
            searchable_attributes: searchable(&["unordered(title)", "subtitle", "unordered(body)"]),
            exact_on_single_word_query: "none".into(),
            ..Default::default()
        },
        7 => IndexSettings {
            searchable_attributes: searchable(&["title", "unordered(subtitle)", "body", "other"]),
            disable_exact_on_attributes: names(&["title", "body.inner"]),
            exact_on_single_word_query: "word".into(),
            ..Default::default()
        },
        10 => IndexSettings {
            searchable_attributes: searchable(&["title", "unordered(subtitle)", "body"]),
            disable_exact_on_attributes: names(&["subtitle"]),
            attribute_criteria_computed_by_min_proximity: Some(true),
            ..Default::default()
        },
        _ => IndexSettings::default(),
    }
}

async fn random_tenant(
    seed: u64,
    rng: &mut StdRng,
) -> (tempfile::TempDir, std::sync::Arc<IndexManager>, usize) {
    let base = exact_and_attribute_settings(seed);
    let settings = IndexSettings {
        searchable_attributes: base.searchable_attributes.clone().or_else(|| {
            seed.is_multiple_of(2)
                .then(|| vec!["title".into(), "subtitle".into(), "body".into()])
        }),
        attributes_for_faceting: vec!["boost".into()],
        ..base
    };
    let shapes = seed % 4 == 3;
    let records: Vec<Value> = (0..rng.gen_range(40..140))
        .map(|i| random_record(rng, &format!("r{i:03}"), shapes))
        .collect();
    let count = records.len();
    let (temp, manager) = fixture(settings, records[..count / 2].to_vec()).await;
    let docs = records[count / 2..]
        .iter()
        .map(|record| crate::types::Document::from_json(record).unwrap())
        .collect();
    manager.add_documents_sync("t", docs).await.unwrap();
    (temp, manager, count)
}

/// Tests 2, 3, 4 over the generator's 480 queries and the named groups.
#[tokio::test]
async fn tagged_word_matches_todays_path() {
    let filter = Filter::Equals {
        field: "tie".into(),
        value: FieldValue::Integer(1),
    };
    let mut differences = BTreeMap::new();
    let (mut routed_cases, mut cases) = (0, 0);
    for seed in 0..12u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let (_temp, manager, records) = random_tenant(seed, &mut rng).await;
        let mut run = Run {
            manager: &manager,
            differences: BTreeMap::new(),
            routed: 0,
            cases: 0,
            max_values: 100,
        };
        for n in 0..40 {
            let query = random_query(&mut rng);
            for limit in [records + 3, 7] {
                for filtered in [false, true] {
                    let key = format!("seed={seed} q={query:?} limit={limit} filter={filtered}");
                    let opts = SearchOptions {
                        limit,
                        filter: filtered.then_some(&filter),
                        ..Default::default()
                    };
                    run.case(key, &query, opts, n % 3 == 0);
                }
            }
        }
        routed_cases += run.routed;
        cases += run.cases;
        differences.append(&mut run.differences);
    }
    for (name, settings, records, queries) in groups() {
        let (_temp, manager) = fixture(settings, records).await;
        let mut run = Run {
            manager: &manager,
            differences: BTreeMap::new(),
            routed: 0,
            cases: 0,
            max_values: 100,
        };
        for query in queries {
            for limit in [23, 7] {
                let key = format!("group={name} q={query:?} limit={limit}");
                run.case(
                    key,
                    query,
                    SearchOptions {
                        limit,
                        ..Default::default()
                    },
                    false,
                );
            }
        }
        routed_cases += run.routed;
        cases += run.cases;
        differences.append(&mut run.differences);
    }
    assert!(
        routed_cases > cases / 10,
        "too few routed: {routed_cases} of {cases}"
    );
    check_pins(&differences);
}

/// One case's routed total and ids, today's total and ids, and its cause.
struct Difference {
    total: usize,
    ids: Vec<String>,
    old_total: usize,
    old_ids: Vec<String>,
    cause: Cause,
}

type Differences = BTreeMap<String, Difference>;

/// Every difference is pinned with its routed answer and a label that fits
/// it; every pin still differs.
fn check_pins(differences: &Differences) {
    let mut unpinned = Vec::new();
    for (case, difference) in differences {
        let Difference {
            total,
            ids,
            old_total,
            old_ids,
            cause,
        } = difference;
        match PINS.iter().find(|pin| pin.case == case) {
            Some(pin) => {
                assert_eq!(
                    (pin.total, pin.ids.split(' ').collect::<Vec<_>>()),
                    (*total, ids.iter().map(String::as_str).collect::<Vec<_>>()),
                    "{case}: pinned answer changed ({:?})",
                    pin.label
                );
                assert!(
                    label_fits(pin.label, case, difference),
                    "{case}: label {:?} does not fit {cause:?} (today {old_total} {old_ids:?})",
                    pin.label
                );
            }
            None => unpinned.push(format!(
                "    Pin {{ case: {case:?}, label: Label::?, total: {total}, ids: {:?} }}, // {cause:?} today: {old_total} {old_ids:?}",
                ids.join(" ")
            )),
        }
    }
    let stale: Vec<String> = PINS
        .iter()
        .filter(|pin| !differences.contains_key(pin.case))
        .map(|pin| format!("    {} ({:?})", pin.case, pin.label))
        .collect();
    assert!(
        stale.is_empty() && unpinned.is_empty(),
        "pins that no longer differ:\n{}\nunpinned differences:\n{}",
        stale.join("\n"),
        unpinned.join("\n")
    );
}

/// The record's indexed tokens per searchable path: the leaf the path names
/// (`\u{1}` between object keys), tokenized by the exact field's analyzer.
fn indexed_tokens_by_path(
    document: &crate::types::Document,
    paths: &[String],
    analyzer: &mut tantivy::tokenizer::TextAnalyzer,
) -> Vec<(usize, Vec<String>)> {
    fn collect(
        value: &FieldValue,
        analyzer: &mut tantivy::tokenizer::TextAnalyzer,
        out: &mut Vec<String>,
    ) {
        match value {
            FieldValue::Text(text) | FieldValue::Facet(text) => {
                let mut stream = analyzer.token_stream(text);
                while stream.advance() {
                    out.push(stream.token().text.clone());
                }
            }
            FieldValue::Array(items) => items.iter().for_each(|item| collect(item, analyzer, out)),
            _ => {}
        }
    }
    paths
        .iter()
        .enumerate()
        .filter_map(|(i, path)| {
            let mut keys = path.split('\u{1}');
            let mut value = document.fields.get(keys.next()?)?;
            for key in keys {
                let FieldValue::Object(map) = value else {
                    return None;
                };
                value = map.get(key)?;
            }
            let mut tokens = Vec::new();
            collect(value, analyzer, &mut tokens);
            (!tokens.is_empty()).then_some((i, tokens))
        })
        .collect()
}

/// Typo tier, attribute rank and exact tier from the ranker's own functions.
fn ranker_values(
    plan: &super::GlobalRankingPlan,
    by_path: &[(usize, Vec<String>)],
) -> (u8, u32, u8) {
    let all: Vec<String> = by_path
        .iter()
        .flat_map(|(_, tokens)| tokens.iter().cloned())
        .collect();
    let typo = super::compute_typo_bucket_from_tokens(
        &plan.query_terms,
        &all,
        &plan.prefix_eligible,
        plan.min_word_size_for_1_typo,
        plan.min_word_size_for_2_typos,
    );
    let exact = super::compute_exact_vs_prefix_bucket(
        &plan.query_terms,
        by_path,
        &plan.searchable_paths,
        &plan.prefix_eligible,
        &plan.term_alternatives,
        &plan.exact_on_single_word_query,
        &plan.disable_exact_on_attributes,
    );
    let attribute = if plan.attribute_criterion_enabled {
        let at = super::compute_best_attribute_index(
            &plan.query_terms,
            by_path,
            &super::AttributeRankingConfig {
                prefix_eligible: &plan.prefix_eligible,
                min_word_size_for_1_typo: plan.min_word_size_for_1_typo,
                min_word_size_for_2_typos: plan.min_word_size_for_2_typos,
                attribute_criteria_computed_by_min_proximity: plan
                    .attribute_criteria_computed_by_min_proximity,
                min_proximity: plan.effective_min_proximity,
                unordered_path_indexes: &plan.unordered_path_indexes,
            },
        );
        plan.attribute_configs
            .get(at)
            .copied()
            .flatten()
            .map(|(rank, _)| rank as u32)
            .unwrap_or(u32::MAX)
    } else {
        0
    };
    (typo, attribute, exact)
}

/// W4: in the joined-words (D6) and object-leaf (D7) groups a pin's label
/// could hide a tag bug, so every routed record's tag values must equal the
/// ranker's own functions run over the record's indexed tokens. Each group
/// must also show its named difference: today's values differ for some record.
#[tokio::test]
async fn joined_and_object_tags_equal_the_ranker_over_indexed_tokens() {
    use super::tagged_route::CAPTURE;
    for (name, settings, records, queries) in groups() {
        if name != "joined" && !name.starts_with("object") {
            continue;
        }
        let (_temp, manager) = fixture(settings, records).await;
        let index = manager.get_or_load("t").unwrap();
        let mut analyzer = index.inner().tokenizers().get("simple").unwrap();
        let schema = index.inner().schema();
        let (mut checked, mut differs_from_today) = (0, 0);
        for query in queries {
            CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
            let opts = SearchOptions {
                limit: 23,
                ..Default::default()
            };
            let result = manager.search_with_options("t", query, &opts).unwrap();
            let captured = CAPTURE.with(|capture| capture.borrow_mut().take()).unwrap();
            if !routed(&result) {
                continue;
            }
            let [(state, plan)] = captured.as_slice() else {
                panic!(
                    "group={name} q={query:?}: {} routed executions",
                    captured.len()
                );
            };
            let searcher = index.reader().searcher();
            for (ord, reader) in searcher.segment_readers().iter().enumerate() {
                let tags = state.segment(reader).unwrap();
                for doc in reader.doc_ids_alive() {
                    let tag = tags.get(doc);
                    if tag == 0 {
                        continue;
                    }
                    let stored: tantivy::TantivyDocument = searcher
                        .doc(tantivy::DocAddress::new(ord as u32, doc))
                        .unwrap();
                    let document = index
                        .converter()
                        .from_tantivy(stored, &schema, String::new())
                        .unwrap();
                    let by_path =
                        indexed_tokens_by_path(&document, &plan.searchable_paths, &mut analyzer);
                    let expected = ranker_values(plan, &by_path);
                    let text = super::tagged_word::text_from_tag(plan, tag);
                    assert_eq!(
                        (text.typo, text.attribute, text.exact),
                        expected,
                        "group={name} q={query:?} id={} tag={tag:#x} indexed={by_path:?}",
                        document.id
                    );
                    differs_from_today += usize::from(today_values(plan, document) != expected);
                    checked += 1;
                }
            }
        }
        assert!(checked > 0, "{name}: no routed record checked");
        // The settings variants of the object group check values only.
        assert!(
            differs_from_today > 0 || name != "joined" && name != "object",
            "{name}: the named difference never showed"
        );
    }
}

/// One named group: its index settings, records and queries.
type Group = (&'static str, IndexSettings, Vec<Value>, Vec<&'static str>);

/// Named groups: joined words, an object attribute on every record (with
/// default settings, its parent named in `disableExactOnAttributes`, and its
/// dotted nested name there), one-element arrays, numbers and booleans in a
/// searchable attribute, CJK, D8 token pairs and D9 symbols.
fn groups() -> Vec<Group> {
    let joined: Vec<Value> = [
        "t-shirt",
        "tshirt",
        "t shirt",
        "red t-shirt",
        "shirt",
        "e-mail",
        "email",
    ]
    .iter()
    .enumerate()
    .map(|(i, title)| json!({"objectID": format!("j{i}"), "title": title}))
    .collect();
    let object: Vec<Value> = (0..12)
        .map(|i| {
            let name = ["acme", "acme lamp", "lamp", "zeta"][i % 4];
            let title = ["item", "acmeco tools", "acmeco", "lamp item"][i % 4];
            json!({"objectID": format!("o{i:02}"), "brand": {"name": name, "code": "x1"}, "title": title, "pop": i})
        })
        .collect();
    let arrays: Vec<Value> = (0..12)
        .map(|i| {
            let tag = ["lamp", "shade", "lamps", "lamp shade"][i % 4];
            json!({"objectID": format!("a{i:02}"), "tags": [tag], "title": format!("thing {i}")})
        })
        .collect();
    let scalars: Vec<Value> = (0..12)
        .map(|i| json!({"objectID": format!("s{i:02}"), "title": format!("lamp {i}"), "count": i, "flag": i % 2 == 0}))
        .collect();
    let cjk: Vec<Value> = ["東京 lamp", "東京", "lamp 京都", "lamp"]
        .iter()
        .enumerate()
        .map(|(i, title)| json!({"objectID": format!("c{i}"), "title": title}))
        .collect();
    // D8: `xxxxxxabc` is 2 from `xxxxxxca` by unrestricted Damerau, 3 by the
    // automaton's distance: today it puts d0's match in its title.
    let damerau: Vec<Value> = [
        ("xxxxxxabc", "xxxxxxzz"),
        ("other", "xxxxxxzz"),
        ("xxxxxxabc", "xxxxxxca"),
        ("other", "xxxxxxca"),
    ]
    .iter()
    .enumerate()
    .map(|(i, (title, body))| json!({"objectID": format!("d{i}"), "title": title, "body": body, "pop": i}))
    .collect();
    // D9: today's ranker folds `Sony™` into `sonytm`; the index splits it.
    let symbols: Vec<Value> = ["Sony™ headphones", "sony", "Sony TM", "sonytm", "tm"]
        .iter()
        .enumerate()
        .map(|(i, title)| json!({"objectID": format!("y{i}"), "title": title, "pop": if i == 0 { 10 } else { i }}))
        .collect();
    let with = |searchable: &[&str], disabled: &[&str]| IndexSettings {
        searchable_attributes: Some(searchable.iter().map(|s| s.to_string()).collect()),
        disable_exact_on_attributes: Some(disabled.iter().map(|s| s.to_string()).collect()),
        custom_ranking: Some(vec!["desc(pop)".into()]),
        ..Default::default()
    };
    let popular = IndexSettings {
        custom_ranking: Some(vec!["desc(pop)".into()]),
        ..Default::default()
    };
    let object_queries = vec!["acme", "lamp", "zeta", "acm", "x1"];
    vec![
        (
            "joined",
            IndexSettings::default(),
            joined,
            vec!["tshirt", "shirt", "t", "email", "mail", "tshir"],
        ),
        (
            "object",
            IndexSettings::default(),
            object.clone(),
            object_queries.clone(),
        ),
        (
            "object_parent_disabled",
            with(&["title", "brand"], &["brand"]),
            object.clone(),
            object_queries.clone(),
        ),
        (
            "object_nested_disabled",
            with(&["title", "brand"], &["brand.name"]),
            object,
            object_queries,
        ),
        (
            "arrays",
            IndexSettings::default(),
            arrays,
            vec!["lamp", "shade", "lam", "lamps"],
        ),
        (
            "scalars",
            IndexSettings::default(),
            scalars,
            vec!["lamp", "3", "true", "lam"],
        ),
        (
            "cjk",
            IndexSettings::default(),
            cjk,
            vec!["東京", "lamp", "京"],
        ),
        (
            "damerau",
            with(&["title", "body"], &[]),
            damerau,
            vec!["xxxxxxca", "xxxxxxca "],
        ),
        (
            "symbols",
            popular,
            symbols,
            vec!["sony", "sony ", "sonytm", "tm"],
        ),
    ]
}

/// B1: a nested leaf under an attribute named in the request's
/// `disableExactOnAttributes` ranks as today: the ranker compares the raw
/// path (`brand\u{1}name`), so `brand` does not disable the nested leaf.
#[tokio::test]
async fn nested_leaf_under_a_disabled_parent_ranks_as_today() {
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["title".into(), "brand".into()]),
        custom_ranking: Some(vec!["desc(pop)".into()]),
        ..Default::default()
    };
    let records = vec![
        json!({"objectID": "R1", "title": "acmeco tools", "brand": {"name": "acme"}, "pop": 1}),
        json!({"objectID": "R2", "title": "acmeco", "brand": {"name": "x"}, "pop": 2}),
    ];
    let (_temp, manager) = fixture(settings, records).await;
    let disabled = ["brand".to_string()];
    let opts = SearchOptions {
        limit: 10,
        disable_exact_on_attributes: Some(&disabled),
        ..Default::default()
    };
    let new = manager.search_with_options("t", "acme", &opts).unwrap();
    let old = manager
        .search_with_options(
            "t",
            "acme",
            &SearchOptions {
                requires_todays_ranking: true,
                ..opts
            },
        )
        .unwrap();
    assert!(routed(&new));
    assert_eq!(ids(&old), vec!["R1", "R2"]);
    assert_eq!(ids(&new), ids(&old));
}
