//! The unchanged exact scan is the oracle, including historical coverage gaps.
use super::*;
use crate::index::settings::IndexSettings;
use crate::index::Index;
use crate::query::executor::FacetSearchParams;
use crate::query::geo::{AroundPrecisionConfig, AroundRadius, BoundingBox, GeoParams, GeoPoint};
use crate::types::{FacetRequest, FieldValue, Filter, SearchResult};
use serde_json::json;
use std::collections::BTreeMap;
use tantivy::query::AllQuery;
use tempfile::TempDir;

#[test]
fn geo_eligibility_does_not_reconstruct_unrelated_record_fields() {
    let root = TempDir::new().unwrap();
    let index = Index::create_in_dir(root.path()).unwrap();
    let docs = (0..64)
        .map(|id| {
            json!({"objectID":id.to_string(),
                "payload":{"nested":vec!["irrelevant".repeat(128); 8]},
                "_geoloc":[{"lat":45,"lng":90},{"lat":-45,"lng":-90}]
            })
        })
        .collect::<Vec<_>>();
    index.add_documents_simple(&docs).unwrap();
    // An independent counter excludes the optional background coverage audit.
    let converter = Arc::new(
        crate::index::document::DocumentConverter::new(index.schema(), &index.inner().schema())
            .unwrap(),
    );
    let before = converter.decoded_document_count();
    let params = GeoParams {
        around: Some(GeoPoint { lat: 0., lng: 0. }),
        around_radius: Some(AroundRadius::Meters(1000)),
        ..Default::default()
    };
    let mut executor =
        crate::QueryExecutor::new(converter.clone(), index.inner().schema()).with_geo(Some(params));
    executor.geo_acceleration = false;
    let result = executor
        .execute_with_facets(
            &index.reader().searcher(),
            Box::new(AllQuery),
            None,
            &FacetSearchParams {
                sort: None,
                limit: 20,
                offset: 0,
                has_text_query: false,
                facet_requests: None,
                distinct_count: None,
            },
        )
        .unwrap();
    assert_eq!(result.total, 0);
    assert_eq!(
        converter.decoded_document_count() - before,
        0,
        "geo eligibility must project coordinates, not rebuild every full record"
    );
}

fn audited(index: &Index) {
    let searcher = index.reader().searcher();
    enqueue(searcher.clone(), index.converter());
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let ready = STATE.get().is_some_and(|state| {
            state
                .cache
                .lock()
                .unwrap()
                .entries
                .iter()
                .filter(|(id, _)| {
                    searcher
                        .segment_readers()
                        .iter()
                        .any(|reader| key(reader) == *id)
                })
                .count()
                == searcher.segment_readers().len()
        });
        if ready {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "bounded background audit did not finish"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn run(index: &Index, geo: &GeoParams, accelerated: bool, filtered: bool) -> SearchResult {
    let settings = Arc::new(IndexSettings {
        ranking: Some(vec!["geo".into(), "custom".into()]),
        custom_ranking: Some(vec!["asc(price)".into()]),
        ..Default::default()
    });
    let cache = Arc::new(crate::index::manager::RankingColumnsCache::default());
    let budget = crate::MemoryObserver::global();
    cache.build_unseen(
        index.reader(),
        &["price".into()],
        "geo-oracle",
        budget,
        None,
    );
    let plan = crate::index::manager::GlobalRankingPlan::basic("", &[], Some(&settings))
        .with_column_cache(cache)
        .with_geo(Some(geo.clone()));
    let mut executor = crate::QueryExecutor::new(index.converter(), index.inner().schema())
        .with_settings(Some(settings))
        .with_geo(Some(geo.clone()))
        .with_global_ranking(Some(Arc::new(plan)));
    executor.geo_acceleration = accelerated;
    let filter = Filter::Equals {
        field: "category".into(),
        value: FieldValue::Text("even".into()),
    };
    let facets = [FacetRequest {
        field: "category".into(),
        path: "/category".into(),
        value_query: None,
    }];
    executor
        .execute_with_facets(
            &index.reader().searcher(),
            Box::new(AllQuery),
            filtered.then_some(&filter),
            &FacetSearchParams {
                sort: None,
                limit: 47,
                offset: 3,
                has_text_query: false,
                facet_requests: Some(&facets),
                distinct_count: None,
            },
        )
        .unwrap()
}

fn compare(index: &Index, phase: &str) {
    let mut cases = vec![];
    for (lat, lng) in [
        (0., 0.),
        (45., 90.),
        (90., 179.999),
        (-90., -180.),
        (0., 180.),
    ] {
        for radius in [
            None,
            Some(AroundRadius::Meters(0)),
            Some(AroundRadius::Meters(100000)),
            Some(AroundRadius::All),
        ] {
            cases.push(GeoParams {
                around: Some(GeoPoint { lat, lng }),
                around_radius: radius,
                minimum_around_radius: Some(100),
                ..Default::default()
            });
        }
    }
    cases.push(GeoParams {
        bounding_boxes: vec![BoundingBox {
            p1_lat: 90.,
            p1_lng: 170.,
            p2_lat: -90.,
            p2_lng: -170.,
        }],
        ..Default::default()
    });
    for (west, east) in [(-170., 170.), (105., -105.)] {
        cases.push(GeoParams {
            bounding_boxes: vec![BoundingBox {
                p1_lat: 10.,
                p1_lng: west,
                p2_lat: -10.,
                p2_lng: east,
            }],
            ..Default::default()
        });
    }
    cases.push(GeoParams {
        bounding_boxes: vec![
            BoundingBox {
                p1_lat: 90.,
                p1_lng: 170.,
                p2_lat: -90.,
                p2_lng: 180.,
            },
            BoundingBox {
                p1_lat: -90.,
                p1_lng: -170.,
                p2_lat: 90.,
                p2_lng: -180.,
            },
        ],
        ..Default::default()
    });
    cases.push(GeoParams {
        bounding_boxes: vec![BoundingBox {
            p1_lat: -90.,
            p1_lng: -180.,
            p2_lat: 90.,
            p2_lng: 180.,
        }],
        ..Default::default()
    });
    cases.push(GeoParams {
        polygons: vec![vec![(80., -180.), (90., 0.), (80., 180.)]],
        ..Default::default()
    });
    cases.push(GeoParams {
        polygons: vec![vec![(-20., -179.), (20., 179.), (20., -179.)]],
        ..Default::default()
    });
    for precision in [None, Some(10)] {
        for (number, geo) in cases.iter_mut().enumerate() {
            geo.around_precision = AroundPrecisionConfig {
                fixed: precision,
                ..Default::default()
            };
            for filtered in [false, true] {
                let expected = run(index, geo, false, filtered);
                let actual = run(index, geo, true, filtered);
                let ids = |result: &SearchResult| {
                    result
                        .documents
                        .iter()
                        .map(|hit| hit.document.id.clone())
                        .collect::<Vec<_>>()
                };
                assert_eq!(
                    ids(&actual),
                    ids(&expected),
                    "ordered IDs: {phase}/{number}/{filtered}/{precision:?}"
                );
                assert_eq!(actual.total, expected.total, "count: {phase}/{number}");
                let facets = |result: &SearchResult| {
                    result
                        .facets
                        .iter()
                        .map(|(name, values)| {
                            (
                                name.clone(),
                                values
                                    .iter()
                                    .map(|value| (value.path.clone(), value.count))
                                    .collect::<Vec<_>>(),
                            )
                        })
                        .collect::<BTreeMap<_, _>>()
                };
                assert_eq!(
                    facets(&actual),
                    facets(&expected),
                    "facets: {phase}/{number}"
                );
                assert_eq!(
                    actual.geo.as_ref().map(|g| g.automatic_radius),
                    expected.geo.as_ref().map(|g| g.automatic_radius)
                );
            }
        }
    }
}

#[test]
fn geo_audit_randomized_scan_equivalence_survives_updates_gaps_and_merge() {
    let root = TempDir::new().unwrap();
    let index = Index::create_in_dir(root.path()).unwrap();
    let mut seed = 465u64;
    let mut number = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 11) as f64 / ((1u64 << 53) as f64)
    };
    let mut docs = (0..256).map(|n| json!({"objectID":format!("random_{n:03}"), "price":n % 17,
        "category":if n % 2 == 0 {"even"} else {"odd"}, "_geoloc":[
            {"lat":number()*180.-90.,"lng":number()*360.-180.}, {"lat":number()*180.-90.,"lng":number()*360.-180.},
            {"lat":360,"lng":0}]})).collect::<Vec<_>>();
    for (n, (lat, lng)) in [
        (0., 0.),
        (1e-12, -1e-12),
        (-1e-12, 1e-12),
        (90., 180.),
        (-90., -180.),
        (0., 179.999999),
        (0., -179.999999),
        (45., 90.),
    ]
    .into_iter()
    .enumerate()
    {
        docs.push(
            json!({"objectID":format!("edge_{n}"), "category":"even", "price":0,
            "_geoloc":[{"lat":lat,"lng":lng},{"lat":360,"lng":0}]}),
        );
    }
    docs.push(json!({"objectID":"missing","category":"even"}));
    docs.push(json!({"objectID":"legacy_string","_geoloc":{"lat":"45","lng":"90"}}));
    index.add_documents_simple(&docs[..128]).unwrap();
    index.add_documents_simple(&docs[128..]).unwrap();
    audited(&index);
    assert!(index
        .reader()
        .searcher()
        .segment_readers()
        .iter()
        .all(|reader| certificate(reader).is_some()));
    compare(&index, "certified");
    let mut writer = index.writer().unwrap();
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    writer.delete_term(Term::from_field_text(
        index.inner().schema().get_field("_id").unwrap(),
        "edge_0",
    ));
    writer.delete_term(Term::from_field_text(
        index.inner().schema().get_field("_id").unwrap(),
        "random_001",
    ));
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    index
        .add_documents_simple(
            &[json!({"objectID":"random_001","category":"even","price":1,
        "_geoloc":[{"lat":0,"lng":180},{"lat":0,"lng":-180}]})],
        )
        .unwrap();
    let schema = index.inner().schema();
    let mut legacy = crate::index::document::json_to_tantivy_doc(
        &json!({"objectID":"coverage_gap", "category":"even", "price":0,
        "_geoloc":{"lat":45,"lng":90}}),
        schema.get_field("_id").unwrap(),
        schema.get_field("_json_search").unwrap(),
        schema.get_field("_json_filter").unwrap(),
        schema.get_field("_json_exact").unwrap(),
        schema.get_field("_facets").unwrap(),
        None,
    )
    .unwrap();
    // A root posting alone cannot certify the finer levels used by a narrow cover.
    legacy.add_u64(schema.get_field("_geo_cells").unwrap(), 1);
    let mut writer = index.writer().unwrap();
    writer.add_document(legacy).unwrap();
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    audited(&index);
    assert!(
        index
            .reader()
            .searcher()
            .segment_readers()
            .iter()
            .any(|reader| certificate(reader).is_none()),
        "a missing posting must retain the scan"
    );
    compare(&index, "deleted_updated_mixed_coverage");
    let ids = index
        .reader()
        .searcher()
        .segment_readers()
        .iter()
        .map(|r| r.segment_id())
        .collect::<Vec<_>>();
    assert!(ids.len() > 1, "exercise a real merge");
    let mut writer = index.writer().unwrap();
    assert!(writer.merge(&ids).wait().unwrap().is_some());
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    assert_eq!(index.reader().searcher().segment_readers().len(), 1);
    audited(&index);
    assert!(certificate(&index.reader().searcher().segment_readers()[0]).is_none());
    compare(&index, "merged_gap");
}

#[test]
fn geo_audit_old_schema_without_cell_field_keeps_exact_scan() {
    let root = TempDir::new().unwrap();
    let mut builder = tantivy::schema::Schema::builder();
    for (_, entry) in crate::index::schema::Schema::builder()
        .build()
        .to_tantivy()
        .fields()
    {
        if !matches!(entry.name(), "_geo_points" | "_geo_cells") {
            builder.add_field(entry.clone());
        }
    }
    drop(tantivy::Index::create_in_dir(root.path(), builder.build()).unwrap());
    let index = Index::open(root.path()).unwrap();
    index.add_documents_simple(&[json!({"objectID":"old", "category":"even", "_geoloc":[{"lat":45,"lng":90},{"lat":360,"lng":0}]})]).unwrap();
    audited(&index);
    assert!(certificate(&index.reader().searcher().segment_readers()[0]).is_none());
    compare(&index, "old_schema");
}

#[test]
fn geo_audit_unindexed_cell_field_keeps_exact_scan() {
    let root = TempDir::new().unwrap();
    let mut builder = tantivy::schema::Schema::builder();
    for (_, entry) in crate::index::schema::Schema::builder()
        .build()
        .to_tantivy()
        .fields()
    {
        if entry.name() == "_geo_cells" {
            builder.add_u64_field("_geo_cells", tantivy::schema::STORED);
        } else {
            builder.add_field(entry.clone());
        }
    }
    drop(tantivy::Index::create_in_dir(root.path(), builder.build()).unwrap());
    let index = Index::open(root.path()).unwrap();
    let docs = (0..5)
        .map(|n| {
            json!({"objectID":format!("unindexed_{n}"), "price":n,
            "category":"even", "_geoloc":{"lat":45,"lng":90}})
        })
        .collect::<Vec<_>>();
    index.add_documents_simple(&docs).unwrap();
    audited(&index);
    assert!(certificate(&index.reader().searcher().segment_readers()[0]).is_none());
    let geo = GeoParams {
        around: Some(GeoPoint { lat: 45., lng: 90. }),
        around_radius: Some(AroundRadius::All),
        ..Default::default()
    };
    let ids = |result: SearchResult| {
        result
            .documents
            .into_iter()
            .map(|hit| hit.document.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(run(&index, &geo, false, false)),
        ["unindexed_3", "unindexed_4"]
    );
    assert_eq!(
        ids(run(&index, &geo, true, false)),
        ["unindexed_3", "unindexed_4"]
    );
}
