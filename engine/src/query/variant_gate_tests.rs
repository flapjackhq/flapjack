use crate::{
    index::settings::IndexSettings,
    query::QueryParser,
    types::{Document, Query},
    IndexManager,
};
use serde_json::json;
use tantivy::schema::IndexRecordOption;

#[tokio::test]
async fn empty_changed_clause_builds_no_unchanged_word_scorer_in_that_segment() {
    let tmp = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant("gate").unwrap();
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["title".into()]),
        ..Default::default()
    };
    settings
        .save(tmp.path().join("gate/settings.json"))
        .unwrap();
    manager.invalidate_settings_cache("gate");
    let index = manager.get_or_load("gate").unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    let doc =
        Document::from_json(&json!({"objectID":"present","title":"cedar shoe rack"})).unwrap();
    writer
        .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
        .unwrap();
    writer.commit().unwrap();
    for i in 0..4096 {
        let doc = Document::from_json(
            &json!({"objectID":format!("absent-{i}"),"title":"cedar shoe filler rack"}),
        )
        .unwrap();
        writer
            .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
            .unwrap();
    }
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    let searcher = index.reader().searcher();
    assert_eq!(searcher.segment_readers().len(), 2);
    let schema = index.inner().schema();
    let exact = schema.get_field("_json_exact").unwrap();
    let empty_segment = searcher
        .segment_readers()
        .iter()
        .find(|r| {
            r.inverted_index(exact)
                .unwrap()
                .read_postings(
                    &tantivy::Term::from_field_text(exact, "title\0sfiller"),
                    IndexRecordOption::Basic,
                )
                .unwrap()
                .is_some()
        })
        .unwrap()
        .segment_id();
    let parser = QueryParser::new_with_weights(
        &schema,
        vec![schema.get_field("_json_search").unwrap()],
        vec![1.0],
        vec!["title".into()],
    )
    .with_exact_field(exact)
    .with_query_type("prefixNone");
    let query = parser
        .parse_split_alternative(
            &Query {
                text: "cedar shoe rack".into(),
            },
            &[crate::query::splitting::SplitPair {
                start: 6,
                left_end: 10,
                end: 15,
            }],
        )
        .unwrap();
    let ((count, hits), built) = crate::query::typo_terms::capture_scorer_builds(|| {
        searcher
            .search(
                query.as_ref(),
                &(
                    tantivy::collector::Count,
                    tantivy::collector::DocSetCollector,
                ),
            )
            .unwrap()
    });
    let baseline = parser
        .with_variant_early_stop_disabled(true)
        .parse_split_alternative(
            &Query {
                text: "cedar shoe rack".into(),
            },
            &[crate::query::splitting::SplitPair {
                start: 6,
                left_end: 10,
                end: 15,
            }],
        )
        .unwrap();
    let ((old_count, old_hits), old_built) =
        crate::query::typo_terms::capture_scorer_builds(|| {
            searcher
                .search(
                    baseline.as_ref(),
                    &(
                        tantivy::collector::Count,
                        tantivy::collector::DocSetCollector,
                    ),
                )
                .unwrap()
        });
    assert_eq!((count, &hits), (old_count, &old_hits));
    assert!(old_built
        .iter()
        .any(|((segment, term), n)| *segment == empty_segment
            && term.ends_with(b"cedar")
            && *n > 0));
    assert_eq!(count, 1);
    assert_eq!(hits.len(), 1);
    assert_ne!(
        searcher
            .segment_reader(hits.iter().next().unwrap().segment_ord)
            .segment_id(),
        empty_segment
    );
    let empty_builds: usize = built
        .iter()
        .filter(|((segment, term), _)| *segment == empty_segment && term.ends_with(b"cedar"))
        .map(|(_, n)| *n)
        .sum();
    assert_eq!(
        empty_builds, 0,
        "a proven-empty changed clause must avoid the unchanged cedar scorer"
    );
    assert!(built
        .iter()
        .any(|((segment, term), count)| *segment != empty_segment
            && term.ends_with(b"cedar")
            && *count > 0));
    manager.graceful_shutdown().await;
}

#[test]
fn ineligible_split_clauses_keep_native_query_and_report_distinct_reasons() {
    use super::variant_gate::{self, Reason};
    use tantivy::query::{AllQuery, EmptyQuery, Occur};
    let schema = {
        let mut s = tantivy::schema::Schema::builder();
        s.add_text_field("title", tantivy::schema::TEXT);
        s.build()
    };
    let parser = || QueryParser::new(&schema, vec![schema.get_field("title").unwrap()]);
    let parse = |p: QueryParser| {
        p.parse_split_alternative(
            &Query {
                text: "cedar shoe rack".into(),
            },
            &[super::splitting::SplitPair {
                start: 6,
                left_end: 10,
                end: 15,
            }],
        )
        .unwrap()
    };
    for (p, expected) in [
        (parser().with_all_optional(true), Reason::OptionalWords),
        (
            parser().with_variant_optional_words(true),
            Reason::OptionalWords,
        ),
        (parser().with_advanced_syntax(true), Reason::AdvancedSyntax),
        (
            parser().with_variant_early_stop_disabled(true),
            Reason::Disabled,
        ),
    ] {
        let (_, reasons) = variant_gate::capture(|| parse(p));
        assert_eq!(reasons, [expected]);
    }
    let (native, reasons) = variant_gate::capture(|| {
        variant_gate::wrap(
            Box::new(AllQuery),
            Box::new(EmptyQuery),
            Occur::Should,
            None,
        )
    });
    assert!(native.as_any().is::<AllQuery>());
    assert_eq!(reasons, [Reason::NonRequired]);
}

#[tokio::test]
async fn changed_phrase_after_four_thousand_misses_still_uses_native_scores() {
    use tantivy::collector::{Count, TopDocs};
    let tmp = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant("late").unwrap();
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["title".into()]),
        ..Default::default()
    };
    settings
        .save(tmp.path().join("late/settings.json"))
        .unwrap();
    manager.invalidate_settings_cache("late");
    let index = manager.get_or_load("late").unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    for i in 0..4097 {
        let row=Document::from_json(&json!({"objectID":format!("d{i}"),"title":if i==4096 {"cedar shoe rack"}else{"cedar shoe spacer rack"}})).unwrap();
        writer
            .add_document(index.converter().to_tantivy(&row, Some(&settings)).unwrap())
            .unwrap();
    }
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    let searcher = index.reader().searcher();
    assert_eq!(searcher.segment_readers().len(), 1);
    let schema = index.inner().schema();
    let parser = || {
        QueryParser::new_with_weights(
            &schema,
            vec![schema.get_field("_json_search").unwrap()],
            vec![3.0],
            vec!["title".into()],
        )
        .with_exact_field(schema.get_field("_json_exact").unwrap())
        .with_query_type("prefixNone")
    };
    let split = |p: QueryParser| {
        p.parse_split_alternative(
            &Query {
                text: "cedar shoe rack".into(),
            },
            &[super::splitting::SplitPair {
                start: 6,
                left_end: 10,
                end: 15,
            }],
        )
        .unwrap()
    };
    let native = split(parser().with_variant_early_stop_disabled(true));
    let gated = split(parser());
    let before = searcher
        .search(
            native.as_ref(),
            &(Count, TopDocs::with_limit(10).order_by_score()),
        )
        .unwrap();
    let after = searcher
        .search(
            gated.as_ref(),
            &(Count, TopDocs::with_limit(10).order_by_score()),
        )
        .unwrap();
    assert_eq!(after, before);
    assert_eq!(after.0, 1);
    assert_eq!(after.1[0].1.doc_id, 4096);
    // Exercise the weight's specialized no-score/count paths as well as TopDocs.
    let weight = gated
        .weight(tantivy::query::EnableScoring::disabled_from_searcher(
            &searcher,
        ))
        .unwrap();
    assert_eq!(weight.count(searcher.segment_reader(0)).unwrap(), 1);
    let mut found = Vec::new();
    weight
        .for_each_no_score(searcher.segment_reader(0), &mut |docs| {
            found.extend_from_slice(docs)
        })
        .unwrap();
    assert_eq!(found, [4096]);
    let mut writer: tantivy::IndexWriter<tantivy::TantivyDocument> = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    writer.delete_term(tantivy::Term::from_field_text(
        schema.get_field("_id").unwrap(),
        "d4096",
    ));
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    let searcher = index.reader().searcher();
    let (count, built) = crate::query::typo_terms::capture_scorer_builds(|| {
        searcher.search(gated.as_ref(), &Count).unwrap()
    });
    assert_eq!(count, 0);
    assert!(
        built.is_empty(),
        "a deleted-only changed clause must not build the unchanged scorer"
    );
    manager.graceful_shutdown().await;
}

#[tokio::test]
async fn expanded_plural_phrase_and_two_split_pairs_keep_native_hits_and_scores() {
    use tantivy::collector::{Count, TopDocs};
    let tmp = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(tmp.path());
    manager.create_tenant("plural").unwrap();
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["title".into()]),
        ..Default::default()
    };
    settings
        .save(tmp.path().join("plural/settings.json"))
        .unwrap();
    manager.invalidate_settings_cache("plural");
    let index = manager.get_or_load("plural").unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    for (id, title) in [
        ("plural-only", "shoes rack cedar filler wood"),
        ("second-pair", "shoe filler rack cedar wood"),
        ("neither", "shoe filler rack cedar filler wood"),
        ("both", "shoes rack cedar wood"),
    ] {
        let doc = Document::from_json(&json!({"objectID":id,"title":title})).unwrap();
        writer
            .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
            .unwrap();
    }
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    let searcher = index.reader().searcher();
    assert_eq!(searcher.segment_readers().len(), 1);
    let schema = index.inner().schema();
    let parser = |disabled: bool, plural: bool| {
        QueryParser::new_with_weights(
            &schema,
            vec![schema.get_field("_json_search").unwrap()],
            vec![1.0],
            vec!["title".into()],
        )
        .with_exact_field(schema.get_field("_json_exact").unwrap())
        .with_query_type("prefixNone")
        .with_variant_early_stop_disabled(disabled)
        .with_plural_map(plural.then(|| {
            std::collections::HashMap::from([("shoe".into(), vec!["shoe".into(), "shoes".into()])])
        }))
    };
    let first = super::splitting::SplitPair {
        start: 0,
        left_end: 4,
        end: 9,
    };
    let second = super::splitting::SplitPair {
        start: 10,
        left_end: 15,
        end: 20,
    };
    for (text, pairs, expected_ids) in [
        ("shoe rack", vec![first], vec![0, 3]),
        ("shoe rack cedar wood", vec![first, second], vec![0, 1, 3]),
    ] {
        let query = Query { text: text.into() };
        let run = |disabled, plural| {
            let q = parser(disabled, plural)
                .parse_split_alternative(&query, &pairs)
                .unwrap();
            searcher
                .search(
                    q.as_ref(),
                    &(Count, TopDocs::with_limit(10).order_by_score()),
                )
                .unwrap()
        };
        let native = run(true, true);
        let gated = run(false, true);
        assert_eq!(
            gated, native,
            "{text}: both independent pair branches and scores must survive"
        );
        let mut ids: Vec<_> = gated.1.iter().map(|(_, a)| a.doc_id).collect();
        ids.sort_unstable();
        assert_eq!(ids, expected_ids);
        assert_eq!(gated.0, expected_ids.len());
        let unexpanded = run(true, false);
        assert!(
            unexpanded.0 < gated.0,
            "positive hits must depend on the expanded changed clause"
        );
    }
    manager.graceful_shutdown().await;
}
