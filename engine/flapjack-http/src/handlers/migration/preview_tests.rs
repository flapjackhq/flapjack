use super::algolia_client::AlgoliaIndexRecord;
use super::meilisearch_client::MEILISEARCH_PREVIEW_LOOPBACK_ENV;
use super::source_reader::{
    SourceConfigurationArtifact, SourceConfigurationRecord, SourceExportSink,
};
use super::source_test_support::ScriptedSourceReader;
use super::translation::tests::spool_payload;
use super::translation::{translate_spool_payload, TranslationOutcome, TranslationReportEntry};
use super::{AsyncMigrationSourceProvider, PreviewSourceExport, TestMigrationSourceReaderFactory};
use crate::auth::KeyStore;
use crate::test_helpers::{body_json, build_test_router, with_env_var};
use axum::body::Body;
use axum::extract::Extension;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tower::ServiceExt;

const SINGLE_REQUESTED_SOURCE_INDEX_COUNT: usize = 1;
const SOURCE_METADATA_RECORD_COUNT: u64 = 97;
const MEILISEARCH_LIVE_ENDPOINT_ENV: &str = "FJ_MEILISEARCH_PREVIEW_ENDPOINT";
const MEILISEARCH_LIVE_API_KEY_ENV: &str = "FJ_MEILISEARCH_PREVIEW_API_KEY";
const MEILISEARCH_LIVE_EXPECTED_RECORDS_ENV: &str = "FJ_MEILISEARCH_PREVIEW_EXPECTED_RECORDS";
// The client owns its per-request timeout. This shorter outer bound protects
// the ignored test process and ENV_MUTEX lifecycle if the upstream stalls.
const MEILISEARCH_LIVE_PREVIEW_REQUEST_DEADLINE: Duration = Duration::from_secs(15);
const MEILISEARCH_LIVE_PREVIEW_DEADLINE_ERROR: &str =
    "Meilisearch live preview request exceeded its in-test deadline";
// 51 = two 21-entry IndexManager index trees + three publication-namespace
// entries + two KeyStore files + four migration-export entries.
const DURABLE_STATE_SPECIMEN_COUNT: usize = 51;

mod meilisearch;
mod typesense;

#[derive(Debug, Clone, PartialEq, Eq)]
struct DurableStateSpecimen {
    kind: &'static str,
    sha256: Option<[u8; 32]>,
}

fn preview_settings() -> Value {
    json!({
        "searchableAttributes": ["title"],
        "allowCompressionOfIntegerArray": false
    })
}

fn preview_document_pages() -> Vec<Vec<Value>> {
    vec![
        vec![
            json!({"objectID": "record-1", "title": "First"}),
            json!({"objectID": "record-2", "title": "Second"}),
        ],
        vec![json!({"objectID": "record-3", "title": "Third"})],
    ]
}

fn preview_source_reader() -> ScriptedSourceReader {
    let settings = preview_settings();
    let document_pages = preview_document_pages();
    let source_record = AlgoliaIndexRecord {
        name: "products".to_string(),
        // Deliberately differs from the sample. Preview counts catalog entries
        // without traversing the complete document export.
        entries: SOURCE_METADATA_RECORD_COUNT,
        updated_at: "2026-07-30T00:00:00Z".to_string(),
        pending_task: false,
    };
    let mut reader = ScriptedSourceReader::new("PREVIEW_FIXTURE", "products");
    reader.push_quiescent(source_record.clone());
    reader.push_pass(settings.clone(), document_pages.clone(), vec![], vec![]);
    reader.push_pass(settings, document_pages, vec![], vec![]);
    reader.push_quiescent(source_record);
    reader
}

fn preview_entry_json(entry: &TranslationReportEntry) -> Value {
    json!({
        "severity": entry.severity,
        "code": entry.code,
        "resource": entry.resource,
        "pageIndex": entry.page_index,
        "itemIndex": entry.item_index,
        "jsonPath": entry.json_path,
    })
}

fn expected_preview_entries() -> Vec<Value> {
    let outcome = translate_spool_payload(spool_payload(
        preview_settings(),
        preview_document_pages(),
        vec![],
        vec![],
    ));
    let report = match outcome {
        TranslationOutcome::Translated(translated) => translated.report,
        TranslationOutcome::Rejected(report) => {
            panic!("warning-only preview fixture must translate, got {report:#?}")
        }
    };
    report.entries.iter().map(preview_entry_json).collect()
}

async fn post_preview(app: &axum::Router) -> axum::response::Response {
    post_provider_preview(
        app,
        "algolia",
        json!({
            "appId": "PREVIEW_FIXTURE",
            "apiKey": "source-key",
            "sourceIndex": "products",
            "targetIndex": "shop"
        }),
    )
    .await
}

fn live_preview_receipt(status: StatusCode, body: &Value, report_codes: Vec<String>) -> Value {
    json!({
        "previewProof": "PASS",
        "previewStatus": status.as_u16(),
        "previewBody": body,
        "sourceCounts": body["sourceCounts"],
        "reportCodes": report_codes,
    })
}

fn snapshot_durable_state(root: &Path) -> BTreeMap<String, DurableStateSpecimen> {
    fn visit(root: &Path, current: &Path, snapshot: &mut BTreeMap<String, DurableStateSpecimen>) {
        let mut entries = fs::read_dir(current)
            .unwrap_or_else(|error| panic!("{} must remain readable: {error}", current.display()))
            .map(|entry| entry.expect("durable-state directory entry must remain readable"))
            .collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.file_name());

        for entry in entries {
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .expect("snapshot specimen must stay under the temp data root")
                .to_string_lossy()
                .into_owned();
            let file_type = entry
                .file_type()
                .expect("durable-state specimen kind must remain readable");
            if file_type.is_dir() {
                snapshot.insert(
                    relative,
                    DurableStateSpecimen {
                        kind: "directory",
                        sha256: None,
                    },
                );
                visit(root, &path, snapshot);
            } else if file_type.is_file() {
                let bytes = fs::read(&path).unwrap_or_else(|error| {
                    panic!("{} must remain readable: {error}", path.display())
                });
                snapshot.insert(
                    relative,
                    DurableStateSpecimen {
                        kind: "file",
                        sha256: Some(Sha256::digest(bytes).into()),
                    },
                );
            } else {
                panic!("unexpected durable-state specimen kind at {relative}");
            }
        }
    }

    let mut snapshot = BTreeMap::new();
    visit(root, root, &mut snapshot);
    snapshot
}

async fn seed_destination_index(root: &Path, index_name: &str, object_id: &str) {
    let manager = flapjack::IndexManager::new(root);
    manager
        .create_tenant(index_name)
        .expect("durable-state fixture index must be created by IndexManager");
    manager
        .add_documents_sync(
            index_name,
            vec![flapjack::types::Document {
                id: object_id.to_string(),
                fields: HashMap::from([(
                    "title".to_string(),
                    flapjack::types::FieldValue::Text(format!("fixture {object_id}")),
                )]),
            }],
        )
        .await
        .expect("durable-state fixture document must be committed");
    let quiesce = manager
        .quiesce_tenant(&index_name.to_string())
        .await
        .expect("durable-state fixture index must reach merge quiescence");
    drop(quiesce);
    drop(manager);
}

async fn seed_durable_state_specimens(root: &Path) -> BTreeMap<String, DurableStateSpecimen> {
    seed_destination_index(root, "shop", "target-before-preview").await;
    seed_destination_index(root, "bystander", "bystander-before-preview").await;
    fs::create_dir_all(root.join("migration_exports/jobs")).unwrap();
    fs::write(
        root.join("migration_exports/jobs/existing_job.json"),
        b"existing job sentinel",
    )
    .unwrap();
    fs::write(
        root.join("migration_exports/owner_metadata.json"),
        b"migration export root metadata sentinel",
    )
    .unwrap();
    fs::create_dir_all(root.join(".publication/existing_transaction")).unwrap();
    fs::write(
        root.join(".publication/existing_transaction/manifest.json"),
        b"publication sentinel",
    )
    .unwrap();

    let before = snapshot_durable_state(root);
    assert_eq!(
        before.len(),
        DURABLE_STATE_SPECIMEN_COUNT,
        "durable specimen inventory drifted"
    );
    for required in [
        "migration_exports/jobs",
        "migration_exports/jobs/existing_job.json",
        "migration_exports/owner_metadata.json",
        ".publication",
        ".publication/existing_transaction/manifest.json",
        "shop",
        "bystander",
    ] {
        assert!(
            before.contains_key(required),
            "required nonzero durable-state surface missing from specimen: {required}"
        );
    }
    println!("durable_state_specimens={}", before.len());
    before
}

async fn assert_preview_preserves_durable_state(
    root: &Path,
    before: BTreeMap<String, DurableStateSpecimen>,
    response: axum::response::Response,
) {
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert!(
        body.get("jobId").is_none(),
        "preview must return an advisory report, not an admitted migration receipt"
    );
    let after = snapshot_durable_state(root);
    assert_eq!(after.len(), before.len(), "durable specimen count changed");
    assert_eq!(
        after, before,
        "preview crossed a durable job, spool, staging, publication, target, or bystander owner"
    );
}

async fn post_migration_route(
    app: &axum::Router,
    path: String,
    body: Value,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .header("x-algolia-api-key", "admin-key")
                .header("x-algolia-application-id", "preview-contract-app")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn post_provider_preview(
    app: &axum::Router,
    provider: &str,
    body: Value,
) -> axum::response::Response {
    post_migration_route(app, format!("/1/migrations/{provider}/preview"), body).await
}

async fn live_preview_request_with_deadline<F, T>(
    deadline: Duration,
    request: F,
) -> Result<T, &'static str>
where
    F: Future<Output = T>,
{
    tokio::time::timeout(deadline, request)
        .await
        .map_err(|_| MEILISEARCH_LIVE_PREVIEW_DEADLINE_ERROR)
}

fn algolia_preview_app(tmp: &TempDir) -> axum::Router {
    let key_store = Arc::new(KeyStore::load_or_create(tmp.path(), "admin-key"));
    let source_factory = TestMigrationSourceReaderFactory::new(|source_provider| {
        assert_eq!(source_provider, AsyncMigrationSourceProvider::Algolia);
        Ok(Box::new(preview_source_reader()))
    });
    build_test_router(tmp, Some(key_store)).layer(Extension(source_factory))
}

fn sorted_object_keys(value: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap_or_else(|| panic!("expected a JSON object, got {value}"))
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

async fn post_provider_submit(
    app: &axum::Router,
    provider: &str,
    body: Value,
) -> axum::response::Response {
    post_migration_route(app, format!("/1/migrations/{provider}"), body).await
}

#[tokio::test]
async fn preview_http_report_matches_translation_owner_and_exact_source_counts() {
    let expected_entries = expected_preview_entries();
    assert!(
        expected_entries.contains(&json!({
            "severity": "Warning",
            "code": "PersistedNoBehaviorSetting",
            "resource": "Settings",
            "pageIndex": null,
            "itemIndex": null,
            "jsonPath": "$.allowCompressionOfIntegerArray"
        })),
        "the fixture must exercise the persisted-without-behavior warning contract"
    );

    let tmp = TempDir::new().unwrap();
    let app = algolia_preview_app(&tmp);

    let response = post_preview(&app).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;

    // mod.rs::preview_source_migration stops at
    // translation_session.rs::translate_spool_report. It must not call
    // mod.rs::submit_source_migration_impl,
    // MigrationJobRunner::submit_source_import_for_owner,
    // import.rs::spool_for_manager, or import.rs::import_accepted_export_inner.
    assert_eq!(body["report"]["entries"], Value::Array(expected_entries));
    assert_eq!(
        body["sourceCounts"],
        json!({
            // A preview request accepts exactly one sourceIndex, so the index
            // count is fixed by the request contract rather than discovery.
            "indexes": SINGLE_REQUESTED_SOURCE_INDEX_COUNT,
            "records": SOURCE_METADATA_RECORD_COUNT
        })
    );
}

#[test]
fn meilisearch_preview_translation_preserves_native_synonym_stable_id() {
    let stable_id = "meilisearch:synonym:url";
    let native_payload = json!({
        "url": ["https://search.example/synonym", "address"]
    });
    let artifact =
        SourceConfigurationArtifact::synonym_records(vec![SourceConfigurationRecord::new(
            stable_id.to_string(),
            native_payload.clone(),
        )
        .unwrap()]);
    let mut export = PreviewSourceExport::default();
    export
        .commit_configuration(&SourceConfigurationArtifact::settings(&json!({})))
        .unwrap();
    export.commit_configuration(&artifact).unwrap();
    assert_eq!(
        export.synonym_pages,
        vec![vec![native_payload]],
        "preview capture must preserve provider-native synonym vocabulary byte-for-value"
    );

    let outcome = translate_spool_payload(export.into_translation_input(
        "products".to_string(),
        "shop".to_string(),
        AsyncMigrationSourceProvider::Meilisearch,
    ));
    let translated = match outcome {
        TranslationOutcome::Translated(translated) => translated,
        TranslationOutcome::Rejected(report) => {
            panic!("native Meilisearch synonym must translate, got {report:#?}")
        }
    };

    assert_eq!(translated.report.summary.hard_rejections, 0);
    assert_eq!(translated.bundle.synonyms.len(), 1);
    assert_eq!(translated.bundle.synonyms[0].object_id(), stable_id);
    assert_eq!(
        serde_json::to_value(&translated.bundle.synonyms[0]).unwrap(),
        json!({
            "type": "onewaysynonym",
            "objectID": stable_id,
            "input": "url",
            "synonyms": ["https://search.example/synonym", "address"]
        })
    );
}

#[test]
fn meilisearch_preview_preserves_provider_native_settings_payload() {
    let native_settings = json!({
        "searchableAttributes": ["title"],
        "displayedAttributes": ["url", "apiKey", "title"],
        "stopWords": ["https://search.example/settings", "apiKey"]
    });
    let mut export = PreviewSourceExport::default();
    export
        .commit_configuration(&SourceConfigurationArtifact::settings(&native_settings))
        .unwrap();
    assert_eq!(
        export.settings, native_settings,
        "preview capture must not redact source-owned provider settings"
    );

    let outcome = translate_spool_payload(export.into_translation_input(
        "products".to_string(),
        "shop".to_string(),
        AsyncMigrationSourceProvider::Meilisearch,
    ));
    let translated = match outcome {
        TranslationOutcome::Translated(translated) => translated,
        TranslationOutcome::Rejected(report) => {
            panic!("native Meilisearch settings must not hard-reject, got {report:#?}")
        }
    };

    assert_eq!(translated.report.summary.hard_rejections, 0);
    assert_eq!(
        translated.bundle.settings.searchable_attributes,
        Some(vec!["title".to_string()])
    );
}

/// `flapjack-server/src/migrate.rs` declares its own deserialize-only
/// `MigrationPreviewResponse` because this owner is serialize-only with private
/// fields, so the two shapes have no compiler-enforced link. This test is that
/// link: renaming or dropping a key here fails now, instead of leaving
/// `flapjack migrate preview` to fail at runtime against a real server with
/// "migration preview returned an incompatible response". Exact key sets are
/// pinned only where the CLI model declares every key; entries carry
/// server-only keys, so they are pinned per CLI-consumed key.
#[tokio::test]
async fn preview_response_pins_the_json_keys_the_migrate_cli_deserializes() {
    let tmp = TempDir::new().unwrap();
    let app = algolia_preview_app(&tmp);

    let response = post_preview(&app).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;

    assert_eq!(
        sorted_object_keys(&body),
        ["documentSample", "report", "sourceCounts"]
    );
    assert_eq!(
        sorted_object_keys(&body["report"]),
        ["entries", "reportDigest", "summary"]
    );
    assert_eq!(
        sorted_object_keys(&body["sourceCounts"]),
        ["indexes", "records"]
    );
    for count in ["indexes", "records"] {
        assert!(
            body["sourceCounts"][count].is_u64(),
            "the CLI model deserializes sourceCounts.{count} as usize"
        );
    }

    let summary = &body["report"]["summary"];
    assert_eq!(
        sorted_object_keys(summary),
        ["hardRejections", "scopeGaps", "totalEntries", "warnings"]
    );
    for count in ["hardRejections", "scopeGaps", "totalEntries", "warnings"] {
        assert!(
            summary[count].is_u64(),
            "the CLI model deserializes summary.{count} as usize, and gates its exit code on \
             hardRejections"
        );
    }
    assert!(
        body["report"]["reportDigest"].is_string() || body["report"]["reportDigest"].is_null(),
        "the CLI model deserializes reportDigest as Option<String>"
    );

    let entry = body["report"]["entries"]
        .get(0)
        .expect("the preview fixture must report at least one entry");
    // Entries carry keys the CLI's model does not declare (`pageIndex`,
    // `itemIndex`), and serde ignores them, so pin presence and type of the
    // four keys the CLI actually deserializes instead of the whole key set.
    for rendered in ["code", "jsonPath", "resource", "severity"] {
        assert!(
            entry.get(rendered).is_some_and(Value::is_string),
            "the CLI deserializes and renders entry.{rendered} as a String, got {:?}",
            entry.get(rendered)
        );
    }
}

#[tokio::test]
async fn preview_does_not_write_durable_state_byte_identity() {
    let tmp = TempDir::new().unwrap();
    let app = algolia_preview_app(&tmp);
    let before = seed_durable_state_specimens(tmp.path()).await;
    let response = post_preview(&app).await;
    assert_preview_preserves_durable_state(tmp.path(), before, response).await;
}

#[tokio::test]
async fn preview_leaves_absent_target_and_unopened_publication_namespace_absent() {
    let tmp = TempDir::new().unwrap();
    let app = algolia_preview_app(&tmp);
    let target_index = tmp.path().join("shop");
    let publication_namespace = tmp.path().join(".publication");

    assert!(!target_index.exists(), "target must start absent");
    assert!(
        !publication_namespace.exists(),
        "publication namespace must start unopened"
    );

    let response = post_preview(&app).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;

    assert!(
        body.get("jobId").is_none(),
        "preview must return an advisory report, not an admitted migration receipt"
    );
    assert!(
        !target_index.exists(),
        "preview must not create, stage, or publish an absent target index"
    );
    assert!(
        !publication_namespace.exists(),
        "preview must not prepare an unopened publication namespace"
    );
}

#[tokio::test(start_paused = true)]
async fn live_preview_request_deadline_fires() {
    let deadline = Duration::from_secs(1);
    let guarded_request = tokio::spawn(live_preview_request_with_deadline(deadline, async move {
        tokio::time::sleep(deadline + Duration::from_secs(1)).await;
        "completed without a deadline"
    }));

    tokio::task::yield_now().await;
    tokio::time::advance(deadline).await;

    assert_eq!(
        guarded_request.await.unwrap(),
        Err(MEILISEARCH_LIVE_PREVIEW_DEADLINE_ERROR),
        "{MEILISEARCH_LIVE_PREVIEW_DEADLINE_ERROR}"
    );
}

#[tokio::test]
// `meilisearch_source_contract_kat.sh --preview-live` covers the same preview path
// through the released server CLI and never invokes this test. The only owner that
// runs this test directly is `tests/test_preview_process_deadline.sh`, which drives
// it against a loopback blackhole to prove the deadline below protects the test
// process lifecycle. Both need a live endpoint supplied by their fixture owner.
#[ignore = "needs a live source endpoint; run directly by tests/test_preview_process_deadline.sh"]
async fn meilisearch_live_preview_reports_exact_seeded_counts_and_codes() {
    let _env = with_env_var(MEILISEARCH_PREVIEW_LOOPBACK_ENV, "1");
    let endpoint = env::var(MEILISEARCH_LIVE_ENDPOINT_ENV)
        .expect("Meilisearch preview endpoint must be supplied by the live KAT owner");
    let source_api_key = env::var(MEILISEARCH_LIVE_API_KEY_ENV)
        .expect("Meilisearch preview API key must be supplied by the live KAT owner");
    let expected_record_count = env::var(MEILISEARCH_LIVE_EXPECTED_RECORDS_ENV)
        .expect("Meilisearch preview record count must be supplied by the live KAT fixture owner")
        .parse::<u64>()
        .expect("Meilisearch preview record count must be an unsigned integer");
    let tmp = TempDir::new().unwrap();
    let key_store = Arc::new(KeyStore::load_or_create(tmp.path(), "admin-key"));
    let app = build_test_router(&tmp, Some(key_store));

    let response = live_preview_request_with_deadline(
        MEILISEARCH_LIVE_PREVIEW_REQUEST_DEADLINE,
        post_provider_preview(
            &app,
            "meilisearch",
            json!({
                "endpoint": endpoint,
                "apiKey": source_api_key,
                "sourceIndex": "configured_pk",
                "targetIndex": "meilisearch_preview_target"
            }),
        ),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "preview error body: {body}");
    assert_eq!(
        body["sourceCounts"],
        json!({"indexes": 1, "records": expected_record_count})
    );

    let entries = body["report"]["entries"]
        .as_array()
        .expect("preview report entries must be an array")
        .clone();
    let report_codes = entries
        .iter()
        .map(|entry| {
            entry["code"]
                .as_str()
                .expect("preview report code must be a string")
                .to_string()
        })
        .collect::<Vec<_>>();
    // The report is sorted by (severity, resource, jsonPath, code), so the settings
    // warnings interleave by path rather than by code. The seeded fixture PATCHes
    // `typoTolerance.disableOnWords: ["SKU"]`, which the live server stores
    // lowercased, so the GET response carries no value-normalization warning.
    let report_contract = entries
        .iter()
        .map(|entry| {
            (
                entry["code"]
                    .as_str()
                    .expect("preview report code must be a string"),
                entry["jsonPath"]
                    .as_str()
                    .expect("preview report jsonPath must be a string"),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        report_contract,
        vec![
            ("ProductNotMigrated", "$"),
            ("ProductNotMigrated", "$"),
            ("ProductNotMigrated", "$"),
            ("ProductNotMigrated", "$"),
            ("ProductNotMigrated", "$"),
            ("MeilisearchSettingNotMigrated", "$.dictionary"),
            ("MeilisearchDocumentOrderNotContractual", "$.documents"),
            ("MeilisearchSettingNotMigrated", "$.facetSearch"),
            ("MeilisearchSettingNotMigrated", "$.nonSeparatorTokens"),
            ("MeilisearchSearchPaginationNotExportBound", "$.pagination"),
            ("MeilisearchSettingNotMigrated", "$.prefixSearch"),
            ("MeilisearchSettingNotMigrated", "$.proximityPrecision"),
            ("MeilisearchSettingNotMigrated", "$.rankingRules[5]"),
            ("MeilisearchSettingNotMigrated", "$.sortableAttributes"),
            ("MeilisearchSettingNotMigrated", "$.stopWords"),
        ],
        "live preview codes must remain owned by the existing Meilisearch translation matrix and live settings warning contract"
    );
    println!("{}", live_preview_receipt(status, &body, report_codes));
}

#[test]
fn live_preview_receipt_includes_status_body_counts_and_codes() {
    let body = json!({
        "sourceCounts": {"indexes": 1, "records": 3},
        "report": {"entries": []}
    });

    assert_eq!(
        live_preview_receipt(
            StatusCode::OK,
            &body,
            vec!["ProductNotMigrated".to_string()]
        ),
        json!({
            "previewProof": "PASS",
            "previewStatus": 200,
            "previewBody": body,
            "sourceCounts": {"indexes": 1, "records": 3},
            "reportCodes": ["ProductNotMigrated"],
        })
    );
}

#[tokio::test]
#[serial_test::serial(flapjack_outbound_url_policy)]
async fn hosted_algolia_preview_strips_cross_tenant_replica_topology() {
    use crate::api_profile::ApiProfile;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let replica_reads = Arc::new(AtomicUsize::new(0));
    let observed = replica_reads.clone();
    let source = axum::Router::new().fallback(move |request: Request<Body>| {
        let observed = observed.clone();
        async move {
            let payload = match request.uri().path() {
                "/1/indexes" => json!({"items":[{"name":"products","entries":1,"updatedAt":"2026-01-01T00:00:00Z","pendingTask":false}],"page":0,"nbPages":1}),
                "/1/indexes/products/settings" => json!({"searchableAttributes":["title"],"replicas":["other_customer_private_index"]}),
                "/1/indexes/products/rules/search" | "/1/indexes/products/synonyms/search" => json!({"hits":[],"nbHits":0,"page":0,"nbPages":0,"hitsPerPage":1000}),
                "/1/indexes/products/browse" => json!({"hits":[{"objectID":"one","title":"Own document"}]}),
                "/1/indexes/other_customer_private_index/settings" => {
                    observed.fetch_add(1, Ordering::SeqCst);
                    json!({"primary":"products","searchableAttributes":["title"]})
                }
                _ => return (StatusCode::NOT_FOUND, axum::Json(json!({"message":"unexpected source request"}))),
            };
            (StatusCode::OK, axum::Json(payload))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, source).await.unwrap();
    });
    let result = super::algolia_client::with_test_algolia_base_url_override(Some("APPID"), Some(&origin), async {
        let router = axum::Router::new()
            .route("/preview", axum::routing::post(super::preview_algolia_migration_http))
            .layer(Extension(ApiProfile::PaidBetaV5));
        router.oneshot(Request::builder().method("POST").uri("/preview")
            .header("content-type", "application/json")
            .body(Body::from(json!({"appId":"APPID","apiKey":"source-key-not-a-secret","sourceIndex":"products","targetIndex":"own_customer_products"}).to_string())).unwrap()).await.unwrap()
    }).await;
    server.abort();
    let status = result.status();
    let body = body_json(result).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["sourceCounts"]["records"], 1);
    assert_eq!(body["report"]["summary"]["hardRejections"], 0);
    assert_eq!(
        replica_reads.load(Ordering::SeqCst),
        0,
        "hosted imports must never read or publish another tenant's replica topology"
    );
}

#[tokio::test]
#[serial_test::serial(flapjack_outbound_url_policy)]
async fn algolia_preview_samples_one_slow_page_but_import_reads_every_page() {
    algolia_preview_review_case("normal").await;
}

#[tokio::test]
#[serial_test::serial(flapjack_outbound_url_policy)]
async fn algolia_preview_slow_first_browse_is_504() {
    algolia_preview_review_case("slow-browse").await;
}

#[tokio::test]
#[serial_test::serial(flapjack_outbound_url_policy)]
async fn algolia_preview_pending_task_is_504() {
    algolia_preview_review_case("pending").await;
}

#[tokio::test]
#[serial_test::serial(flapjack_outbound_url_policy)]
async fn algolia_preview_configuration_and_sample_share_deadline() {
    algolia_preview_review_case("slow-configuration").await;
}

#[tokio::test]
#[serial_test::serial(flapjack_outbound_url_policy)]
async fn algolia_preview_oversized_page_is_clamped() {
    algolia_preview_review_case("oversized").await;
}

#[tokio::test(start_paused = true)]
async fn algolia_preview_blocked_factory_keeps_deadline_and_runtime_live() {
    use super::preview_sample::Work;
    use std::sync::atomic::{AtomicBool, Ordering};
    assert_eq!(
        super::preview_sample::ALGOLIA_PREVIEW_DEADLINE,
        Duration::from_secs(8)
    );
    let entered = Arc::new(AtomicBool::new(false));
    let signal = entered.clone();
    let clock = expire_when(move || entered.load(Ordering::SeqCst));
    let release = Arc::new(AtomicBool::new(false));
    let gate = release.clone();
    let pool = Work::current().pool;
    assert!(Arc::ptr_eq(&pool, &Work::current().pool));
    let finished = Arc::new(AtomicBool::new(false));
    let ended = finished.clone();
    let observed = finished.clone();
    let heartbeat = tokio::spawn(async move {
        tokio::task::yield_now().await;
        observed.load(Ordering::SeqCst)
    });
    let payload = serde_json::from_value(json!({"appId":"PREVIEW_FIXTURE", "apiKey":"fixture",
        "sourceIndex":"products", "targetIndex":"shop"}))
    .unwrap();
    let result = super::preview_source_migration_with_test_reader(
        AsyncMigrationSourceProvider::Algolia, payload,
        move |_: &super::MigrateFromAlgoliaRequest| -> Result<ScriptedSourceReader, super::AlgoliaClientError> {
            signal.store(true, Ordering::SeqCst);
            hold_gate(&gate);
            finished.store(true, Ordering::SeqCst);
            Err(super::AlgoliaClientError::new(super::algolia_client::AlgoliaErrorKind::Transport,
                "factory finished"))
        }, crate::api_profile::ApiProfile::Full,
    ).await.unwrap_err();
    assert_eq!(
        (result.0, heartbeat.await.unwrap()),
        (StatusCode::GATEWAY_TIMEOUT, false),
        "deadline must fire and another task must run before the blocking factory finishes"
    );
    assert!(!ended.load(Ordering::SeqCst));
    clock.await.unwrap();
    release.store(true, Ordering::SeqCst);
    tokio::time::resume();
    drop(pool.acquire_many_owned(4).await.unwrap());
    assert!(ended.load(Ordering::SeqCst));
}

#[tokio::test]
async fn algolia_preview_factory_panic_is_safe_502() {
    let payload = serde_json::from_value(json!({"appId":"PREVIEW_FIXTURE", "apiKey":"fixture",
        "sourceIndex":"products", "targetIndex":"shop"}))
    .unwrap();
    let result = tokio::spawn(super::preview_source_migration_with_test_reader(
        AsyncMigrationSourceProvider::Algolia, payload,
        |_: &super::MigrateFromAlgoliaRequest| -> Result<ScriptedSourceReader, super::AlgoliaClientError> {
            panic!("internal factory panic detail")
        }, crate::api_profile::ApiProfile::Full,
    )).await.expect("factory panic must not escape preview").unwrap_err();
    assert_eq!(result.0, StatusCode::BAD_GATEWAY);
    assert_eq!(
        result.1 .0,
        json!({"status":502,"message":"Source client initialization failed"})
    );
}

async fn scripted_preview(
    factory: impl FnOnce(
            &super::MigrateFromAlgoliaRequest,
        ) -> Result<ScriptedSourceReader, super::AlgoliaClientError>
        + Send
        + 'static,
) -> Result<axum::Json<super::MigrationPreviewResponse>, super::MigrateError> {
    super::preview_source_migration_with_test_reader(AsyncMigrationSourceProvider::Algolia,
        serde_json::from_value(json!({"appId":"PREVIEW_FIXTURE","apiKey":"fixture","sourceIndex":"products","targetIndex":"shop"})).unwrap(),
        factory, crate::api_profile::ApiProfile::Full).await
}
fn hold_gate(release: &std::sync::atomic::AtomicBool) {
    use std::sync::atomic::Ordering::SeqCst;
    let watchdog = std::time::Instant::now();
    while !release.load(SeqCst) && watchdog.elapsed() < Duration::from_secs(11) {
        std::thread::sleep(Duration::from_millis(1));
    }
}
fn expire_when(ready: impl Fn() -> bool + Send + 'static) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while !ready() {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(super::preview_sample::ALGOLIA_PREVIEW_DEADLINE).await;
    })
}
fn isolated_work(pool: Arc<tokio::sync::Semaphore>) -> super::preview_sample::Work {
    super::preview_sample::Work {
        pool,
        deadline: tokio::time::Instant::now() + super::preview_sample::ALGOLIA_PREVIEW_DEADLINE,
    }
}
async fn wait_counter(counter: &std::sync::atomic::AtomicUsize, n: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while counter.load(std::sync::atomic::Ordering::SeqCst) != n {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
#[tokio::test(start_paused = true)]
async fn algolia_preview_saturation_never_starts_waiting_factory_and_recovers_permits() {
    use super::preview_sample::{ALGOLIA_PREVIEW_BLOCKING_LIMIT, TEST_WORK};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let pool = Arc::new(tokio::sync::Semaphore::new(ALGOLIA_PREVIEW_BLOCKING_LIMIT));
    assert_eq!(ALGOLIA_PREVIEW_BLOCKING_LIMIT, 4);
    let started = Arc::new(AtomicUsize::new(0));
    let ended = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut tasks = vec![];
    for _ in 0..ALGOLIA_PREVIEW_BLOCKING_LIMIT {
        let (started, ended, release) = (started.clone(), ended.clone(), release.clone());
        tasks.push(tokio::spawn(TEST_WORK.scope(
            isolated_work(pool.clone()),
            scripted_preview(move |_| {
                started.fetch_add(1, Ordering::SeqCst);
                hold_gate(&release);
                ended.fetch_add(1, Ordering::SeqCst);
                Ok(preview_source_reader())
            }),
        )));
    }
    wait_counter(&started, ALGOLIA_PREVIEW_BLOCKING_LIMIT).await;
    let extra = Arc::new(AtomicUsize::new(0));
    let observed = extra.clone();
    let clock = expire_when(|| true);
    let answer = TEST_WORK
        .scope(
            isolated_work(pool.clone()),
            scripted_preview(move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
                Ok(preview_source_reader())
            }),
        )
        .await;
    let state = (
        answer.map(|_| StatusCode::OK).unwrap_or_else(|e| e.0),
        extra.load(Ordering::SeqCst),
        pool.available_permits(),
    );
    let mut outcomes = vec![];
    for task in tasks {
        outcomes.push(task.await);
    }
    assert_eq!(ended.load(Ordering::SeqCst), 0);
    assert_eq!(pool.available_permits(), 0);
    clock.await.unwrap();
    release.store(true, Ordering::SeqCst);
    tokio::time::resume();
    wait_counter(&ended, ALGOLIA_PREVIEW_BLOCKING_LIMIT).await;
    let returned = tokio::time::timeout(
        Duration::from_secs(1),
        pool.clone()
            .acquire_many_owned(ALGOLIA_PREVIEW_BLOCKING_LIMIT as u32),
    )
    .await
    .unwrap()
    .unwrap();
    drop(returned);
    for result in outcomes {
        assert_eq!(result.unwrap().unwrap_err().0, StatusCode::GATEWAY_TIMEOUT);
    }
    assert_eq!(
        extra.load(Ordering::SeqCst),
        0,
        "timed-out factory must never start later"
    );
    assert_eq!(pool.available_permits(), ALGOLIA_PREVIEW_BLOCKING_LIMIT);
    assert_eq!(
        state,
        (StatusCode::GATEWAY_TIMEOUT, 0, 0),
        "queued preview must neither spawn nor free a live worker's permit"
    );
}
#[tokio::test(start_paused = true)]
async fn algolia_preview_blocked_translation_keeps_deadline_and_runtime_live() {
    use super::preview_sample::{TEST_TRANSLATE, TEST_WORK};
    use std::sync::atomic::{AtomicBool, Ordering};
    let pool = Arc::new(tokio::sync::Semaphore::new(1));
    let (started, ended) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let signal = started.clone();
    let clock = expire_when(move || signal.load(Ordering::SeqCst));
    let release = Arc::new(AtomicBool::new(false));
    let gate = release.clone();
    let observed = ended.clone();
    let heartbeat = tokio::spawn(async move {
        tokio::task::yield_now().await;
        observed.load(Ordering::SeqCst)
    });
    let held = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
    let (s, e, p, h) = (started.clone(), ended.clone(), pool.clone(), held.clone());
    let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        h.store(p.available_permits(), Ordering::SeqCst);
        s.store(true, Ordering::SeqCst);
        hold_gate(&gate);
        e.store(true, Ordering::SeqCst);
    });
    let result = TEST_WORK
        .scope(
            isolated_work(pool.clone()),
            TEST_TRANSLATE.scope(hook, scripted_preview(|_| Ok(preview_source_reader()))),
        )
        .await;
    let tick = heartbeat.await.unwrap();
    assert!(!ended.load(Ordering::SeqCst));
    clock.await.unwrap();
    release.store(true, Ordering::SeqCst);
    tokio::time::resume();
    let permit = tokio::time::timeout(Duration::from_secs(1), pool.clone().acquire_owned())
        .await
        .unwrap()
        .unwrap();
    drop(permit);
    assert!(started.load(Ordering::SeqCst));
    assert!(ended.load(Ordering::SeqCst));
    assert_eq!(
        (
            result.map(|_| StatusCode::OK).unwrap_or_else(|e| e.0),
            tick,
            held.load(Ordering::SeqCst)
        ),
        (StatusCode::GATEWAY_TIMEOUT, false, 0)
    );
}
#[tokio::test]
async fn algolia_preview_translation_panic_is_safe_500() {
    use super::preview_sample::{TEST_TRANSLATE, TEST_WORK};
    let pool = Arc::new(tokio::sync::Semaphore::new(1));
    let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(|| panic!("translation panic detail"));
    let result = tokio::spawn(TEST_WORK.scope(
        isolated_work(pool.clone()),
        TEST_TRANSLATE.scope(hook, scripted_preview(|_| Ok(preview_source_reader()))),
    ))
    .await
    .expect("translation panic escaped")
    .unwrap_err();
    assert_eq!(result.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        result.1 .0,
        json!({"status":500,"message":"Source translation failed"})
    );
    assert_eq!(pool.available_permits(), 1);
}
#[tokio::test]
#[serial_test::serial(flapjack_outbound_url_policy)]
async fn algolia_preview_catalog_ceiling_matches_import() {
    algolia_preview_review_case("ceiling").await;
    algolia_preview_review_case("over-ceiling").await;
}

async fn algolia_preview_review_case(case: &'static str) {
    use crate::api_profile::ApiProfile;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    const PAGES: usize = 40;
    const PAGE_SIZE: usize = 1_000;
    let catalog_count = match case {
        "ceiling" => 1_000_000,
        "over-ceiling" => 1_000_001,
        _ => PAGES * PAGE_SIZE,
    };
    let browses = Arc::new(AtomicUsize::new(0));
    let settings = Arc::new(AtomicUsize::new(0));
    let missing_count = Arc::new(AtomicBool::new(false));
    let source = axum::Router::new().fallback({
        let settings = settings.clone();
        let browses = browses.clone();
        let missing_count = missing_count.clone();
        move |request: Request<Body>| {
            let settings = settings.clone();
            let browses = browses.clone();
            let missing_count = missing_count.clone();
            async move {
                let path = request.uri().path().to_string();
                if case == "slow-configuration" && path != "/1/indexes" {
                    tokio::time::sleep(Duration::from_millis(2_500)).await;
                }
                let value =
                    if path == "/1/indexes" {
                        let mut entry = json!({"name":"products", "entries":catalog_count,
                        "updatedAt":"2026-12-18T00:00:00Z", "pendingTask":case == "pending"});
                        if missing_count.load(Ordering::SeqCst) {
                            entry.as_object_mut().unwrap().remove("entries");
                        }
                        json!({"items":[entry], "page":0, "nbPages":1})
                    } else if path.ends_with("/settings") {
                        settings.fetch_add(1, Ordering::SeqCst);
                        preview_settings()
                    } else if path.ends_with("/rules/search") || path.ends_with("/synonyms/search")
                    {
                        json!({"hits":[], "page":0, "nbPages":0})
                    } else if path.ends_with("/browse") {
                        let body = axum::body::to_bytes(request.into_body(), 1024)
                            .await
                            .unwrap();
                        let body: Value = serde_json::from_slice(&body).unwrap();
                        let page = body["cursor"]
                            .as_str()
                            .map(|s| s.parse::<usize>().unwrap())
                            .unwrap_or(0);
                        browses.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(if case == "slow-browse" {
                            9_000
                        } else {
                            // A full 40-page browse takes 12s, beyond both preview and API limits.
                            300
                        }))
                        .await;
                        let page_size = if case == "oversized" {
                            1_500
                        } else {
                            PAGE_SIZE
                        };
                        let hits = (0..page_size).map(|i| json!({
                        "objectID":format!("record-{}", page*PAGE_SIZE+i), "title":"sample"
                    })).collect::<Vec<_>>();
                        let mut value = json!({"hits":hits});
                        if page + 1 < PAGES {
                            value["cursor"] = json!((page + 1).to_string());
                        }
                        value
                    } else {
                        return (
                            StatusCode::NOT_FOUND,
                            axum::Json(json!({"message":"unexpected path"})),
                        );
                    };
                (StatusCode::OK, axum::Json(value))
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, source).await.unwrap();
    });
    let outcome = super::algolia_client::with_test_algolia_base_url_override(
        Some("APPID"),
        Some(&origin),
        async {
            let router = axum::Router::new()
                .route(
                    "/1/migrations/algolia/preview",
                    axum::routing::post(super::preview_algolia_migration_http),
                )
                .layer(Extension(ApiProfile::Full));
            let payload = json!({"appId":"APPID", "apiKey":"test-key-not-a-secret",
                "sourceIndex":"products", "targetIndex":"shop"});
            let request = || post_provider_preview(&router, "algolia", payload.clone());
            let response = tokio::time::timeout(Duration::from_secs(12), request())
                .await
                .map_err(|_| "preview exceeded its test watchdog")?;
            let status = response.status();
            let body = body_json(response).await;
            if case == "over-ceiling" {
                let expected = super::spool_error(super::spool::preview_limit_error());
                assert_eq!((status, body), (expected.0, expected.1 .0));
                assert_eq!(settings.load(Ordering::SeqCst), 0);
                assert_eq!(browses.load(Ordering::SeqCst), 0);
                return Ok(());
            }
            if matches!(case, "slow-browse" | "pending" | "slow-configuration") {
                assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
                assert_eq!(
                    body,
                    json!({"status":504, "message":
                    "source did not answer in time for preview; the import job is unaffected"})
                );
                if case == "pending" {
                    assert_eq!(browses.load(Ordering::SeqCst), 0);
                }
                return Ok(());
            }
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(browses.load(Ordering::SeqCst), 1);
            assert_eq!(
                body["sourceCounts"],
                json!({"indexes":1,"records":catalog_count})
            );
            let sample = &body["documentSample"];
            assert_eq!(sample["records"], PAGE_SIZE);
            assert_eq!(sample["maxPages"], 1);
            assert!(sample["note"].as_str().unwrap().contains("sample"));
            if matches!(case, "oversized" | "ceiling") {
                return Ok(());
            }
            // Import's unchanged full-snapshot reader must still follow every cursor.
            browses.store(0, Ordering::SeqCst);
            let mut reader = super::algolia_source_reader::AlgoliaSourceReader::new(
                "APPID",
                "test-key-not-a-secret",
                "products",
            )
            .unwrap();
            let mut export = PreviewSourceExport::default();
            super::source_reader::read_source_snapshot(&mut reader, &mut export)
                .await
                .unwrap();
            assert_eq!(browses.load(Ordering::SeqCst), PAGES);
            assert_eq!(export.record_count(), PAGES * PAGE_SIZE);
            // Missing catalog entries refuse before browsing, never silently scan.
            browses.store(0, Ordering::SeqCst);
            missing_count.store(true, Ordering::SeqCst);
            let response = request().await;
            assert!(!response.status().is_success());
            assert_eq!(browses.load(Ordering::SeqCst), 0);
            Ok::<(), &'static str>(())
        },
    )
    .await;
    server.abort();
    server.await.unwrap_err();
    assert_eq!(outcome, Ok(()));
}
