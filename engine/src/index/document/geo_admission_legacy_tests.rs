//! Admission refusals must never become a replay, snapshot or follower-load gate.
use super::*;
use crate::index::manager::publication::PublicationEpoch;
use crate::index::write_queue::admission::{
    WriteAdmissionRecord, WriteAdmissionStore, WriteAdmissionTicket,
};
use crate::index::write_queue::WriteAction;
use crate::query::geo::{AroundRadius, GeoParams, GeoPoint};

fn legacy() -> Document {
    Document::from_json(&json!({"objectID":"legacy","title":"legacy-record",
        "_geoloc":[{"lat":"45","lng":"90"}]}))
    .unwrap()
}

fn assert_legacy(manager: &IndexManager) {
    let stored = manager
        .get_document("legacy_index", "legacy")
        .unwrap()
        .expect("legacy record still loads");
    assert_eq!(
        fields_to_json(&stored.fields)["_geoloc"],
        json!([{"lat":"45","lng":"90"}])
    );
    let plain = manager.search("legacy_index", "", None, None, 10).unwrap();
    assert_eq!(plain.documents.len(), 1);
    let geo = GeoParams {
        around: Some(GeoPoint {
            lat: 45.0,
            lng: 90.0,
        }),
        around_radius: Some(AroundRadius::All),
        ..Default::default()
    };
    assert!(
        manager
            .search_with_options(
                "legacy_index",
                "",
                &SearchOptions {
                    geo: Some(&geo),
                    ..Default::default()
                }
            )
            .unwrap()
            .documents
            .is_empty(),
        "legacy string values remain ignored by geo search"
    );
}

#[tokio::test]
async fn geo_admission_legacy_admitted_log_replays_and_remains_readable() {
    let root = tempfile::tempdir().unwrap();
    {
        let manager = IndexManager::new(root.path());
        manager.create_tenant("legacy_index").unwrap();
        manager.graceful_shutdown().await;
    }
    WriteAdmissionStore::open(root.path(), "legacy_index")
        .unwrap()
        .append_record(WriteAdmissionRecord::new(
            WriteAdmissionTicket::new("legacy_index".into(), PublicationEpoch(0)),
            "task_legacy_index_uncommitted".into(),
            10001,
            1,
            vec![WriteAction::Upsert(legacy())],
        ))
        .unwrap();
    let manager = IndexManager::new(root.path());
    assert_legacy(&manager);
    assert_points(&manager.get_or_load("legacy_index").unwrap(), "legacy", &[]);
    assert!(WriteAdmissionStore::open(root.path(), "legacy_index")
        .unwrap()
        .load_records()
        .unwrap()
        .is_empty());
    manager.graceful_shutdown().await;
}

fn assert_old_snapshot_projection(index: &Index) {
    let searcher = index.reader().searcher();
    assert_eq!(searcher.num_docs(), 1);
    for segment in searcher.segment_readers() {
        let exact = crate::index::geo_coordinates::open(segment).unwrap();
        assert!(exact.is_none());
        let points = segment.fast_fields().u64("_geo_points").unwrap();
        for id in segment.doc_ids_alive() {
            assert_eq!(points.values_for_doc(id).collect::<Vec<_>>(), vec![NE]);
        }
    }
    assert_cells(index, "legacy", &NE_CELLS.into_iter().collect());
}

#[tokio::test]
async fn geo_admission_legacy_snapshot_load_remains_readable() {
    let source = tempfile::tempdir().unwrap();
    let manager = IndexManager::new(source.path());
    manager.create_tenant("legacy_index").unwrap();
    // Construct the pre-change projection independently of today's converter:
    // stored string coordinates plus their old numeric-string point/cell postings.
    {
        let index = manager.get_or_load("legacy_index").unwrap();
        let schema = index.inner().schema();
        let mut document = json_to_tantivy_doc(
            &legacy().to_json(),
            schema.get_field("_id").unwrap(),
            schema.get_field("_json_search").unwrap(),
            schema.get_field("_json_filter").unwrap(),
            schema.get_field("_json_exact").unwrap(),
            schema.get_field("_facets").unwrap(),
            None,
        )
        .unwrap();
        document.add_u64(schema.get_field("_geo_points").unwrap(), NE);
        for cell in NE_CELLS {
            document.add_u64(schema.get_field("_geo_cells").unwrap(), cell);
        }
        let mut writer = index.writer().unwrap();
        writer.add_document(document).unwrap();
        writer.commit().unwrap();
        drop(writer);
        index.reload().unwrap().build();
        assert_old_snapshot_projection(&index);
    }
    manager.graceful_shutdown().await;
    drop(manager);
    let bytes =
        crate::index::snapshot::export_to_bytes_with_key(&source.path().join("legacy_index"), None)
            .unwrap();
    let destination = tempfile::tempdir().unwrap();
    let target = destination.path().join("legacy_index");
    std::fs::create_dir(&target).unwrap();
    crate::index::snapshot::import_from_bytes_with_key(&bytes, &target, None).unwrap();
    let restored = IndexManager::new(destination.path());
    assert_legacy(&restored);
    assert_old_snapshot_projection(&restored.get_or_load("legacy_index").unwrap());
    restored.graceful_shutdown().await;
}

#[tokio::test]
async fn geo_admission_legacy_already_admitted_write_applies_on_second_copy() {
    let source = tempfile::tempdir().unwrap();
    let primary = IndexManager::new(source.path());
    primary.create_tenant("legacy_index").unwrap();
    primary
        .add_documents_durable("legacy_index", vec![legacy()])
        .await
        .unwrap();
    let entries = primary
        .get_oplog("legacy_index")
        .unwrap()
        .read_committed_since(0)
        .unwrap()
        .ops;
    assert!(
        !entries.is_empty(),
        "use the primary's actual admitted and committed rows"
    );
    let target = tempfile::tempdir().unwrap();
    let secondary = IndexManager::new(target.path());
    secondary.create_tenant("legacy_index").unwrap();
    secondary
        .replay_ha_entries("legacy_index", &entries)
        .await
        .unwrap();
    assert_legacy(&secondary);
    assert_points(
        &secondary.get_or_load("legacy_index").unwrap(),
        "legacy",
        &[],
    );
    secondary.graceful_shutdown().await;
    primary.graceful_shutdown().await;
}
