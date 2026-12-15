use super::*;
use serde_json::json;

#[test]
fn geo_projection_matches_full_conversion_for_historical_shapes() {
    let root = tempfile::tempdir().unwrap();
    let index = crate::index::Index::create_in_dir(root.path()).unwrap();
    let converter = index.converter();
    let schema = index.inner().schema();
    for geoloc in [
        json!(null),
        json!({"lat":45,"lng":90}),
        json!({"lat":"45.25","lng":"-90.5"}),
        json!({"lat":360,"lng":0}),
        json!({"lat":1}),
        json!([{"lat":90,"lng":180},{"lat":-90,"lng":-180},null,"bad"]),
        json!([{"lat":45,"lng":90},{"lat":45,"lng":90}]),
        json!("bad"),
        json!([]),
    ] {
        let document = Document::from_json(&json!({"objectID":"projection", "_geoloc":geoloc,
            "payload":{"unrelated":vec!["large".repeat(256);16]}}))
        .unwrap();
        let stored = converter.to_tantivy(&document, None).unwrap();
        let full = converter
            .from_tantivy(stored.clone(), &schema, String::new())
            .unwrap();
        let before = converter.decoded_document_count();
        assert_eq!(
            converter.geolocs_from_tantivy(&stored).unwrap(),
            crate::query::geo::extract_all_geolocs(full.fields.get("_geoloc")),
            "{geoloc}"
        );
        assert_eq!(converter.decoded_document_count(), before);
    }
    let mut missing = TantivyDocument::new();
    missing.add_text(converter.id_field, "no-location");
    missing.add_object(converter.json_filter_field, BTreeMap::new());
    assert!(converter.geolocs_from_tantivy(&missing).unwrap().is_empty());
}

#[test]
fn geo_projection_preserves_invalid_stored_envelope_errors() {
    let root = tempfile::tempdir().unwrap();
    let index = crate::index::Index::create_in_dir(root.path()).unwrap();
    let converter = index.converter();
    let schema = index.inner().schema();
    let absent_id = TantivyDocument::new();
    let mut absent_filter = TantivyDocument::new();
    absent_filter.add_text(converter.id_field, "id");
    let mut wrong_filter = absent_filter.clone();
    wrong_filter.add_text(converter.json_filter_field, "not-an-object");
    let mut wrong_id = TantivyDocument::new();
    wrong_id.add_u64(converter.id_field, 7);
    for stored in [absent_id, absent_filter, wrong_filter, wrong_id] {
        let expected = converter
            .from_tantivy(stored.clone(), &schema, String::new())
            .unwrap_err();
        let actual = converter.geolocs_from_tantivy(&stored).unwrap_err();
        assert_eq!(actual.to_string(), expected.to_string());
    }
}
