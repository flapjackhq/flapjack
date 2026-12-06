//! `distinct: 1` with `attributeForDistinct`, through `IndexManager` search:
//! the total is the number of groups of the whole match set, and each page
//! holds the best record of each group once, across segments, deletes and
//! merges, for every key type the distinct attribute can hold.
use crate::index::settings::IndexSettings;
use crate::index::SearchOptions;
use crate::types::{Document, SearchResult};
use crate::IndexManager;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;

struct Fixture {
    _temp: tempfile::TempDir,
    manager: Arc<IndexManager>,
    index: Arc<crate::index::Index>,
    settings: IndexSettings,
    writer: tantivy::IndexWriter,
}

impl Fixture {
    fn new(settings: IndexSettings) -> Self {
        let temp = tempfile::TempDir::new().unwrap();
        let manager = IndexManager::new(temp.path());
        manager.create_tenant("t").unwrap();
        settings.save(temp.path().join("t/settings.json")).unwrap();
        manager.invalidate_settings_cache("t");
        let index = manager.get_or_load("t").unwrap();
        let writer = index
            .inner()
            .writer_with_num_threads(1, 31_000_000)
            .unwrap();
        writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
        Self {
            _temp: temp,
            manager,
            index,
            settings,
            writer,
        }
    }

    /// One commit, so one segment, per call.
    fn commit(&mut self, records: &[Value]) {
        for body in records {
            let doc = Document::from_json(body).unwrap();
            self.writer
                .add_document(
                    self.index
                        .converter()
                        .to_tantivy(&doc, Some(&self.settings))
                        .unwrap(),
                )
                .unwrap();
        }
        self.writer.commit().unwrap();
        self.index.reload().unwrap().build();
    }

    fn delete(&mut self, ids: &[String]) {
        let id_field = self.index.inner().schema().get_field("_id").unwrap();
        for id in ids {
            self.writer
                .delete_term(tantivy::Term::from_field_text(id_field, id));
        }
        self.writer.commit().unwrap();
        self.index.reload().unwrap().build();
    }

    fn merge(&mut self) {
        let ids = self.index.inner().searchable_segment_ids().unwrap();
        self.writer.merge(&ids).wait().unwrap();
        self.writer.commit().unwrap();
        self.index.reload().unwrap().build();
        assert_eq!(self.segments(), 1);
    }

    fn segments(&self) -> usize {
        self.index.reader().searcher().segment_readers().len()
    }

    fn search(&self, query: &str, opts: SearchOptions<'_>) -> SearchResult {
        self.manager
            .search_with_options(
                "t",
                query,
                &SearchOptions {
                    distinct: Some(1),
                    ..opts
                },
            )
            .unwrap()
    }
}

fn settings(attribute: &str) -> IndexSettings {
    IndexSettings {
        searchable_attributes: Some(vec!["title".into()]),
        attribute_for_distinct: Some(attribute.into()),
        ..Default::default()
    }
}

fn custom(attribute: &str) -> IndexSettings {
    IndexSettings {
        custom_ranking: Some(vec!["desc(rank)".into()]),
        ..settings(attribute)
    }
}

fn sorted_replica(attribute: &str) -> IndexSettings {
    IndexSettings {
        ranking: Some(
            [
                "desc(rank)",
                "typo",
                "words",
                "proximity",
                "attribute",
                "exact",
                "custom",
            ]
            .map(String::from)
            .to_vec(),
        ),
        ..settings(attribute)
    }
}

/// Group `group`'s member `member`: member 2 is best by objectID and `rank`.
fn record(group: usize, member: usize) -> Value {
    json!({
        "objectID": format!("p{group:02}-{member}"),
        "title": "item",
        "product_id": format!("g{group:02}"),
        "rank": group * 3 + member,
        "member": member,
    })
}

fn ids(result: &SearchResult) -> Vec<String> {
    result
        .documents
        .iter()
        .map(|doc| doc.document.id.clone())
        .collect()
}

/// The queries a distinct search can rank by: the default empty-query order
/// (field sort, or custom ranking when set) and a one-word query.
const QUERIES: [&str; 2] = ["", "item"];

/// Pages of 20 over `groups` groups: each page full until the last, each
/// group once, and every hit accepted by `kept`.
fn assert_paged(
    fixture: &Fixture,
    query: &str,
    opts: SearchOptions<'_>,
    groups: usize,
    kept: impl Fn(&str) -> bool,
    context: &str,
) {
    let mut seen = BTreeSet::new();
    for page in 0..groups.div_ceil(20) + 1 {
        let result = fixture.search(
            query,
            SearchOptions {
                limit: 20,
                offset: page * 20,
                ..opts
            },
        );
        assert_eq!(result.total, groups, "{context} {query:?} page {page}");
        assert!(result.exhaustive_nb_hits, "{context} {query:?} page {page}");
        let hits = ids(&result);
        assert_eq!(
            hits.len(),
            groups.saturating_sub(page * 20).min(20),
            "{context} {query:?} page {page}: {hits:?}"
        );
        for id in hits {
            assert!(kept(&id), "{context} {query:?}: kept {id}");
            assert!(seen.insert(id[..3].to_string()), "{context}: {id} twice");
        }
    }
    assert_eq!(seen.len(), groups, "{context} {query:?}");
}

#[tokio::test]
async fn key_in_two_segments_counts_once() {
    for (name, settings) in [
        ("plain", settings("product_id")),
        ("custom ranking", custom("product_id")),
        ("sorted replica", sorted_replica("product_id")),
    ] {
        let mut fixture = Fixture::new(settings);
        for member in 0..3 {
            let records: Vec<_> = (0..60).map(|group| record(group, member)).collect();
            fixture.commit(&records);
        }
        assert_eq!(fixture.segments(), 3, "{name}");
        for query in QUERIES {
            for limit in [0, 1, 20, 1000] {
                let result = fixture.search(
                    query,
                    SearchOptions {
                        limit,
                        ..Default::default()
                    },
                );
                assert_eq!(result.total, 60, "{name} {query:?} limit {limit}");
            }
            assert_paged(
                &fixture,
                query,
                SearchOptions::default(),
                60,
                |id| id.ends_with("-2"),
                name,
            );
        }
    }
}

#[tokio::test]
async fn best_member_wins_when_it_arrives_in_a_later_commit() {
    for (name, settings, strictness) in [
        ("custom ranking", custom("product_id"), None),
        ("sorted replica", sorted_replica("product_id"), None),
        ("stored-record ranker", custom("product_id"), Some(50)),
    ] {
        let mut fixture = Fixture::new(settings);
        let early: Vec<_> = (0..60)
            .flat_map(|group| [record(group, 0), record(group, 1)])
            .collect();
        fixture.commit(&early);
        let late: Vec<_> = (0..60).map(|group| record(group, 2)).collect();
        fixture.commit(&late);
        assert_eq!(fixture.segments(), 2);
        for query in QUERIES {
            assert_paged(
                &fixture,
                query,
                SearchOptions {
                    relevancy_strictness: strictness,
                    ..Default::default()
                },
                60,
                |id| id.ends_with("-2"),
                name,
            );
        }
    }
}

#[tokio::test]
async fn filter_that_excludes_the_best_member_shows_the_next() {
    let mut fixture = Fixture::new(custom("product_id"));
    let records: Vec<_> = (0..60)
        .flat_map(|group| (0..3).map(move |member| record(group, member)))
        .collect();
    fixture.commit(&records);
    let filter = crate::filter_parser::parse_filter("member < 2").unwrap();
    for query in QUERIES {
        assert_paged(
            &fixture,
            query,
            SearchOptions {
                filter: Some(&filter),
                ..Default::default()
            },
            60,
            |id| id.ends_with("-1"),
            "filtered",
        );
    }
}

#[tokio::test]
async fn deleting_the_kept_record_promotes_the_next() {
    let mut fixture = Fixture::new(custom("product_id"));
    let records: Vec<_> = (0..60)
        .flat_map(|group| (0..3).map(move |member| record(group, member)))
        .collect();
    fixture.commit(&records);
    let kept: Vec<_> = (0..60).map(|group| format!("p{group:02}-2")).collect();
    fixture.delete(&kept);
    for query in QUERIES {
        assert_paged(
            &fixture,
            query,
            SearchOptions::default(),
            60,
            |id| id.ends_with("-1"),
            "kept deleted",
        );
    }
}

#[tokio::test]
async fn deleting_five_groups_and_one_member_of_five_more_reports_55() {
    let mut fixture = Fixture::new(settings("product_id"));
    for member in 0..3 {
        let records: Vec<_> = (0..60).map(|group| record(group, member)).collect();
        fixture.commit(&records);
    }
    let mut deleted: Vec<_> = (0..5)
        .flat_map(|group| (0..3).map(move |member| format!("p{group:02}-{member}")))
        .collect();
    deleted.extend((5..10).map(|group| format!("p{group:02}-1")));
    fixture.delete(&deleted);
    for when in ["before a merge", "after a merge"] {
        if when == "after a merge" {
            fixture.merge();
        }
        for query in QUERIES {
            for limit in [0, 20] {
                let result = fixture.search(
                    query,
                    SearchOptions {
                        limit,
                        ..Default::default()
                    },
                );
                assert_eq!(result.total, 55, "{when} {query:?} limit {limit}");
            }
        }
    }
}

/// Marks a record that does not hold the attribute at all.
const MISSING: &str = "<missing>";

/// 40 keys x 3 records written in objectID order, then 30 records cycling
/// through `others`, whose objectIDs sort below them. Such a record is never
/// dropped: without one key it is its own group, and a boolean groups by its
/// text; `other_groups` is how many groups the 30 make.
fn assert_key_row(
    attribute: &str,
    key: impl Fn(usize, usize) -> Value,
    others: &[Value],
    other_groups: usize,
) {
    let mut fixture = Fixture::new(settings(attribute));
    let mut records = Vec::new();
    for group in 0..40 {
        for member in 0..3 {
            let mut body = json!({
                "objectID": format!("r{group:02}-{member}"),
                "title": "item",
            });
            set_path(&mut body, attribute, key(group, member));
            records.push(body);
        }
    }
    for (i, value) in others.iter().cycle().take(30).enumerate() {
        let mut body = json!({"objectID": format!("a{i:02}"), "title": "item"});
        if *value != json!(MISSING) {
            set_path(&mut body, attribute, value.clone());
        }
        records.push(body);
    }
    fixture.commit(&records);
    let groups = 40 + other_groups;
    for query in QUERIES {
        for limit in [0, 20] {
            let result = fixture.search(
                query,
                SearchOptions {
                    limit,
                    ..Default::default()
                },
            );
            assert_eq!(result.total, groups, "{attribute} {query:?} limit {limit}");
        }
    }
    // Default empty-query order: objectID descending, so member 2 is kept.
    assert_paged(
        &fixture,
        "",
        SearchOptions::default(),
        groups,
        |id| id.starts_with('a') || id.ends_with("-2"),
        attribute,
    );
    assert_paged(
        &fixture,
        "item",
        SearchOptions::default(),
        groups,
        |_| true,
        attribute,
    );
}

/// Writes `value` at a dotted `path`, creating objects on the way.
fn set_path(body: &mut Value, path: &str, value: Value) {
    let mut target = body;
    let parts: Vec<_> = path.split('.').collect();
    for part in &parts[..parts.len() - 1] {
        target = target
            .as_object_mut()
            .unwrap()
            .entry(part.to_string())
            .or_insert_with(|| json!({}));
    }
    target[parts[parts.len() - 1]] = value;
}

#[tokio::test]
async fn string_keys_group() {
    // 10 nulls and 10 objects are 20 groups; 10 `true` are one.
    assert_key_row(
        "key",
        |group, _| json!(format!("k{group:02}")),
        &[json!(null), json!(true), json!({"inner": "x"})],
        21,
    );
}

#[tokio::test]
async fn integer_keys_group() {
    assert_key_row(
        "key",
        |group, _| json!(1000 + group),
        &[json!(null), json!(false)],
        16,
    );
}

/// 99.2 and 99.3 round to one group.
#[tokio::test]
async fn float_keys_group_on_their_rounded_value() {
    assert_key_row(
        "key",
        |group, member| json!(1000.0 + group as f64 + 0.1 * (member + 1) as f64),
        &[json!(null)],
        30,
    );
}

#[tokio::test]
async fn nested_keys_group() {
    assert_key_row(
        "author.name",
        |group, _| json!(format!("a{group:02}")),
        &[json!(null), json!(true)],
        16,
    );
}

/// `"7"`, `7` and `7.2` are one group, as today's stored-value grouping has it.
#[tokio::test]
async fn a_string_and_numbers_with_the_same_decimal_text_group() {
    assert_key_row(
        "key",
        |group, member| match member {
            0 => json!(format!("{}", 100 + group)),
            1 => json!(100 + group),
            _ => json!(100.0 + group as f64 + 0.2),
        },
        &[json!(null)],
        30,
    );
}

/// A one-value array groups with its scalar; two or more values, in one
/// column or two, make the record its own group.
#[tokio::test]
async fn arrays_with_one_value_group_and_longer_arrays_are_their_own_groups() {
    assert_key_row(
        "key",
        |group, member| match member {
            1 => json!([format!("k{group:02}")]),
            _ => json!(format!("k{group:02}")),
        },
        &[json!(["x", "y"]), json!(["x", 1]), json!([1, 2])],
        30,
    );
}

#[tokio::test]
async fn records_without_one_key_are_each_their_own_group() {
    assert_key_row(
        "key",
        |group, _| json!(format!("k{group:02}")),
        &[
            json!(MISSING),
            json!(null),
            json!({"inner": "x"}),
            json!([]),
        ],
        30,
    );
}

/// `true` and `"true"` are one group, `false` another; nulls stay apart.
#[tokio::test]
async fn booleans_group_by_their_text() {
    // 8 `true`, 8 `"true"`, 7 `false`, 7 nulls.
    assert_key_row(
        "key",
        |group, _| json!(format!("k{group:02}")),
        &[json!(true), json!("true"), json!(false), json!(null)],
        9,
    );
}

/// The kept member is the one written last (highest `rank` and objectID).
fn keyed(prefix: &str, group: usize, member: usize, key: Value) -> Value {
    json!({
        "objectID": format!("{prefix}{group:02}-{member}"),
        "title": "item",
        "mixed_key": key,
        "rank": group * 3 + member,
    })
}

/// `"107"` in two segments and `107` in a third: one group each, in the
/// count and on every page.
#[tokio::test]
async fn a_string_in_one_segment_and_its_number_in_another_are_one_group() {
    let mut fixture = Fixture::new(custom("mixed_key"));
    for member in 0..3 {
        let records: Vec<_> = (0..60)
            .map(|group| {
                let key = if member == 2 {
                    json!(100 + group)
                } else {
                    json!(format!("{}", 100 + group))
                };
                keyed("m", group, member, key)
            })
            .collect();
        fixture.commit(&records);
    }
    assert_eq!(fixture.segments(), 3);
    for query in QUERIES {
        assert_paged(
            &fixture,
            query,
            SearchOptions::default(),
            60,
            |id| id.ends_with("-2"),
            "across segments",
        );
    }
}

/// `"007"` is not the decimal text of 7, so it is its own group, in a
/// segment that holds strings and numbers.
#[tokio::test]
async fn a_zero_padded_string_and_its_number_are_two_groups() {
    let mut fixture = Fixture::new(custom("mixed_key"));
    fixture.commit(&[
        keyed("z", 0, 0, json!("007")),
        keyed("z", 0, 1, json!("007")),
        keyed("z", 1, 0, json!(7)),
        keyed("z", 1, 1, json!("7")),
    ]);
    for query in QUERIES {
        assert_paged(
            &fixture,
            query,
            SearchOptions::default(),
            2,
            |id| id.ends_with("-1"),
            "zero padded",
        );
    }
}

/// Keyless records with the same document number in two segments stay two
/// groups; a boolean `true` in one segment and the string `"true"` in the
/// other are one, in the count and on the pages.
#[tokio::test]
async fn own_groups_and_boolean_text_hold_across_segments() {
    let mut fixture = Fixture::new(custom("mixed_key"));
    // Document 0 of each segment has no key; document 1 holds `true`.
    fixture.commit(&[
        json!({"objectID": "kaa", "title": "item", "rank": 1}),
        keyed("tr", 0, 0, json!(true)),
    ]);
    fixture.commit(&[
        json!({"objectID": "kbb", "title": "item", "rank": 2}),
        keyed("tr", 0, 1, json!("true")),
    ]);
    assert_eq!(fixture.segments(), 2);
    for query in QUERIES {
        assert_paged(
            &fixture,
            query,
            SearchOptions::default(),
            3,
            |id| id != "tr00-0",
            "across segments",
        );
    }
}

/// A segment holding each key as a number and as a string, with room for
/// the count but not for its map of integer terms: each kept hit's term is
/// read on its own, so no group splits.
#[tokio::test]
async fn mixed_keys_past_the_map_budget_still_page_each_group_once() {
    let mut fixture = Fixture::new(custom("mixed_key"));
    // Numbers fill the first two blocks of 64 documents, so the count holds
    // its number list (1,024 slots, 8 KiB) before a ranked collector reads
    // the first string. The count's 60 term hashes still fit beside it; the
    // map of 60 integer terms (960 bytes) does not.
    let records: Vec<_> = (0..3)
        .flat_map(|member| {
            (0..60).map(move |group| {
                let key = if member == 2 {
                    json!(format!("{}", 100 + group))
                } else {
                    json!(100 + group)
                };
                keyed("m", group, member, key)
            })
        })
        .collect();
    fixture.commit(&records);
    let _guard = fixture
        .manager
        .cap_distinct_groups_for_test("mixed_key", 9_000);
    for query in QUERIES {
        assert_paged(
            &fixture,
            query,
            SearchOptions::default(),
            60,
            |id| id.ends_with("-2"),
            "capped mix",
        );
    }
}

/// Two of 60 and two of 120 terms match: the count hashes the matching
/// ordinals one by one, in segments whose dictionaries differ.
#[tokio::test]
async fn few_matching_keys_in_large_dictionaries_count_once() {
    let mut fixture = Fixture::new(settings("product_id"));
    let record = |id: String, key: String, pick: bool| json!({"objectID": id, "title": "item", "product_id": key, "pick": u8::from(pick)});
    let first: Vec<_> = (0..60)
        .map(|g| record(format!("s{g:02}-a"), format!("g{g:02}"), g < 2))
        .collect();
    fixture.commit(&first);
    // `g00`, `g00b`, `g01`, `g01b`, ...: the picked keys' ordinals differ
    // from the first segment's.
    let second: Vec<_> = (0..60)
        .flat_map(|g| {
            [
                record(format!("s{g:02}-b"), format!("g{g:02}"), g < 2),
                record(format!("s{g:02}-c"), format!("g{g:02}b"), false),
            ]
        })
        .collect();
    fixture.commit(&second);
    assert_eq!(fixture.segments(), 2);
    let filter = crate::filter_parser::parse_filter("pick = 1").unwrap();
    for query in QUERIES {
        for limit in [0, 20] {
            let result = fixture.search(
                query,
                SearchOptions {
                    filter: Some(&filter),
                    limit,
                    ..Default::default()
                },
            );
            assert_eq!(result.total, 2, "{query:?} limit {limit}");
            assert_eq!(ids(&result).len(), limit.min(2), "{query:?} limit {limit}");
        }
    }
}

/// The cap's flag reaches the search result through the ranked and the
/// count-only paths; under room to spare the same search is exact.
#[tokio::test]
async fn count_past_the_cap_reaches_the_result_as_not_exhaustive() {
    let mut fixture = Fixture::new(custom("capped_key"));
    for member in 0..2 {
        let records: Vec<_> = (0..2000)
            .map(|group| {
                json!({
                    "objectID": format!("c{group:04}-{member}"),
                    "title": "item",
                    "capped_key": group,
                    "rank": member,
                })
            })
            .collect();
        fixture.commit(&records);
    }
    for (cap, exhaustive) in [(Some(1024), false), (None, true)] {
        let _guard = cap.map(|bytes| {
            fixture
                .manager
                .cap_distinct_groups_for_test("capped_key", bytes)
        });
        for query in QUERIES {
            for limit in [0, 20] {
                let result = fixture.search(
                    query,
                    SearchOptions {
                        limit,
                        ..Default::default()
                    },
                );
                let context = format!("cap {cap:?} {query:?} limit {limit}");
                assert_eq!(result.exhaustive_nb_hits, exhaustive, "{context}");
                if exhaustive {
                    assert_eq!(result.total, 2000, "{context}");
                } else {
                    assert!(result.total > 2000, "{context}: {}", result.total);
                }
            }
        }
    }
}
