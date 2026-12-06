//! An index left behind by the old byte-index facet cut loads and serves.
//!
//! The old code cut a faceted string at byte 1000. When that byte fell inside
//! a multi-byte character, converting the record panicked the index's write
//! thread after the write was admitted (its admission record is durable) and
//! before anything was committed. Every restart replayed that admission and
//! panicked again, so writes and searches on the index failed until it was
//! deleted. The corrected code must replay the same admission and serve.
use super::*;
use crate::index::settings::IndexSettings;
use crate::index::write_queue::admission::{
    WriteAdmissionRecord, WriteAdmissionStore, WriteAdmissionTicket,
};
use crate::types::FacetRequest;
use std::collections::HashMap;
use tempfile::TempDir;

fn brand_document(object_id: &str, brand: &str) -> Document {
    Document {
        id: object_id.to_string(),
        fields: HashMap::from([("brand".to_string(), FieldValue::Text(brand.to_string()))]),
    }
}

#[tokio::test]
async fn admitted_uncommitted_long_multibyte_facet_write_replays_and_serves() {
    let tmp = TempDir::new().unwrap();
    let tenant = "poisoned_by_byte_cut";
    // Byte 1000 of this value is inside an 'é': the old cut panicked on it.
    let poisoned = "a".to_string() + &"\u{e9}".repeat(600);
    assert!(poisoned.len() > 1000 && !poisoned.is_char_boundary(1000));

    // The folder as the old binary leaves it: the facet is declared, the write
    // is admitted, and nothing of it is committed.
    {
        let manager = IndexManager::new(tmp.path());
        manager.create_tenant(tenant).unwrap();
        manager.graceful_shutdown().await;
    }
    IndexSettings {
        attributes_for_faceting: vec!["brand".to_string()],
        ..Default::default()
    }
    .save(tmp.path().join(tenant).join("settings.json"))
    .unwrap();
    WriteAdmissionStore::open(tmp.path(), tenant)
        .unwrap()
        .append_record(WriteAdmissionRecord::new(
            WriteAdmissionTicket::new(tenant.to_string(), publication::PublicationEpoch(0)),
            format!("task_{tenant}_poisoned"),
            10_001,
            1,
            vec![WriteAction::Upsert(brand_document("poisoned", &poisoned))],
        ))
        .unwrap();

    // Start the corrected code on that folder.
    let manager = IndexManager::new(tmp.path());
    let replayed = manager
        .get_document(tenant, "poisoned")
        .expect("index opens and replays the admitted write")
        .expect("replayed record is present");
    assert_eq!(
        replayed.fields.get("brand"),
        Some(&FieldValue::Text(poisoned.clone()))
    );

    manager
        .add_documents_sync(tenant, vec![brand_document("after_restart", "Plain")])
        .await
        .expect("the next ordinary write publishes");

    let result = manager
        .search_with_options(
            tenant,
            "",
            &SearchOptions {
                facets: Some(&[FacetRequest {
                    field: "brand".to_string(),
                    path: "/brand".to_string(),
                    value_query: None,
                }]),
                limit: 10,
                ..Default::default()
            },
        )
        .expect("search answers");
    let mut ids: Vec<_> = result
        .documents
        .iter()
        .map(|hit| hit.document.id.clone())
        .collect();
    ids.sort();
    assert_eq!(ids, ["after_restart", "poisoned"]);
    let mut brands: Vec<_> = result.facets["brand"]
        .iter()
        .map(|count| count.path.clone())
        .collect();
    brands.sort();
    let mut expected = vec![poisoned, "Plain".to_string()];
    expected.sort();
    assert_eq!(brands, expected);
    manager.graceful_shutdown().await;
}
