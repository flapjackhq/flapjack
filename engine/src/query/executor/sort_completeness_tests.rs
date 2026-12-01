use super::{FacetSearchParams, QueryExecutor};
use crate::index::settings::IndexSettings;
use crate::types::{Document, FacetRequest, Sort, SortOrder};
use serde_json::json;
use std::sync::Arc;
use tantivy::query::AllQuery;

struct Fixture {
    _directory: tempfile::TempDir,
    index: crate::Index,
    settings: Arc<IndexSettings>,
}

impl Fixture {
    fn new(count: usize, mixed: bool, batch_size: usize) -> Self {
        let directory = tempfile::TempDir::new().unwrap();
        let index = crate::Index::create_in_dir(directory.path()).unwrap();
        let settings = Arc::new(IndexSettings {
            searchable_attributes: Some(vec!["title".into()]),
            attributes_for_faceting: vec!["bucket".into()],
            ..Default::default()
        });
        let mut ids: Vec<_> = if count > 1000 {
            // Both numerical extremes are beyond the preliminary relevance window.
            (20..count - 20)
                .rev()
                .chain(0..20)
                .chain(count - 20..count)
                .collect()
        } else {
            (0..count).rev().collect()
        };
        if mixed {
            // Separate integer and floating-point batches expose heterogeneous fast columns.
            ids.sort_by_key(|i| i % 2);
        }
        for chunk in ids.chunks(batch_size) {
            let mut writer = index
                .inner()
                .writer_with_num_threads(1, 31_000_000)
                .unwrap();
            writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
            for &i in chunk {
                let n = if mixed && i % 2 == 1 {
                    json!(i as f64 + 0.25)
                } else {
                    json!(i)
                };
                let document = Document::from_json(&json!({
                    "objectID":i.to_string(), "title":"anchor", "n":n, "bucket":"all", "tier":0,
                    "label":format!("v{i:04}"), "precise":100_000_000.0 + i as f64 / 1_000_000.0
                }))
                .unwrap();
                writer
                    .add_document(
                        index
                            .converter()
                            .to_tantivy(&document, Some(&settings))
                            .unwrap(),
                    )
                    .unwrap();
            }
            writer.commit().unwrap();
        }
        index.reader().reload().unwrap();
        Self {
            _directory: directory,
            index,
            settings,
        }
    }

    fn assert_page(&self, count: usize, offset: usize, descending: bool, facets: bool, text: bool) {
        let searcher = self.index.reader().searcher();
        let executor = QueryExecutor::new(self.index.converter(), self.index.inner().schema())
            .with_settings(Some(self.settings.clone()))
            .with_query(if text { "anchor" } else { "" }.into());
        let sort = Sort::ByField {
            field: "n".into(),
            order: if descending {
                SortOrder::Desc
            } else {
                SortOrder::Asc
            },
        };
        let requests = [FacetRequest {
            field: "bucket".into(),
            path: "/bucket".into(),
            value_query: None,
        }];
        let result = executor
            .execute_with_facets(
                &searcher,
                Box::new(AllQuery),
                None,
                &FacetSearchParams {
                    sort: Some(&sort),
                    limit: 20,
                    offset,
                    has_text_query: text,
                    facet_requests: facets.then_some(requests.as_slice()),
                    distinct_count: None,
                },
            )
            .unwrap();
        let expected: Vec<_> = if descending {
            (0..count)
                .rev()
                .skip(offset)
                .take(20)
                .map(|i| i.to_string())
                .collect()
        } else {
            (0..count)
                .skip(offset)
                .take(20)
                .map(|i| i.to_string())
                .collect()
        };
        assert_eq!(result.total, count);
        assert_eq!(result.documents.iter().map(|d|d.document.id.clone()).collect::<Vec<_>>(), expected,
            "numeric order must cover every match before pagination (facets={facets}, text={text}, desc={descending}, offset={offset})");
    }
}

#[test]
fn numeric_sort_minimal_101_integer_records() {
    Fixture::new(101, false, 101).assert_page(101, 0, false, false, false);
}

fn assert_integer_pages(facets: bool, text: bool) {
    let fixture = Fixture::new(4001, false, 4001);
    for descending in [false, true] {
        for offset in [0, 37] {
            fixture.assert_page(4001, offset, descending, facets, text);
        }
    }
}

#[test]
fn numeric_sort_integer_global_pages() {
    assert_integer_pages(false, false);
}
#[test]
fn numeric_sort_integer_global_faceted_pages() {
    assert_integer_pages(true, false);
}
#[test]
fn numeric_sort_integer_global_text_pages() {
    assert_integer_pages(false, true);
}
#[test]
fn numeric_sort_integer_global_faceted_text_pages() {
    assert_integer_pages(true, true);
}

#[test]
fn numeric_sort_mixed_integer_float_multiple_batches() {
    let fixture = Fixture::new(4001, true, 667);
    for facets in [false, true] {
        for descending in [false, true] {
            fixture.assert_page(4001, 37, descending, facets, false);
        }
    }
}

fn assert_field_top_twenty(field: &str) {
    let fixture = Fixture::new(4001, false, 4001);
    let executor = QueryExecutor::new(fixture.index.converter(), fixture.index.inner().schema());
    let result = executor
        .execute_with_sort(
            &fixture.index.reader().searcher(),
            Box::new(AllQuery),
            None,
            Some(&Sort::ByField {
                field: field.into(),
                order: SortOrder::Asc,
            }),
            20,
            false,
        )
        .unwrap();
    assert_eq!(result.total, 4001);
    assert_eq!(
        result
            .documents
            .iter()
            .map(|d| d.document.id.clone())
            .collect::<Vec<_>>(),
        (0..20).map(|i| i.to_string()).collect::<Vec<_>>()
    );
}

#[test]
fn numeric_sort_f64_preserves_precision_beyond_f32() {
    assert_field_top_twenty("precise");
}

#[test]
fn numeric_sort_shared_string_fallback_is_not_sampled() {
    assert_field_top_twenty("label");
}

#[test]
fn numeric_sort_shared_object_id_sort_compares_values_across_segments() {
    let fixture = Fixture::new(4001, false, 667);
    let executor = QueryExecutor::new(fixture.index.converter(), fixture.index.inner().schema());
    let result = executor
        .execute_with_sort(
            &fixture.index.reader().searcher(),
            Box::new(AllQuery),
            None,
            Some(&Sort::ByField {
                field: "objectID".into(),
                order: SortOrder::Asc,
            }),
            20,
            false,
        )
        .unwrap();
    let mut expected: Vec<_> = (0..4001).map(|i| i.to_string()).collect();
    expected.sort();
    expected.truncate(20);
    assert_eq!(
        result
            .documents
            .iter()
            .map(|d| d.document.id.clone())
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn numeric_sort_equal_keys_keep_relevance_tie_break() {
    use tantivy::query::{BooleanQuery, BoostQuery, Occur, TermQuery};
    let fixture = Fixture::new(2, false, 2);
    let searcher = fixture.index.reader().searcher();
    let id_field = searcher.schema().get_field("_id").unwrap();
    let query = BooleanQuery::new(vec![
        (
            Occur::Should,
            Box::new(BoostQuery::new(
                Box::new(TermQuery::new(
                    tantivy::Term::from_field_text(id_field, "0"),
                    tantivy::schema::IndexRecordOption::Basic,
                )),
                10.0,
            )),
        ),
        (
            Occur::Should,
            Box::new(TermQuery::new(
                tantivy::Term::from_field_text(id_field, "1"),
                tantivy::schema::IndexRecordOption::Basic,
            )),
        ),
    ]);
    let executor = QueryExecutor::new(fixture.index.converter(), fixture.index.inner().schema())
        .with_query("anchor".into());
    let result = executor
        .execute_with_sort(
            &searcher,
            Box::new(query),
            None,
            Some(&Sort::ByField {
                field: "tier".into(),
                order: SortOrder::Asc,
            }),
            2,
            true,
        )
        .unwrap();
    assert_eq!(
        result
            .documents
            .iter()
            .map(|d| d.document.id.clone())
            .collect::<Vec<_>>(),
        vec!["0", "1"]
    );
}
