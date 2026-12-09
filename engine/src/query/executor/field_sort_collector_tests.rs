//! The objectID order compares per-segment ordinals and decodes strings only
//! for each segment's retained window; these tests pin the decode bound and
//! byte-identical order against an independent full sort.
use super::field_sort_collector::FieldSortCollector;
use crate::types::{Document, SortOrder};
use rand::{rngs::StdRng, Rng, SeedableRng};
use serde_json::json;
use std::cmp::Ordering;
use std::collections::HashMap;
use tantivy::collector::Count;
use tantivy::columnar::Cardinality;
use tantivy::query::{AllQuery, Query, TermQuery};
use tantivy::schema::{IndexRecordOption, Value};
use tantivy::{DocAddress, Score, TantivyDocument, Term};

struct Corpus {
    _directory: tempfile::TempDir,
    index: crate::Index,
    // objectID -> (n, bucket) of every live record.
    live: HashMap<String, (i64, u32)>,
}

/// Several commits without merging give several segments; deletions remove
/// records from earlier segments so dead ordinals stay in their dictionaries.
fn corpus(seed: u64, records: usize, segments: usize) -> Corpus {
    let mut rng = StdRng::seed_from_u64(seed);
    let directory = tempfile::TempDir::new().unwrap();
    let index = crate::Index::create_in_dir(directory.path()).unwrap();
    let id_field = index.inner().schema().get_field("_id").unwrap();
    let mut live = HashMap::new();
    let mut written = Vec::new();
    for segment in 0..segments {
        let mut writer = index
            .inner()
            .writer_with_num_threads(1, 31_000_000)
            .unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        for _ in 0..records / segments {
            // Shared prefixes, mixed lengths and non-ASCII bytes exercise
            // bytewise order; a numeric-looking id must still sort as text.
            let id = match rng.gen_range(0..4) {
                0 => format!("{}", rng.gen_range(0..100_000)),
                1 => format!("sku-{:05}", rng.gen_range(0..100_000)),
                2 => format!("sku-{}é{}", rng.gen_range(0..50), rng.gen_range(0..1000)),
                _ => (0..rng.gen_range(1..12))
                    .map(|_| rng.gen_range(b'A'..=b'z') as char)
                    .collect(),
            };
            if live.contains_key(&id) {
                continue;
            }
            let n = rng.gen_range(0..5);
            let bucket = rng.gen_range(0..10);
            let document = Document::from_json(&json!({
                "objectID": id, "n": n, "bucket": bucket.to_string()
            }))
            .unwrap();
            writer
                .add_document(index.converter().to_tantivy(&document, None).unwrap())
                .unwrap();
            live.insert(id.clone(), (n, bucket));
            written.push(id);
        }
        if segment > 0 {
            for _ in 0..written.len() / 10 {
                let id = written[rng.gen_range(0..written.len())].clone();
                if live.remove(&id).is_some() {
                    writer.delete_term(Term::from_field_text(id_field, &id));
                }
            }
        }
        writer.commit().unwrap();
    }
    index.reload().unwrap().build();
    Corpus {
        _directory: directory,
        index,
        live,
    }
}

fn bucket_query(index: &crate::Index, buckets: u32) -> Box<dyn Query> {
    if buckets >= 10 {
        return Box::new(AllQuery);
    }
    let field = index.inner().schema().get_field("_json_filter").unwrap();
    let clauses = (0..buckets)
        .map(|bucket| {
            let mut term = Term::from_field_json_path(field, "bucket", false);
            term.append_type_and_str(&bucket.to_string());
            (
                tantivy::query::Occur::Should,
                Box::new(TermQuery::new(term, IndexRecordOption::Basic)) as Box<dyn Query>,
            )
        })
        .collect();
    Box::new(tantivy::query::BooleanQuery::new(clauses))
}

fn ids(index: &crate::Index, addresses: &[DocAddress]) -> Vec<String> {
    let searcher = index.reader().searcher();
    let id_field = index.inner().schema().get_field("_id").unwrap();
    addresses
        .iter()
        .map(|address| {
            let document: TantivyDocument = searcher.doc(*address).unwrap();
            document
                .get_first(id_field)
                .and_then(|v| v.as_str())
                .unwrap()
                .to_string()
        })
        .collect()
}

fn collect(
    index: &crate::Index,
    query: &dyn Query,
    fields: &[(&str, SortOrder)],
    window: usize,
) -> (Vec<String>, usize) {
    let searcher = index.reader().searcher();
    let json_field = index.inner().schema().get_field("_json_filter").unwrap();
    let collector = FieldSortCollector::new(
        fields
            .iter()
            .map(|(name, order)| (name.to_string(), order.clone()))
            .collect(),
        window,
        json_field,
    );
    let conversions = collector.conversion_counter();
    let (_, hits) = searcher.search(query, &(Count, collector)).unwrap();
    let addresses: Vec<_> = hits.into_iter().map(|(_, address)| address).collect();
    (
        ids(index, &addresses),
        conversions.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// Full sort of every live match, as the exact order before this change
/// defined it: objectID by byte order (String::cmp), numeric keys first.
fn reference(
    corpus: &Corpus,
    buckets: u32,
    fields: &[(&str, SortOrder)],
    window: usize,
) -> Vec<String> {
    let mut matches: Vec<_> = corpus
        .live
        .iter()
        .filter(|(_, (_, bucket))| *bucket < buckets)
        .collect();
    matches.sort_by(|a, b| {
        let (a_id, a_n, b_id, b_n) = (a.0.as_str(), a.1 .0, b.0.as_str(), b.1 .0);
        fields.iter().fold(Ordering::Equal, |order, (name, sort)| {
            order.then_with(|| {
                let natural = if *name == "objectID" {
                    a_id.as_bytes().cmp(b_id.as_bytes())
                } else {
                    a_n.cmp(&b_n)
                };
                if matches!(sort, SortOrder::Asc) {
                    natural
                } else {
                    natural.reverse()
                }
            })
        })
    });
    matches
        .into_iter()
        .take(window)
        .map(|(id, _)| id.clone())
        .collect()
}

#[test]
fn object_id_order_decodes_only_each_segments_retained_window() {
    let corpus = corpus(7, 3_000, 3);
    let segments = corpus.index.reader().searcher().segment_readers().len();
    assert!(segments >= 3, "the bound needs several segments");
    for window in [1, 10, 50] {
        let (order, conversions) = collect(
            &corpus.index,
            &AllQuery,
            &[("objectID", SortOrder::Desc)],
            window,
        );
        assert_eq!(
            order,
            reference(&corpus, 10, &[("objectID", SortOrder::Desc)], window)
        );
        assert!(
            conversions <= segments * window,
            "window {window}: {conversions} objectID strings decoded for {} matches \
             in {segments} segments; the bound is segments x window",
            corpus.live.len()
        );
    }
}

#[test]
fn object_id_order_matches_a_full_sort_on_random_segmented_corpora() {
    let orders: [&[(&str, SortOrder)]; 3] = [
        &[("objectID", SortOrder::Desc)],
        &[("objectID", SortOrder::Asc)],
        &[("n", SortOrder::Asc), ("objectID", SortOrder::Desc)],
    ];
    for seed in 0..6 {
        let corpus = corpus(seed, 1_200, 4);
        assert!(corpus.index.reader().searcher().segment_readers().len() > 1);
        for buckets in [1, 5, 10] {
            let query = bucket_query(&corpus.index, buckets);
            let total = corpus.live.values().filter(|(_, b)| *b < buckets).count();
            // Page 0, a deep page, hitsPerPage 1 and 1000, and past the end.
            for window in [1, 20, 37 + 20, 1000, total + 5] {
                for fields in orders {
                    let (order, _) = collect(&corpus.index, query.as_ref(), fields, window);
                    assert_eq!(
                        order,
                        reference(&corpus, buckets, fields, window),
                        "seed {seed}, buckets {buckets}, window {window}, fields {fields:?}"
                    );
                }
            }
        }
    }
}

/// One segment per batch, never merged. A `false` flag writes the record
/// without its `_id` column value; its stored JSON still holds the objectID.
fn segments(batches: &[Vec<(String, u32, bool)>]) -> (tempfile::TempDir, crate::Index) {
    let directory = tempfile::TempDir::new().unwrap();
    let index = crate::Index::create_in_dir(directory.path()).unwrap();
    let id_field = index.inner().schema().get_field("_id").unwrap();
    for batch in batches {
        let mut writer = index
            .inner()
            .writer_with_num_threads(1, 31_000_000)
            .unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        for (id, bucket, with_id) in batch {
            let document =
                Document::from_json(&json!({"objectID": id, "bucket": bucket.to_string()}))
                    .unwrap();
            let full = index.converter().to_tantivy(&document, None).unwrap();
            let mut written = TantivyDocument::new();
            for (field, value) in full.field_values() {
                if *with_id || field != id_field {
                    written.add_field_value(field, &tantivy::schema::OwnedValue::from(value));
                }
            }
            writer.add_document(written).unwrap();
        }
        writer.commit().unwrap();
    }
    index.reload().unwrap().build();
    (directory, index)
}

/// objectID of each address, read from the stored filter JSON (present
/// whether or not the record has an `_id` column value).
fn stored_ids(index: &crate::Index, addresses: &[DocAddress]) -> Vec<String> {
    let searcher = index.reader().searcher();
    let json_field = index.inner().schema().get_field("_json_filter").unwrap();
    addresses
        .iter()
        .map(|address| {
            let document: TantivyDocument = searcher.doc(*address).unwrap();
            let json = tantivy::schema::OwnedValue::from(document.get_first(json_field).unwrap());
            let tantivy::schema::OwnedValue::Object(pairs) = json else {
                panic!("filter JSON is not an object")
            };
            pairs
                .into_iter()
                .find(|(key, _)| key == "objectID")
                .and_then(|(_, value)| match value {
                    tantivy::schema::OwnedValue::Str(id) => Some(id),
                    _ => None,
                })
                .unwrap()
        })
        .collect()
}

fn sorted_addresses(
    index: &crate::Index,
    query: &dyn Query,
    order: SortOrder,
    window: usize,
) -> Vec<(Score, DocAddress)> {
    let searcher = index.reader().searcher();
    let json_field = index.inner().schema().get_field("_json_filter").unwrap();
    let collector =
        FieldSortCollector::new(vec![("objectID".to_string(), order)], window, json_field);
    searcher.search(query, &collector).unwrap()
}

#[test]
fn segments_with_and_without_a_full_object_id_column_merge_in_one_order() {
    let mut rng = StdRng::seed_from_u64(11);
    let mut batch = |missing: bool| -> Vec<(String, u32, bool)> {
        (0..300)
            .map(|_| {
                let id = format!("id-{:06}", rng.gen_range(0..1_000_000));
                // Records spread through the order lack the column value.
                (id, 0, !(missing && rng.gen_range(0..4) == 0))
            })
            .collect()
    };
    let batches = [batch(false), batch(true), batch(false)];
    let (_directory, index) = segments(&batches);
    let searcher = index.reader().searcher();
    let cardinalities: Vec<_> = searcher
        .segment_readers()
        .iter()
        .map(|reader| {
            reader
                .fast_fields()
                .str("_id")
                .unwrap()
                .unwrap()
                .ords()
                .get_cardinality()
        })
        .collect();
    assert_eq!(
        cardinalities
            .iter()
            .filter(|c| **c == Cardinality::Full)
            .count(),
        2
    );
    assert_eq!(cardinalities.len(), 3, "{cardinalities:?}");

    let mut all: Vec<String> = batches
        .iter()
        .flatten()
        .map(|(id, ..)| id.clone())
        .collect();
    for order in [SortOrder::Desc, SortOrder::Asc] {
        all.sort_by(|a, b| match order {
            SortOrder::Asc => a.as_bytes().cmp(b.as_bytes()),
            SortOrder::Desc => b.as_bytes().cmp(a.as_bytes()),
        });
        for window in [1, 25, 300, all.len()] {
            let hits = sorted_addresses(&index, &AllQuery, order.clone(), window);
            let addresses: Vec<_> = hits.into_iter().map(|(_, address)| address).collect();
            assert_eq!(
                stored_ids(&index, &addresses),
                all[..window],
                "{order:?}, window {window}"
            );
        }
    }
}

/// Equal objectIDs in different segments: higher score first, then the
/// lower address, exactly as the full sort orders them.
#[test]
fn duplicate_object_ids_across_segments_break_ties_by_score_then_address() {
    let mut rng = StdRng::seed_from_u64(5);
    let batches: Vec<Vec<(String, u32, bool)>> = (0..3)
        .map(|_| {
            (0..200)
                .map(|_| {
                    let id = format!("dup-{:02}", rng.gen_range(0..30));
                    (id, rng.gen_range(0..10), true)
                })
                .collect()
        })
        .collect();
    let (_directory, index) = segments(&batches);
    // Boost each bucket differently so equal ids carry different scores.
    let field = index.inner().schema().get_field("_json_filter").unwrap();
    let query = tantivy::query::BooleanQuery::new(
        (0..10)
            .map(|bucket: u32| {
                let mut term = Term::from_field_json_path(field, "bucket", false);
                term.append_type_and_str(&bucket.to_string());
                let clause: Box<dyn Query> = Box::new(tantivy::query::BoostQuery::new(
                    Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
                    1.0 + bucket as f32,
                ));
                (tantivy::query::Occur::Should, clause)
            })
            .collect(),
    );
    let searcher = index.reader().searcher();
    let mut every: Vec<(Score, DocAddress)> = searcher
        .search(
            &query,
            &tantivy::collector::TopDocs::with_limit(1_000).order_by_score(),
        )
        .unwrap();
    assert_eq!(every.len(), 600);
    let every_ids = stored_ids(&index, &every.iter().map(|(_, a)| *a).collect::<Vec<_>>());
    let id_of: HashMap<DocAddress, String> = every
        .iter()
        .map(|(_, address)| *address)
        .zip(every_ids)
        .collect();
    let distinct_scores: std::collections::BTreeSet<u32> =
        every.iter().map(|(score, _)| score.to_bits()).collect();
    assert!(distinct_scores.len() > 5, "scores must differ");

    for order in [SortOrder::Desc, SortOrder::Asc] {
        every.sort_by(|(a_score, a), (b_score, b)| {
            let ids = id_of[a].as_bytes().cmp(id_of[b].as_bytes());
            match order {
                SortOrder::Asc => ids,
                SortOrder::Desc => ids.reverse(),
            }
            .then(b_score.total_cmp(a_score))
            .then(a.cmp(b))
        });
        for window in [1, 7, 50, 600] {
            let got: Vec<DocAddress> = sorted_addresses(&index, &query, order.clone(), window)
                .into_iter()
                .map(|(_, address)| address)
                .collect();
            let want: Vec<DocAddress> = every[..window].iter().map(|(_, a)| *a).collect();
            assert_eq!(got, want, "{order:?}, window {window}");
        }
    }
}

/// The empty query's default objectID order through the request path, with
/// an offset and facet counts, over segments with deletions.
#[tokio::test]
async fn empty_query_page_and_facets_through_the_request_path() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = crate::IndexManager::new(temp.path());
    manager.create_tenant("pages").unwrap();
    crate::index::settings::IndexSettings {
        attributes_for_faceting: vec!["bucket".into()],
        ..Default::default()
    }
    .save(temp.path().join("pages/settings.json"))
    .unwrap();
    manager.invalidate_settings_cache("pages");

    let mut rng = StdRng::seed_from_u64(3);
    let mut live: HashMap<String, u32> = HashMap::new();
    let mut used = std::collections::HashSet::new();
    for _ in 0..4 {
        let docs: Vec<Document> = (0..250)
            .map(|_| {
                // Every id is new: no upserts, so `live` is exactly the index.
                let id = loop {
                    let id = format!("p{}", rng.gen_range(0..1_000_000));
                    if used.insert(id.clone()) {
                        break id;
                    }
                };
                let bucket = rng.gen_range(0..4);
                live.insert(id.clone(), bucket);
                Document::from_json(&json!({"objectID": id, "bucket": bucket.to_string()})).unwrap()
            })
            .collect();
        manager.add_documents_sync("pages", docs).await.unwrap();
        let doomed: Vec<String> = live.keys().take(20).cloned().collect();
        for id in &doomed {
            live.remove(id);
        }
        manager
            .delete_documents_sync("pages", doomed)
            .await
            .unwrap();
    }
    let segments = manager
        .get_or_load("pages")
        .unwrap()
        .reader()
        .searcher()
        .segment_readers()
        .len();
    assert!(segments > 1, "{segments} segments");

    let mut want: Vec<&String> = live.keys().collect();
    // String order is byte order.
    want.sort_by(|a, b| b.cmp(a));
    let mut want_buckets: HashMap<String, u64> = HashMap::new();
    for bucket in live.values() {
        *want_buckets.entry(bucket.to_string()).or_default() += 1;
    }
    let facets = [crate::types::FacetRequest {
        field: "bucket".into(),
        path: "/bucket".into(),
        value_query: None,
    }];
    for (offset, limit) in [(0, 20), (40, 20), (want.len() - 5, 20)] {
        let (result, phases) = super::capture_query_phase_reports(|| {
            manager.search_with_options(
                "pages",
                "",
                &crate::index::SearchOptions {
                    offset,
                    facets: Some(&facets),
                    ..crate::index::SearchOptions::with_limit(limit)
                },
            )
        });
        let result = result.unwrap();
        if offset == 0 {
            let offered: usize = phases.iter().map(|p| p.candidates_collected).sum();
            assert!(
                offered <= segments * 50,
                "facet page offered {offered}: {phases:?}"
            );
        }
        let got: Vec<&String> = result.documents.iter().map(|d| &d.document.id).collect();
        let page: Vec<&String> = want.iter().skip(offset).take(limit).copied().collect();
        assert_eq!(got, page, "offset {offset}");
        assert_eq!(result.total, live.len(), "offset {offset}");
        let got_buckets: HashMap<String, u64> = result.facets["bucket"]
            .iter()
            .map(|count| (count.path.clone(), count.count))
            .collect();
        assert_eq!(got_buckets, want_buckets, "offset {offset}");
    }
}

/// Default empty-query pages must read a small suffix of each ID dictionary,
/// rather than offering every live record to the sorting collector. The full
/// independent string sort pins byte ordering, deletes and offset semantics.
#[test]
fn empty_object_id_page_avoids_collecting_every_record() {
    let corpus = corpus(27, 12_000, 4);
    let index = &corpus.index;
    let searcher = index.reader().searcher();
    let order = crate::types::Sort::ByField {
        field: "objectID".into(),
        order: SortOrder::Desc,
    };
    let executor = super::QueryExecutor::new(index.converter(), index.inner().schema());
    for (offset, limit) in [(0, 20), (17, 20), (corpus.live.len() - 5, 20), (0, 0)] {
        let (result, phases) = super::capture_query_phase_reports(|| {
            executor.execute_with_facets(
                &searcher,
                Box::new(AllQuery),
                None,
                &super::FacetSearchParams {
                    sort: Some(&order),
                    limit,
                    offset,
                    has_text_query: false,
                    facet_requests: None,
                    distinct_count: None,
                },
            )
        });
        let result = result.unwrap();
        let expected: Vec<_> = reference(
            &corpus,
            10,
            &[("objectID", SortOrder::Desc)],
            offset + limit,
        )
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect();
        let actual: Vec<_> = result
            .documents
            .iter()
            .map(|d| d.document.id.clone())
            .collect();
        assert_eq!(actual, expected, "offset {offset}");
        assert_eq!(result.total, corpus.live.len());
        assert!(result.exhaustive_nb_hits);
        assert!(result.documents.iter().all(|d| d.score == 1.0));
        let offered: usize = phases.iter().map(|p| p.candidates_collected).sum();
        assert!(
            offered <= searcher.segment_readers().len() * (offset + limit),
            "offered {offered} records for a {offset}+{limit} page: {phases:?}",
        );
    }
}

/// A non-all-matches query must retain its filtered page and exact total.
/// Merely asking for descending IDs never permits skipping the predicate.
#[test]
fn filtered_object_id_page_keeps_the_matching_collector() {
    let corpus = corpus(91, 3_000, 3);
    let index = &corpus.index;
    let searcher = index.reader().searcher();
    let executor = super::QueryExecutor::new(index.converter(), index.inner().schema());
    let order = crate::types::Sort::ByField {
        field: "objectID".into(),
        order: SortOrder::Desc,
    };
    let result = executor
        .execute_with_facets(
            &searcher,
            bucket_query(index, 2),
            None,
            &super::FacetSearchParams {
                sort: Some(&order),
                limit: 20,
                offset: 7,
                has_text_query: false,
                facet_requests: None,
                distinct_count: None,
            },
        )
        .unwrap();
    let expected: Vec<_> = reference(&corpus, 2, &[("objectID", SortOrder::Desc)], 27)
        .into_iter()
        .skip(7)
        .collect();
    let actual: Vec<_> = result
        .documents
        .iter()
        .map(|d| d.document.id.clone())
        .collect();
    assert_eq!(actual, expected);
    assert_eq!(
        result.total,
        corpus
            .live
            .values()
            .filter(|(_, bucket)| *bucket < 2)
            .count()
    );
}

#[test]
fn nonempty_query_keeps_the_existing_object_id_collector() {
    let corpus = corpus(23, 1_200, 3);
    let index = &corpus.index;
    let executor =
        super::QueryExecutor::new(index.converter(), index.inner().schema()).with_query("*".into());
    let order = crate::types::Sort::ByField {
        field: "objectID".into(),
        order: SortOrder::Desc,
    };
    let (result, phases) = super::capture_query_phase_reports(|| {
        executor.execute_with_sort(
            &index.reader().searcher(),
            Box::new(AllQuery),
            None,
            Some(&order),
            20,
            true,
        )
    });
    let result = result.unwrap();
    assert_eq!(result.total, corpus.live.len());
    assert_eq!(
        phases.iter().map(|p| p.candidates_collected).sum::<usize>(),
        corpus.live.len()
    );
    let actual: Vec<_> = result
        .documents
        .iter()
        .map(|d| d.document.id.clone())
        .collect();
    assert_eq!(
        actual,
        reference(&corpus, 10, &[("objectID", SortOrder::Desc)], 20)
    );
}

#[test]
fn incomplete_id_column_keeps_the_existing_object_id_collector() {
    let batches = vec![vec![
        ("has-id".into(), 0, true),
        ("missing-id".into(), 1, false),
    ]];
    let (_directory, index) = segments(&batches);
    assert!(
        super::object_id_page::backward(&index.reader().searcher(), 20)
            .unwrap()
            .is_none()
    );
}

#[test]
fn constrained_boolean_all_is_not_an_empty_query() {
    let corpus = corpus(17, 600, 2);
    let index = &corpus.index;
    let query = tantivy::query::BooleanQuery::with_minimum_required_clauses(
        vec![(
            tantivy::query::Occur::Should,
            Box::new(AllQuery) as Box<dyn Query>,
        )],
        2,
    );
    assert_eq!(index.reader().searcher().search(&query, &Count).unwrap(), 0);
    let sort = crate::types::Sort::ByField {
        field: "objectID".into(),
        order: SortOrder::Desc,
    };
    let result = super::QueryExecutor::new(index.converter(), index.inner().schema())
        .execute_with_sort(
            &index.reader().searcher(),
            Box::new(query),
            None,
            Some(&sort),
            20,
            false,
        )
        .unwrap();
    assert_eq!(
        result.total, 0,
        "one should clause cannot meet a minimum of two"
    );
    assert!(result.documents.is_empty());
}

#[test]
fn long_deleted_id_suffix_keeps_the_cheap_live_record_collector() {
    let temp = tempfile::TempDir::new().unwrap();
    let index = crate::Index::create_in_dir(temp.path()).unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    for i in 0..2000 {
        let document = Document::from_json(&json!({"objectID":format!("r{i:04}")})).unwrap();
        writer
            .add_document(index.converter().to_tantivy(&document, None).unwrap())
            .unwrap();
    }
    writer.commit().unwrap();
    let id = index.inner().schema().get_field("_id").unwrap();
    for i in 100..2000 {
        writer.delete_term(Term::from_field_text(id, &format!("r{i:04}")));
    }
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    let searcher = index.reader().searcher();
    assert_eq!(searcher.num_docs(), 100);
    assert!(
        super::object_id_page::backward(&searcher, 20)
            .unwrap()
            .is_none(),
        "a long deleted suffix must stop dictionary probing and retain the existing collector"
    );
    let sort = crate::types::Sort::ByField {
        field: "objectID".into(),
        order: SortOrder::Desc,
    };
    let result = super::QueryExecutor::new(index.converter(), index.inner().schema())
        .execute_with_sort(&searcher, Box::new(AllQuery), None, Some(&sort), 20, false)
        .unwrap();
    assert_eq!(result.total, 100);
    let ids: Vec<_> = result
        .documents
        .iter()
        .map(|d| d.document.id.clone())
        .collect();
    assert_eq!(
        ids,
        (80..100)
            .rev()
            .map(|i| format!("r{i:04}"))
            .collect::<Vec<_>>()
    );
}
