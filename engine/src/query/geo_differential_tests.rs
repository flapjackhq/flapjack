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
    enqueue(index.geo_source());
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

fn audited_owned(index: &Index) {
    enqueue(index.geo_source());
    // Own STATE and join its queued work before using the deliberately
    // nonblocking query accessor; retain the original two-second bound.
    let (done, completed) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        super::tests::finish_enqueued_audits();
        done.send(()).unwrap();
    });
    completed
        .recv_timeout(Duration::from_secs(2))
        .expect("bounded background audit did not finish");
    worker.join().unwrap();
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
    if !super::tests::own_audit_worker(
        module_path!(),
        "geo_audit_randomized_scan_equivalence_survives_updates_gaps_and_merge",
    ) {
        return;
    }
    let _on = super::tests::SettingGuard::set(Some("1"));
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
    audited_owned(&index);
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
    audited_owned(&index);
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
    audited_owned(&index);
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

fn zero_radius(lat: f64, lng: f64) -> GeoParams {
    GeoParams {
        around: Some(GeoPoint { lat, lng }),
        around_radius: Some(AroundRadius::Meters(0)),
        ..Default::default()
    }
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_cold_unsigned_coordinates_match_stored_number_decoder() {
    let _off = super::tests::SettingGuard::set(Some("0"));
    let root = TempDir::new().unwrap();
    let index = Index::create_in_dir(root.path()).unwrap();
    let mut docs = (0..3)
        .map(|n| {
            json!({"objectID":n.to_string(), "price":n,
        "_geoloc":{"lat":-1,"lng":0}})
        })
        .collect::<Vec<_>>();
    docs.push(json!({"objectID":"x", "price":3,
        "_geoloc":{"lat":18446744073709551615u64,"lng":0}}));
    docs.push(json!({"objectID":"far", "price":4, "_geoloc":{"lat":45,"lng":90}}));
    index.add_documents_simple(&docs).unwrap();
    let geo = zero_radius(-1., 0.);
    let main = run(&index, &geo, false, false);
    assert_eq!(main.total, 4);
    assert_eq!(main.documents[0].document.id, "x");
    QUERY_STATS.with(|s| s.set((0, 0, 0)));
    let proven = run(&index, &geo, true, false);
    assert_eq!(
        proven.total, main.total,
        "unsigned coordinate lost a main hit"
    );
    assert_eq!(proven.documents[0].document.id, "x");
    let (segments, stored, _) = QUERY_STATS.with(|s| s.get());
    assert!(segments > 0, "unsigned row must use the proven path");
    assert_eq!(stored, 0);
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_cold_segments_use_exact_coordinates_without_audit_or_stored_scan() {
    let _off = super::tests::SettingGuard::set(Some("0"));
    let root = TempDir::new().unwrap();
    let mut index = Index::create_in_dir(root.path()).unwrap();
    let mut docs = vec![
        json!({"objectID":"second", "category":"even", "price":2, "_geoloc":[
            {"lat":1e-12,"lng":-1e-12}, {"lat":45.000000000001,"lng":90.000000000001},
            {"lat":-90,"lng":-180}, {"lat":90,"lng":180}, {"lat":1e-12,"lng":-1e-12}]}),
        json!({"objectID":"invalid", "category":"even", "_geoloc":[
            {"lat":"45","lng":"90"}, {"lat":91,"lng":0}, null, {"lat":0}]}),
        json!({"objectID":"empty", "category":"odd", "_geoloc":[]}),
        json!({"objectID":"missing", "category":"even"}),
    ];
    docs.extend((0..32).map(|n| {
        json!({"objectID":format!("repeat_{n}"),
        "category":"even", "price":n, "_geoloc":{"lat":45,"lng":90}})
    }));
    index.add_documents_simple(&docs).unwrap();
    let mut writer = index.writer().unwrap();
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    index
        .add_documents(
            &mut writer,
            vec![crate::types::Document::from_json(
                &json!({"objectID":"converter", "category":"even", "_geoloc":[
            {"lat":-0.0,"lng":0}, {"lat":45,"lng":90}]}),
            )
            .unwrap()],
        )
        .unwrap();
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    for phase in ["new", "reopened", "merged"] {
        if phase == "reopened" {
            drop(index);
            index = Index::open(root.path()).unwrap();
        }
        if phase == "merged" {
            let ids = index.inner().searchable_segment_ids().unwrap();
            assert!(ids.len() > 1);
            let mut writer = index.writer().unwrap();
            writer.delete_term(Term::from_field_text(
                index.inner().schema().get_field("_id").unwrap(),
                "empty",
            ));
            writer.commit().unwrap();
            writer.merge(&ids).wait().unwrap();
            drop(writer);
            index.reload().unwrap().build();
        }
        assert!(index
            .reader()
            .searcher()
            .segment_readers()
            .iter()
            .all(|r| certificate(r).is_none()));
        QUERY_STATS.with(|s| s.set((0, 0, 0)));
        let geo = zero_radius(1e-12, -1e-12);
        let result = run(&index, &geo, true, false);
        assert_eq!(result.total, 1, "sub-quantization exact match: {phase}");
        assert_eq!(
            QUERY_STATS.with(|s| s.get().1),
            0,
            "cold geo decoded stored records: {phase}"
        );
        compare(&index, phase);
    }
}

#[cfg(feature = "s3-snapshots")]
#[tokio::test]
#[serial_test::serial(geo_acceleration_setting)]
async fn geo_cold_ha_replay_derives_the_writers_exact_coordinates() {
    let _off = super::tests::SettingGuard::set(Some("0"));
    let root = TempDir::new().unwrap();
    let manager = crate::IndexManager::new(root.path());
    manager.create_tenant("writer").unwrap();
    manager.create_tenant("follower").unwrap();
    let input = json!({"objectID":"point", "category":"even", "_geoloc":[
        {"lat":1e-12,"lng":-1e-12}, {"lat":45,"lng":90}, {"lat":360,"lng":0}]});
    manager
        .add_documents_sync(
            "writer",
            vec![crate::types::Document::from_json(&input).unwrap()],
        )
        .await
        .unwrap();
    manager
        .replay_ha_entries(
            "follower",
            &[crate::index::oplog::OpLogEntry {
                seq: 1,
                timestamp_ms: 1000,
                node_id: "writer".into(),
                tenant_id: "follower".into(),
                op_type: "upsert".into(),
                payload: json!({"objectID":"point","body":input}),
            }],
        )
        .await
        .unwrap();
    for tenant in ["writer", "follower"] {
        let index = manager.get_or_load(tenant).unwrap();
        QUERY_STATS.with(|s| s.set((0, 0, 0)));
        let result = run(&index, &zero_radius(1e-12, -1e-12), true, false);
        assert_eq!(result.total, 1, "{tenant}");
        assert_eq!(
            QUERY_STATS.with(|s| s.get().1),
            0,
            "{tenant} scanned stored coordinates"
        );
        compare(&index, tenant);
    }
    manager.graceful_shutdown().await;
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_cold_incomplete_schema_does_not_claim_written_cell_coverage() {
    let _off = super::tests::SettingGuard::set(Some("0"));
    let root = TempDir::new().unwrap();
    let mut builder = tantivy::schema::Schema::builder();
    for (_, entry) in crate::index::schema::Schema::builder()
        .build()
        .to_tantivy()
        .fields()
    {
        if entry.name() != "_geo_points" {
            builder.add_field(entry.clone());
        }
    }
    drop(tantivy::Index::create_in_dir(root.path(), builder.build()).unwrap());
    let index = Index::open(root.path()).unwrap();
    index
        .add_documents_simple(&[
            json!({"objectID":"old", "category":"even", "_geoloc":{"lat":45,"lng":90}}),
        ])
        .unwrap();
    compare(&index, "schema without point/cell projection");
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_cold_legacy_segments_upgrade_on_normal_rewrite() {
    let _off = super::tests::SettingGuard::set(Some("0"));
    let root = TempDir::new().unwrap();
    let index = super::tests::legacy_index(root.path());
    let input = json!({"objectID":"legacy", "_geoloc":{"lat":45,"lng":90}});
    super::tests::legacy_documents(&index, std::slice::from_ref(&input));
    let geo = zero_radius(45., 90.);
    let search = || {
        QUERY_STATS.with(|s| s.set((0, 0, 0)));
        assert_eq!(run(&index, &geo, true, false).total, 1);
        QUERY_STATS.with(|s| s.get().1)
    };
    assert_eq!(search(), 1, "legacy segment must scan");
    let mut writer = index.writer().unwrap();
    let id = index.inner().schema().get_field("_id").unwrap();
    writer.delete_term(Term::from_field_text(id, "legacy"));
    let document = crate::types::Document::from_json(&input).unwrap();
    index.add_documents(&mut writer, vec![document]).unwrap();
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    assert_eq!(search(), 0, "normal rewrite did not upgrade legacy geo");
}

#[test]
#[serial_test::serial(geo_acceleration_setting)]
fn geo_legacy_schema_and_mixed_segments_survive_reopen_merge_and_snapshot() {
    let _off = super::tests::SettingGuard::set(Some("0"));
    let root = TempDir::new().unwrap();
    let index = super::tests::legacy_index(root.path());
    let legacy_schema = index.inner().schema();
    assert_eq!(
        legacy_schema,
        crate::index::schema::Schema::builder().build().to_tantivy(),
        "the released nine-field schema must not change during a rolling update"
    );
    let record = |id| {
        json!({"objectID":id,"_geoloc":[
        {"lat":1e-12,"lng":-1e-12},{"lat":45,"lng":90}]})
    };
    super::tests::legacy_documents(&index, &[record("before-upgrade")]);
    drop(index);
    let index = Index::open(root.path()).unwrap();
    index.add_documents_simple(&[record("new-writer")]).unwrap();
    // An old writer can still append packed-only values without a version posting.
    super::tests::legacy_documents(&index, &[record("older-writer")]);
    let mut writer = index.writer().unwrap();
    writer
        .merge(&index.inner().searchable_segment_ids().unwrap())
        .wait()
        .unwrap();
    writer.wait_merging_threads().unwrap();
    index.reload().unwrap().build();
    let geo = zero_radius(1e-12, -1e-12);
    let check = |index: &Index| {
        assert_eq!(index.inner().schema(), legacy_schema);
        QUERY_STATS.with(|s| s.set((0, 0, 0)));
        assert_eq!(run(index, &geo, true, false).total, 3);
        assert_eq!(
            QUERY_STATS.with(|s| s.get().1),
            3,
            "mixed proof must keep the exact scan"
        );
        for reader in index.reader().searcher().segment_readers() {
            assert!(crate::index::geo_coordinates::open(reader)
                .unwrap()
                .is_none());
            let store = reader.get_store_reader(0).unwrap();
            for id in reader.doc_ids_alive() {
                let stored = store.get(id).unwrap();
                let document = index
                    .converter()
                    .from_tantivy(stored, reader.schema(), String::new())
                    .unwrap();
                // The released reader's JSON path does not depend on fast-field triples.
                assert_eq!(document.to_json()["_geoloc"], record("ignored")["_geoloc"]);
                let locations =
                    crate::query::geo::extract_all_geolocs(document.fields.get("_geoloc"));
                assert!(crate::query::geo::best_geoloc_for_filter(&locations, &geo).is_some());
            }
        }
    };
    check(&index);
    #[cfg(feature = "s3-snapshots")]
    {
        let bytes = crate::index::snapshot::export_to_bytes_with_key(root.path(), None).unwrap();
        let restored = TempDir::new().unwrap();
        crate::index::snapshot::import_from_bytes_with_key(&bytes, restored.path(), None).unwrap();
        let reopened = Index::open(restored.path()).unwrap();
        check(&reopened);
    }
}
