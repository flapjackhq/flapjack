//! Stub summary for openapi_export_tests.rs.
use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::openapi_test_helpers::{schema_composition_refs, schema_ref};
use tempfile::TempDir;
use utoipa::OpenApi;

fn temp_output_path(relative: &str) -> (TempDir, PathBuf) {
    let temp_dir = TempDir::new().expect("temp dir must be created");
    let output_path = temp_dir.path().join(relative);
    (temp_dir, output_path)
}

fn expected_openapi_json() -> String {
    serde_json::to_string_pretty(&crate::openapi::ApiDoc::openapi()).expect("ApiDoc must serialize")
}

fn exported_openapi_doc() -> serde_json::Value {
    let (_temp_dir, output_path) = temp_output_path("openapi.json");
    crate::openapi_export::write_openapi_json(&output_path).expect("export should succeed");
    let exported = std::fs::read_to_string(&output_path).expect("export output must be readable");
    serde_json::from_str(&exported).expect("exported openapi must be valid json")
}

fn closed_source_provider_paths<'a>(
    doc: &'a serde_json::Value,
    method: &str,
    suffix: &str,
) -> BTreeSet<&'a str> {
    doc.get("paths")
        .and_then(|paths| paths.as_object())
        .expect("exported openapi must contain paths")
        .iter()
        .filter_map(|(path, operation)| operation.get(method).is_some().then_some(path.as_str()))
        .filter(|path| {
            path.strip_prefix("/1/migrations/")
                .and_then(|tail| tail.strip_suffix(suffix))
                .is_some_and(|provider| !provider.contains('/'))
        })
        .collect()
}

#[test]
fn export_writes_apidoc_json_to_target_file() {
    let (_temp_dir, output_path) = temp_output_path("openapi.json");

    crate::openapi_export::write_openapi_json(&output_path)
        .expect("export should write openapi.json");

    let written = std::fs::read_to_string(&output_path).expect("openapi.json must be readable");
    let expected = expected_openapi_json();
    assert_eq!(written, expected, "export must be sourced from ApiDoc");
}

#[test]
fn export_output_is_deterministic_across_runs() {
    let (_temp_dir, output_path) = temp_output_path("openapi.json");

    crate::openapi_export::write_openapi_json(&output_path).expect("first export should succeed");
    let first = std::fs::read(&output_path).expect("first export output must exist");

    crate::openapi_export::write_openapi_json(&output_path).expect("second export should succeed");
    let second = std::fs::read(&output_path).expect("second export output must exist");

    assert_eq!(first, second, "export bytes must be deterministic");
}

#[test]
fn export_creates_missing_parent_directories() {
    let (_temp_dir, output_path) = temp_output_path("nested/docs/openapi.json");

    crate::openapi_export::write_openapi_json(&output_path)
        .expect("export should create parent directories");

    assert!(
        output_path.is_file(),
        "export should create missing parent directories before writing"
    );
}

#[test]
fn default_output_path_targets_engine_docs2_openapi_json() {
    let expected = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../docs2")
        .join("openapi.json");

    assert_eq!(
        crate::openapi_export::default_docs2_output_path(),
        expected,
        "default exporter target must be engine/docs2/openapi.json"
    );
}

/// TODO: Document committed_docs2_openapi_matches_export_output.
#[cfg(not(feature = "fault-injection"))]
#[test]
fn committed_docs2_openapi_matches_export_output() {
    let committed_path = crate::openapi_export::default_docs2_output_path();
    let committed = std::fs::read_to_string(&committed_path)
        .expect("committed engine/docs2/openapi.json must be readable");
    let expected = expected_openapi_json();
    let committed_doc: serde_json::Value =
        serde_json::from_str(&committed).expect("committed openapi.json must be valid json");

    assert_eq!(
        committed, expected,
        "committed engine/docs2/openapi.json must be regenerated from current ApiDoc when routes or schemas change"
    );
    assert_ne!(
        committed_doc
            .pointer("/paths/~12~1abtests~1{id}~1conclude/post/summary")
            .and_then(|value| value.as_str()),
        Some("TODO: Document conclude_experiment."),
        "conclude_experiment summary should not ship as a placeholder in the committed OpenAPI export"
    );
    assert_ne!(
        committed_doc
            .pointer("/paths/~12~1abtests~1{id}~1results/get/summary")
            .and_then(|value| value.as_str()),
        Some("TODO: Document get_experiment_results."),
        "get_experiment_results summary should not ship as a placeholder in the committed OpenAPI export"
    );
}

#[cfg(not(feature = "fault-injection"))]
#[test]
fn committed_demo_openapi_matches_export_output() {
    let committed_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../demo-dualclient/public")
        .join("openapi.json");
    let committed = std::fs::read_to_string(&committed_path)
        .expect("committed engine/demo-dualclient/public/openapi.json must be readable");
    let expected = expected_openapi_json();

    assert_eq!(
        committed, expected,
        "committed engine/demo-dualclient/public/openapi.json must be regenerated from current ApiDoc when routes or schemas change"
    );
}

/// TODO: Document export_output_covers_recommend_personalization_and_experiments_routes.
#[test]
fn export_output_covers_recommend_personalization_and_experiments_routes() {
    let doc = exported_openapi_doc();

    for pointer in [
        "/paths/~11~1indexes~1*~1recommendations/post",
        "/paths/~11~1strategies~1personalization/get",
        "/paths/~11~1strategies~1personalization/post",
        "/paths/~12~1abtests/get",
        "/paths/~12~1abtests/post",
    ] {
        assert!(
            doc.pointer(pointer).is_some(),
            "expected exported openapi to include operation at {pointer}"
        );
    }
}

#[test]
fn export_output_declares_closed_source_provider_status_paths() {
    let doc = exported_openapi_doc();
    let expected_status_paths = BTreeSet::from([
        "/1/migrations/algolia/{job_id}",
        "/1/migrations/meilisearch/{job_id}",
        "/1/migrations/typesense/{job_id}",
    ]);
    let actual_status_paths = closed_source_provider_paths(&doc, "get", "/{job_id}");

    assert_eq!(
        actual_status_paths, expected_status_paths,
        "fjcloud derives the closed source_provider union from provider-specific status GET paths"
    );
}

#[test]
fn export_output_declares_closed_source_provider_resume_paths() {
    let doc = exported_openapi_doc();
    let expected_resume_paths = BTreeSet::from([
        "/1/migrations/algolia/{job_id}/resume",
        "/1/migrations/meilisearch/{job_id}/resume",
        "/1/migrations/typesense/{job_id}/resume",
    ]);
    let actual_resume_paths = closed_source_provider_paths(&doc, "post", "/{job_id}/resume");

    assert_eq!(
        actual_resume_paths, expected_resume_paths,
        "fjcloud derives the closed resume source_provider union from provider-specific resume POST paths"
    );
    for path in expected_resume_paths {
        let responses = doc
            .pointer(&format!(
                "/paths/{}/post/responses",
                path.replace('/', "~1")
            ))
            .and_then(serde_json::Value::as_object)
            .unwrap_or_else(|| panic!("{path} resume POST should document responses"));
        for status in ["202", "400", "404", "409", "500"] {
            assert!(
                responses.contains_key(status),
                "{path} resume POST should document {status}"
            );
        }
        assert_eq!(
            responses
                .get("202")
                .and_then(|response| response.pointer("/content/application~1json/schema/$ref"))
                .and_then(serde_json::Value::as_str),
            Some("#/components/schemas/AsyncMigrationStatusResponse")
        );
    }
}

#[test]
fn export_output_declares_closed_source_provider_preview_paths() {
    let doc = exported_openapi_doc();
    for (provider, present) in [
        ("algolia", true),
        ("meilisearch", false),
        ("typesense", false),
    ] {
        assert_eq!(
            doc.pointer(&format!(
                "/paths/~11~1migrations~1{provider}~1preview/post/responses/504"
            ))
            .is_some(),
            present,
            "{provider} preview 504 declaration"
        );
    }
    let expected_preview_paths = BTreeSet::from([
        "/1/migrations/algolia/preview",
        "/1/migrations/meilisearch/preview",
        "/1/migrations/typesense/preview",
    ]);
    let actual_preview_paths = closed_source_provider_paths(&doc, "post", "/preview");

    assert_eq!(
        actual_preview_paths, expected_preview_paths,
        "fjcloud derives the closed preview source_provider union from provider-specific preview POST paths"
    );
}

#[test]
fn export_output_declares_meilisearch_submit_payload_schema() {
    let doc = exported_openapi_doc();

    assert!(
        doc.pointer("/components/schemas/MigrateFromMeilisearchRequest")
            .is_some(),
        "Meilisearch submit payload must be registered as a reusable ApiDoc component"
    );
    assert_eq!(
        schema_ref(
            &doc,
            "/paths/~11~1migrations~1meilisearch/post/requestBody/content/application~1json/schema"
        ),
        Some("#/components/schemas/MigrateFromMeilisearchRequest"),
        "Meilisearch submit route must reference its provider-specific request body"
    );
    assert_eq!(
        schema_ref(
            &doc,
            "/paths/~11~1migrations~1meilisearch~1preview/post/requestBody/content/application~1json/schema"
        ),
        Some("#/components/schemas/MigrateFromMeilisearchRequest"),
        "Meilisearch preview route must reference its provider-specific request body"
    );
}

#[test]
fn export_output_declares_typesense_preview_payload_schema() {
    let doc = exported_openapi_doc();

    assert_eq!(
        schema_ref(
            &doc,
            "/paths/~11~1migrations~1typesense/post/requestBody/content/application~1json/schema"
        ),
        Some("#/components/schemas/MigrateFromTypesenseRequest"),
        "Typesense submit route must reference its provider-specific request body"
    );
    assert_eq!(
        schema_ref(
            &doc,
            "/paths/~11~1migrations~1typesense~1preview/post/requestBody/content/application~1json/schema"
        ),
        Some("#/components/schemas/MigrateFromTypesenseRequest"),
        "Typesense preview route must reference its provider-specific request body"
    );
    assert_eq!(
        doc.pointer(
            "/components/schemas/MigrateFromTypesenseRequest/properties/sourceWriteFrozen/type"
        )
        .and_then(serde_json::Value::as_str),
        Some("boolean"),
        "Typesense request schema must document the write-freeze attestation"
    );
    assert!(
        doc.pointer("/components/schemas/MigrateFromAlgoliaRequest/properties/sourceWriteFrozen")
            .is_none(),
        "Algolia request schema must not grow the Typesense attestation field"
    );
    assert!(
        doc.pointer(
            "/components/schemas/MigrateFromMeilisearchRequest/properties/sourceWriteFrozen"
        )
        .is_none(),
        "Meilisearch request schema must not grow the Typesense attestation field"
    );
}
/// TODO: Document export_output_includes_federated_batch_contract_components.
#[test]
fn export_output_includes_federated_batch_contract_components() {
    let doc = exported_openapi_doc();

    assert_eq!(
        doc.pointer("/paths/~11~1indexes~1{indexName}~1queries/post/requestBody/content/application~1json/schema/$ref")
            .and_then(|v| v.as_str()),
        Some("#/components/schemas/BatchSearchRequest"),
        "batch search request must use shared BatchSearchRequest schema"
    );

    let merge_facets_schema = doc
        .pointer("/components/schemas/FederationConfig/properties/mergeFacets")
        .expect("federation.mergeFacets field must be documented in request schema");
    let merge_facets_required = doc
        .pointer("/components/schemas/FederationConfig/required")
        .and_then(|v| v.as_array())
        .map(|required| {
            required
                .iter()
                .filter_map(|value| value.as_str())
                .any(|name| name == "mergeFacets")
        })
        .unwrap_or(false);
    assert!(
        merge_facets_schema.is_object() && !merge_facets_required,
        "federation.mergeFacets must be present and optional in request schema"
    );

    assert_eq!(
        schema_ref(
            &doc,
            "/components/schemas/SearchRequest/properties/federationOptions"
        ),
        Some("#/components/schemas/FederationOptions"),
        "per-query federationOptions must reference FederationOptions schema"
    );

    assert!(
        doc.pointer("/components/schemas/FederationMeta/properties/indexName")
            .is_some(),
        "_federation metadata schema must be exported"
    );
    assert_eq!(
        schema_ref(
            &doc,
            "/components/schemas/FederatedResponse/properties/hits/items"
        ),
        Some("#/components/schemas/FederatedHit"),
        "federated hits must use an explicit hit schema"
    );
    assert_eq!(
        schema_ref(
            &doc,
            "/components/schemas/FederatedHit/properties/_federation"
        ),
        Some("#/components/schemas/FederationMeta"),
        "federated hits must expose _federation metadata"
    );

    let response_schema_pointer =
        "/paths/~11~1indexes~1{indexName}~1queries/post/responses/200/content/application~1json/schema";
    let response_schema_ref = schema_ref(&doc, response_schema_pointer);
    let refs = if response_schema_ref == Some("#/components/schemas/BatchSearchResponse") {
        schema_composition_refs(&doc, "/components/schemas/BatchSearchResponse")
    } else {
        schema_composition_refs(&doc, response_schema_pointer)
    };
    assert!(
        !refs.is_empty(),
        "batch_search response must declare typed legacy/federated variants"
    );
    assert!(
        refs.contains(&"#/components/schemas/BatchSearchLegacyResponse"),
        "batch_search response must include legacy results[] schema"
    );
    assert!(
        refs.contains(&"#/components/schemas/FederatedResponse"),
        "batch_search response must include federated hits schema"
    );

    let summary = doc
        .pointer("/paths/~11~1indexes~1{indexName}~1queries/post/summary")
        .and_then(|value| value.as_str())
        .expect("batch_search summary must exist");
    assert_ne!(
        summary, "TODO: Document batch_search.",
        "batch_search summary should not ship as a placeholder"
    );

    let search_request_description = doc
        .pointer("/components/schemas/SearchRequest/description")
        .and_then(|value| value.as_str())
        .expect("SearchRequest description must exist");
    assert_ne!(
        search_request_description, "TODO: Document SearchRequest.",
        "SearchRequest description should not ship as a placeholder"
    );
}

/// Public task metadata must match the real exporter in local fault builds too.
#[test]
fn committed_task_schema_matches_actual_export() {
    let actual = exported_openapi_doc();
    let pointer = "/components/schemas/AlgoliaTaskResponse";
    let task = actual
        .pointer(pointer)
        .expect("native task response schema");
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for path in [
        root.join("../docs2/openapi.json"),
        root.join("../demo-dualclient/public/openapi.json"),
    ] {
        let committed: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&path).expect("committed OpenAPI snapshot"),
        )
        .unwrap();
        assert_eq!(
            committed.pointer(pointer),
            Some(task),
            "task schema must be regenerated from the actual export: {}",
            path.display()
        );
    }
}

#[test]
fn insights_optional_fields_match_wire_null_guards_and_committed_specs() {
    let actual = exported_openapi_doc();
    let schemas = actual.pointer("/components/schemas").unwrap();
    for (schema, field, kind) in [
        ("InsightEvent", "positions", "array"),
        ("InsightEvent", "queryID", "string"),
        ("InsightEventObjectData", "queryID", "string"),
    ] {
        assert_eq!(
            schemas[schema]["properties"][field]["type"], kind,
            "optional field must reject explicit null"
        );
        assert!(!schemas[schema]["required"]
            .as_array()
            .is_some_and(|required| required.contains(&serde_json::json!(field))));
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for path in [
        root.join("../docs2/openapi.json"),
        root.join("../demo-dualclient/public/openapi.json"),
    ] {
        let committed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        for name in ["InsightEvent", "InsightEventObjectData"] {
            assert_eq!(
                committed["components"]["schemas"][name], schemas[name],
                "Insights snapshot differs from canonical schema"
            );
        }
    }
}
