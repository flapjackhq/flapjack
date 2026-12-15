//! A record attribute named `_id` (MongoDB exports carry one) is an ordinary
//! attribute: the public `objectID` alone decides which record a write touches.
use super::*;
use serde_json::{json, Value};
use std::collections::HashMap;

const INDEX: &str = "ids";

fn app(state: Arc<AppState>) -> Router {
    crate::router::app_id_layer(
        Router::new()
            .route("/1/indexes/:indexName/batch", post(super::add_documents))
            .route(
                "/1/indexes/:indexName/:objectID",
                put(super::put_object).get(super::get_object),
            )
            .route(
                "/1/indexes/:indexName/:objectID/partial",
                post(super::partial_update_object),
            )
            .route(
                "/1/indexes/:indexName",
                post(super::add_record_auto_id).get(crate::handlers::search::search_get),
            )
            .route(
                "/1/indexes/:indexName/browse",
                post(crate::handlers::browse::browse_index),
            )
            .with_state(state),
    )
}

async fn send(app: &Router, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    (status, crate::test_helpers::body_json(response).await)
}

async fn write(app: &Router, method: &str, path: &str, body: Value) -> Value {
    let (status, response) = send(app, method, path, Some(body)).await;
    assert!(status.is_success(), "write refused: {status} {response}");
    response
}

async fn record(app: &Router, object_id: &str) -> Option<Value> {
    let (status, body) = send(app, "GET", &format!("/1/indexes/{INDEX}/{object_id}"), None).await;
    (status == StatusCode::OK).then_some(body)
}

async fn hits(app: &Router, params: &str) -> Value {
    send(app, "GET", &format!("/1/indexes/{INDEX}?{params}"), None)
        .await
        .1
}

/// Seeds `old`, whose objectID equals the `_id` every later write carries.
async fn seeded() -> (TempDir, Arc<AppState>, Router) {
    let tmp = TempDir::new().unwrap();
    let state = make_write_guard_state(&tmp);
    let app = app(state.clone());
    write(
        &app,
        "POST",
        &format!("/1/indexes/{INDEX}/batch"),
        json!({"requests":[{"action":"addObject","body":{"objectID":"old","title":"original"}}]}),
    )
    .await;
    (tmp, state, app)
}

async fn assert_old_untouched(app: &Router) {
    let old = record(app, "old")
        .await
        .expect("the existing record must survive");
    assert_eq!(old, json!({"objectID":"old","title":"original"}));
}

#[tokio::test]
async fn batch_add_with_body_id_creates_the_named_record() {
    let (_tmp, _state, app) = seeded().await;
    let response = write(
        &app,
        "POST",
        &format!("/1/indexes/{INDEX}/batch"),
        json!({"requests":[{"action":"addObject","body":{"objectID":"new","_id":"old","title":"incoming"}}]}),
    )
    .await;
    assert_eq!(response["objectIDs"], json!(["new"]));
    assert_eq!(
        record(&app, "new").await,
        Some(json!({"objectID":"new","_id":"old","title":"incoming"})),
        "the acknowledged objectID must exist with `_id` as an ordinary attribute"
    );
    assert_old_untouched(&app).await;
}

#[tokio::test]
async fn thousand_adds_sharing_one_body_id_create_a_thousand_records() {
    let (_tmp, state, app) = seeded().await;
    let requests: Vec<Value> = (0..1000)
        .map(|n| json!({"action":"addObject","body":{"objectID":format!("n-{n}"),"_id":"old","n":n}}))
        .collect();
    let response = write(
        &app,
        "POST",
        &format!("/1/indexes/{INDEX}/batch"),
        json!({ "requests": requests }),
    )
    .await;
    assert_eq!(response["objectIDs"].as_array().unwrap().len(), 1000);
    assert_eq!(state.manager.tenant_doc_count(INDEX), Some(1001));
    assert_eq!(record(&app, "n-999").await.unwrap()["_id"], "old");
    assert_old_untouched(&app).await;
}

#[tokio::test]
async fn batch_update_and_multi_index_add_keep_the_named_record() {
    let (_tmp, _state, app) = seeded().await;
    write(
        &app,
        "POST",
        &format!("/1/indexes/{INDEX}/batch"),
        json!({"requests":[{"action":"updateObject","body":{"objectID":"upd","_id":"old","v":1}}]}),
    )
    .await;
    write(
        &app,
        "POST",
        "/1/indexes/*/batch",
        json!({"requests":[{"indexName":INDEX,"action":"addObject","body":{"objectID":"multi","_id":"old","v":2}}]}),
    )
    .await;
    assert_eq!(record(&app, "upd").await.unwrap()["_id"], "old");
    assert_eq!(record(&app, "multi").await.unwrap()["_id"], "old");
    assert_old_untouched(&app).await;
}

#[tokio::test]
async fn save_object_with_body_id_saves_the_path_object_id() {
    let (_tmp, _state, app) = seeded().await;
    let response = write(
        &app,
        "PUT",
        &format!("/1/indexes/{INDEX}/new"),
        json!({"_id":"old","title":"incoming"}),
    )
    .await;
    assert_eq!(response["objectID"], "new");
    assert_eq!(
        record(&app, "new").await,
        Some(json!({"objectID":"new","_id":"old","title":"incoming"}))
    );
    assert_old_untouched(&app).await;
}

#[tokio::test]
async fn partial_update_setting_body_id_does_not_move_the_record() {
    let (_tmp, _state, app) = seeded().await;
    // Creates `created` through the partial path.
    write(
        &app,
        "POST",
        &format!("/1/indexes/{INDEX}/created/partial"),
        json!({"_id":"old","v":1}),
    )
    .await;
    // Patches an existing record, single and batch.
    write(
        &app,
        "PUT",
        &format!("/1/indexes/{INDEX}/kept"),
        json!({"v":1}),
    )
    .await;
    write(
        &app,
        "POST",
        &format!("/1/indexes/{INDEX}/kept/partial"),
        json!({"_id":"old"}),
    )
    .await;
    write(
        &app,
        "POST",
        &format!("/1/indexes/{INDEX}/batch"),
        json!({"requests":[
            {"action":"partialUpdateObject","body":{"objectID":"batch-created","_id":"old"}},
            {"action":"partialUpdateObject","body":{"objectID":"kept","w":2}}
        ]}),
    )
    .await;
    assert_eq!(
        record(&app, "created").await,
        Some(json!({"objectID":"created","_id":"old","v":1}))
    );
    assert_eq!(
        record(&app, "kept").await,
        Some(json!({"objectID":"kept","_id":"old","v":1,"w":2}))
    );
    assert_eq!(record(&app, "batch-created").await.unwrap()["_id"], "old");
    assert_old_untouched(&app).await;
}

#[tokio::test]
async fn generated_id_is_the_identity_when_the_body_has_only_id() {
    let (_tmp, _state, app) = seeded().await;
    let response = write(
        &app,
        "POST",
        &format!("/1/indexes/{INDEX}"),
        json!({"_id":"old","title":"incoming"}),
    )
    .await;
    let generated = response["objectID"].as_str().unwrap().to_owned();
    assert_ne!(generated, "old");
    assert_eq!(
        record(&app, &generated).await,
        Some(json!({"objectID":generated,"_id":"old","title":"incoming"}))
    );
    // The batch generated-id path keeps the same rule.
    let batch = write(
        &app,
        "POST",
        &format!("/1/indexes/{INDEX}/batch"),
        json!({"requests":[{"action":"addObject","body":{"_id":"old","title":"batch"}}]}),
    )
    .await;
    let batch_id = batch["objectIDs"][0].as_str().unwrap().to_owned();
    assert_eq!(record(&app, &batch_id).await.unwrap()["_id"], "old");
    assert_old_untouched(&app).await;
}

#[tokio::test]
async fn body_id_is_searchable_and_returned_like_any_attribute() {
    let (_tmp, state, app) = seeded().await;
    // As in Algolia, a string filter needs the attribute declared for faceting.
    let settings = flapjack::index::settings::IndexSettings {
        attributes_for_faceting: vec!["filterOnly(_id)".to_string()],
        ..Default::default()
    };
    settings
        .save(state.manager.base_path.join(INDEX).join("settings.json"))
        .unwrap();
    state.manager.invalidate_settings_cache(INDEX);
    write(
        &app,
        "POST",
        &format!("/1/indexes/{INDEX}/batch"),
        json!({"requests":[{"action":"addObject","body":{"objectID":"new","_id":"mongoref","title":"incoming"}}]}),
    )
    .await;
    let found = hits(&app, "query=mongoref").await;
    assert_eq!(found["nbHits"], 1, "{found}");
    assert_eq!(found["hits"][0]["objectID"], "new");
    assert_eq!(found["hits"][0]["_id"], "mongoref");
    let filtered = hits(&app, "filters=_id%3Amongoref").await;
    assert_eq!(filtered["nbHits"], 1, "{filtered}");
    let (status, browsed) = send(
        &app,
        "POST",
        &format!("/1/indexes/{INDEX}/browse"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let browsed_new = browsed["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|hit| hit["objectID"] == "new")
        .expect("browse returns the record under its objectID");
    assert_eq!(browsed_new["_id"], "mongoref");
}

#[tokio::test]
async fn replicated_writes_keep_the_same_identity_on_the_follower() {
    let (_tmp, state, app) = seeded().await;
    write(
        &app,
        "POST",
        &format!("/1/indexes/{INDEX}/batch"),
        json!({"requests":[
            {"action":"addObject","body":{"objectID":"new","_id":"old","title":"incoming"}},
            {"action":"partialUpdateObject","body":{"objectID":"kept","_id":"old"}}
        ]}),
    )
    .await;
    let ops = state
        .manager
        .get_oplog(INDEX)
        .unwrap()
        .read_since(0)
        .unwrap();
    let follower_dir = TempDir::new().unwrap();
    let follower = flapjack::IndexManager::new(follower_dir.path());
    crate::handlers::internal::apply_ops_to_manager(&follower, INDEX, &ops)
        .await
        .unwrap();
    let old = follower
        .get_document(INDEX, "old")
        .unwrap()
        .expect("follower keeps `old`");
    assert_eq!(
        old.fields.get("title"),
        Some(&FieldValue::Text("original".into())),
        "follower overwrote `old`: {old:?}"
    );
    for id in ["new", "kept"] {
        let replica = follower
            .get_document(INDEX, id)
            .unwrap()
            .unwrap_or_else(|| panic!("follower lost `{id}`"));
        assert_eq!(
            replica.fields.get("_id"),
            Some(&FieldValue::Text("old".into()))
        );
    }
    assert_eq!(follower.tenant_doc_count(INDEX), Some(3));
}

/// A stored record's attributes, without the filter copy of its objectID that
/// every record read back from the index carries.
fn attributes(document: flapjack::types::Document) -> HashMap<String, FieldValue> {
    let mut fields = document.fields;
    fields.remove("objectID");
    fields
}

fn sent(body: Value) -> HashMap<String, FieldValue> {
    flapjack::types::Document::from_body(String::new(), body.as_object().unwrap().clone()).fields
}

/// Records written again after a read-back (partial update, save over an
/// existing record) must reach a follower and a restart replay with exactly
/// the attributes the customer sent: no `_id` the customer never sent.
#[tokio::test]
async fn rewritten_records_replay_with_only_the_attributes_sent() {
    let (_tmp, state, app) = seeded().await;
    let index = format!("/1/indexes/{INDEX}");
    write(&app, "PUT", &format!("{index}/p"), json!({"v":1})).await;
    write(&app, "POST", &format!("{index}/p/partial"), json!({"w":2})).await;
    write(&app, "PUT", &format!("{index}/q"), json!({"v":1})).await;
    write(&app, "PUT", &format!("{index}/q"), json!({"v":2})).await;
    write(&app, "PUT", &format!("{index}/m"), json!({"_id":"m","v":1})).await;
    write(&app, "POST", &format!("{index}/m/partial"), json!({"w":2})).await;
    write(
        &app,
        "POST",
        &format!("{index}/batch"),
        json!({"requests":[{"action":"partialUpdateObject","body":{"objectID":"old","w":2}}]}),
    )
    .await;
    let expected = [
        ("p", json!({"v":1,"w":2})),
        ("q", json!({"v":2})),
        ("m", json!({"_id":"m","v":1,"w":2})),
        ("old", json!({"title":"original","w":2})),
    ];
    for (id, body) in &expected {
        let mut full = body.clone();
        full["objectID"] = json!(id);
        assert_eq!(
            record(&app, id).await.as_ref(),
            Some(&full),
            "writer `{id}`"
        );
    }
    let ops = state
        .manager
        .get_oplog(INDEX)
        .unwrap()
        .read_since(0)
        .unwrap();

    let follower_dir = TempDir::new().unwrap();
    let follower = flapjack::IndexManager::new(follower_dir.path());
    crate::handlers::internal::apply_ops_to_manager(&follower, INDEX, &ops)
        .await
        .unwrap();
    let restart_dir = TempDir::new().unwrap();
    let restarted = flapjack::IndexManager::new(restart_dir.path());
    restarted.create_tenant(INDEX).unwrap();
    restarted.replay_ha_entries(INDEX, &ops).await.unwrap();

    for (copy, manager) in [("follower", &follower), ("restart replay", &restarted)] {
        for (id, body) in &expected {
            let stored = manager
                .get_document(INDEX, id)
                .unwrap()
                .unwrap_or_else(|| panic!("{copy} lost `{id}`"));
            assert_eq!(attributes(stored), sent(body.clone()), "{copy} `{id}`");
        }
    }
}

/// A body attribute named `id` is ordinary, as in Algolia: kept exactly as
/// sent on every write path and never used as the record's identity.
#[tokio::test]
async fn body_id_field_is_an_ordinary_attribute_on_every_write_path() {
    let (_tmp, state, app) = seeded().await;
    let index = format!("/1/indexes/{INDEX}");
    write(&app, "PUT", &format!("{index}/p"), json!({"id":"x","v":1})).await;
    assert_eq!(
        record(&app, "p").await,
        Some(json!({"objectID":"p","id":"x","v":1}))
    );
    write(
        &app,
        "POST",
        &format!("{index}/p/partial"),
        json!({"id":"y"}),
    )
    .await;
    let auto = write(&app, "POST", &index, json!({"id":"old","t":"auto"})).await;
    let batch = write(
        &app,
        "POST",
        &format!("{index}/batch"),
        json!({"requests":[
            {"action":"updateObject","body":{"objectID":"u","id":"old"}},
            {"action":"addObject","body":{"objectID":"a","id":"old"}},
            {"action":"addObject","body":{"id":"old","t":"batch"}},
            {"action":"partialUpdateObject","body":{"objectID":"bp","id":"old"}}
        ]}),
    )
    .await;
    let legacy = write(
        &app,
        "POST",
        &format!("{index}/batch"),
        json!({"objectID":"l","id":"old"}),
    )
    .await;
    assert_eq!(legacy["objectIDs"], json!(["l"]), "{legacy}");

    assert_eq!(
        record(&app, "p").await,
        Some(json!({"objectID":"p","id":"y","v":1}))
    );
    let auto_id = auto["objectID"].as_str().unwrap();
    let batch_auto_id = batch["objectIDs"][2].as_str().unwrap();
    assert_ne!(auto_id, "old");
    assert_ne!(batch_auto_id, "old");
    assert_eq!(
        record(&app, auto_id).await,
        Some(json!({"objectID":auto_id,"id":"old","t":"auto"}))
    );
    assert_eq!(
        record(&app, batch_auto_id).await,
        Some(json!({"objectID":batch_auto_id,"id":"old","t":"batch"}))
    );
    for id in ["u", "a", "bp", "l"] {
        assert_eq!(
            record(&app, id).await,
            Some(json!({"objectID":id,"id":"old"})),
            "`{id}`"
        );
    }
    assert_old_untouched(&app).await;
    assert_eq!(state.manager.tenant_doc_count(INDEX), Some(8));

    // `id` cannot stand in for a missing objectID where one is required.
    for action in ["updateObject", "partialUpdateObject", "deleteObject"] {
        let (status, body) = send(
            &app,
            "POST",
            &format!("{index}/batch"),
            Some(json!({"requests":[{"action":action,"body":{"id":"old"}}]})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{action}: {body}");
    }
    assert_old_untouched(&app).await;
}

/// Algolia accepts an integer objectID and stores it as a string; any other
/// non-string objectID is refused, on every public write path alike.
#[tokio::test]
async fn integer_object_id_is_the_identity_on_public_write_paths() {
    let (_tmp, state, app) = seeded().await;
    let index = format!("/1/indexes/{INDEX}");
    let batch = write(
        &app,
        "POST",
        &format!("{index}/batch"),
        json!({"requests":[
            {"action":"addObject","body":{"objectID":12,"v":1}},
            {"action":"updateObject","body":{"objectID":13,"v":1}},
            {"action":"partialUpdateObject","body":{"objectID":14,"v":1}},
            {"action":"partialUpdateObject","body":{"objectID":13,"w":2}}
        ]}),
    )
    .await;
    assert_eq!(batch["objectIDs"], json!(["12", "13", "14", "13"]));
    let auto = write(&app, "POST", &index, json!({"objectID":15,"v":1})).await;
    assert_eq!(auto["objectID"], "15");
    assert_eq!(
        record(&app, "12").await,
        Some(json!({"objectID":"12","v":1}))
    );
    assert_eq!(
        record(&app, "13").await,
        Some(json!({"objectID":"13","v":1,"w":2}))
    );
    assert_eq!(
        record(&app, "14").await,
        Some(json!({"objectID":"14","v":1}))
    );
    assert_eq!(
        record(&app, "15").await,
        Some(json!({"objectID":"15","v":1}))
    );
    let deleted = write(
        &app,
        "POST",
        &format!("{index}/batch"),
        json!({"requests":[{"action":"deleteObject","body":{"objectID":12}}]}),
    )
    .await;
    assert_eq!(deleted["objectIDs"], json!(["12"]));
    assert_eq!(record(&app, "12").await, None);
    assert_eq!(state.manager.tenant_doc_count(INDEX), Some(4));

    for body in [
        json!({"requests":[{"action":"addObject","body":{"objectID":1.5}}]}),
        json!({"requests":[{"action":"updateObject","body":{"objectID":true}}]}),
        json!({"requests":[{"action":"partialUpdateObject","body":{"objectID":null}}]}),
        json!({"requests":[{"action":"deleteObject","body":{"objectID":[1]}}]}),
    ] {
        let (status, response) =
            send(&app, "POST", &format!("{index}/batch"), Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {response}");
    }
    let (status, response) = send(&app, "POST", &index, Some(json!({"objectID":{"a":1}}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
    assert_eq!(state.manager.tenant_doc_count(INDEX), Some(4));
}

/// The single-record body posted to `/batch` follows the same objectID rule:
/// `id` is not an identity and an integer objectID is stringified.
#[tokio::test]
async fn single_record_batch_body_uses_only_the_object_id_rule() {
    let (_tmp, state, app) = seeded().await;
    let path = format!("/1/indexes/{INDEX}/batch");
    let (status, body) = send(&app, "POST", &path, Some(json!({"id":"old","t":1}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let saved = write(&app, "POST", &path, json!({"objectID":12,"v":1})).await;
    assert_eq!(saved["objectIDs"], json!(["12"]), "{saved}");
    assert_eq!(
        record(&app, "12").await,
        Some(json!({"objectID":"12","v":1}))
    );
    assert_old_untouched(&app).await;
    assert_eq!(state.manager.tenant_doc_count(INDEX), Some(2));
}

/// A multi-index batch is checked whole before any index is written: a bad
/// objectID in a later index's action leaves every earlier index unchanged.
#[tokio::test]
async fn multi_index_batch_with_a_bad_object_id_writes_nothing() {
    let (_tmp, state, app) = seeded().await;
    for bad in [
        json!({"indexName":"other","action":"addObject","body":{"objectID":1.5}}),
        json!({"indexName":"other","action":"updateObject","body":{"objectID":true}}),
        json!({"indexName":"other","action":"updateObject","body":{"v":1}}),
        json!({"indexName":"other","action":"partialUpdateObject","body":{"objectID":null}}),
        json!({"indexName":"other","action":"deleteObject","body":{"objectID":[1]}}),
        json!({"indexName":"other","action":"deleteObject","body":{}}),
    ] {
        let request = json!({"requests":[
            {"indexName":INDEX,"action":"addObject","body":{"objectID":"x","v":1}},
            bad.clone()
        ]});
        let (status, body) = send(&app, "POST", "/1/indexes/*/batch", Some(request)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
        assert_eq!(record(&app, "x").await, None, "{bad} wrote `x`");
    }
    assert_old_untouched(&app).await;
    assert_eq!(state.manager.tenant_doc_count(INDEX), Some(1));
}

/// An empty objectID names no record a URL can address, so every write path
/// refuses it through the one objectID rule.
#[tokio::test]
async fn empty_object_id_is_refused_on_every_write_path() {
    let (_tmp, state, app) = seeded().await;
    let index = format!("/1/indexes/{INDEX}");
    let batch = format!("{index}/batch");
    for (path, body) in [
        (index.clone(), json!({"objectID":"","v":1})),
        (batch.clone(), json!({"objectID":"","v":1})),
        (
            batch.clone(),
            json!({"requests":[{"action":"addObject","body":{"objectID":"","v":1}}]}),
        ),
        (
            batch.clone(),
            json!({"requests":[{"action":"updateObject","body":{"objectID":"","v":1}}]}),
        ),
        (
            batch.clone(),
            json!({"requests":[{"action":"partialUpdateObject","body":{"objectID":"","v":1}}]}),
        ),
        (
            batch.clone(),
            json!({"requests":[{"action":"deleteObject","body":{"objectID":""}}]}),
        ),
    ] {
        let (status, response) = send(&app, "POST", &path, Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {body}: {response}");
    }
    // The router passes an empty path segment to the partial-update handler
    // as ""; `PUT {index}/` matches no object route.
    for (method, path, refused) in [
        ("POST", format!("{index}//partial"), StatusCode::BAD_REQUEST),
        ("PUT", format!("{index}/"), StatusCode::NOT_FOUND),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(&path)
            .header("content-type", "application/json")
            .body(Body::from(json!({"v":1}).to_string()))
            .unwrap();
        let status = app.clone().oneshot(request).await.unwrap().status();
        assert_eq!(status, refused, "{method} {path}");
    }
    assert_old_untouched(&app).await;
    assert_eq!(state.manager.tenant_doc_count(INDEX), Some(1));
}

/// An S3 store that keeps what is written, for an HA log in this process.
pub(super) async fn persistent_store() -> wiremock::MockServer {
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    let objects = Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<
        String,
        Vec<u8>,
    >::new()));
    Mock::given(wiremock::matchers::any())
        .respond_with(move |request: &wiremock::Request| {
            let query: HashMap<_, _> = request.url.query_pairs().into_owned().collect();
            let key = request.url.path().trim_start_matches("/ids-log/").to_owned();
            let mut objects = objects.lock().unwrap();
            if request.method.as_str() == "GET" && query.contains_key("list-type") {
                let prefix = query.get("prefix").map(String::as_str).unwrap_or("");
                let after = query.get("start-after").map(String::as_str).unwrap_or("");
                let contents: String = objects
                    .keys()
                    .filter(|key| key.starts_with(prefix) && key.as_str() > after)
                    .map(|key| format!("<Contents><Key>{key}</Key><Size>1</Size><LastModified>2026-12-06T00:00:00Z</LastModified></Contents>"))
                    .collect();
                return ResponseTemplate::new(200).set_body_string(format!(
                    "<ListBucketResult><Name>ids-log</Name><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"
                ));
            }
            match request.method.as_str() {
                "PUT" if objects.contains_key(&key) => ResponseTemplate::new(412),
                "PUT" => {
                    objects.insert(key, request.body.clone());
                    ResponseTemplate::new(200)
                }
                "GET" => objects.get(&key).map_or_else(
                    || ResponseTemplate::new(404),
                    |bytes| ResponseTemplate::new(200).set_body_bytes(bytes.clone()),
                ),
                _ => ResponseTemplate::new(405),
            }
        })
        .mount(&server)
        .await;
    server
}

/// The HA pipeline batch turns bodies into records through the same step as
/// the ordinary batch: `_id` and `id` stay attributes, an integer objectID is
/// stringified, and a bad or missing identity is refused before admission.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
#[allow(clippy::await_holding_lock)]
async fn pipeline_batch_uses_the_same_object_id_rule() {
    use crate::test_helpers::{EnvVarRestoreGuard, ENV_MUTEX};
    let _env = ENV_MUTEX.lock().unwrap();
    let server = persistent_store().await;
    let _guards = [
        EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_PIPELINE", "1"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "ids-log"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1"),
        EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", &server.uri()),
        EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test"),
        EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test"),
        EnvVarRestoreGuard::set("FLAPJACK_HA_INDEX_IDENTITIES", r#"{"ids":"ids-pipeline"}"#),
    ];
    let tmp = TempDir::new().unwrap();
    let state = make_write_guard_state(&tmp);
    state.manager.create_tenant(INDEX).unwrap();
    let mut config = flapjack::index::ha_log::HaLogConfig::from_env()
        .unwrap()
        .unwrap();
    config.prepare_registrations(tmp.path()).unwrap();
    state.manager.enable_ha_log(config).await.unwrap();
    let log = Arc::clone(state.manager.ha_log().unwrap());
    assert!(log.config.pipeline_enabled());
    assert!(log.promote(&state.manager, INDEX, 1).await.unwrap());
    let app = app(state.clone());
    let batch = format!("/1/indexes/{INDEX}/batch");

    let saved = write(
        &app,
        "POST",
        &batch,
        json!({"requests":[
            {"action":"addObject","body":{"objectID":"m","_id":"old","v":1}},
            {"action":"addObject","body":{"objectID":12,"v":2}},
            {"action":"addObject","body":{"id":"old","t":"generated"}},
            {"action":"updateObject","body":{"objectID":"u","id":"old"}}
        ]}),
    )
    .await;
    assert!(
        state
            .manager
            .wait_for_pending_tasks(std::time::Duration::from_secs(5))
            .await,
        "confirmed identity fixture did not finish APPLY before record reads"
    );
    let generated = saved["objectIDs"][2].as_str().unwrap().to_owned();
    assert_ne!(generated, "old");
    assert_eq!(saved["objectIDs"], json!(["m", "12", generated, "u"]));
    assert_eq!(
        record(&app, "m").await,
        Some(json!({"objectID":"m","_id":"old","v":1}))
    );
    assert_eq!(
        record(&app, "12").await,
        Some(json!({"objectID":"12","v":2}))
    );
    assert_eq!(
        record(&app, &generated).await,
        Some(json!({"objectID":generated,"id":"old","t":"generated"}))
    );
    assert_eq!(
        record(&app, "u").await,
        Some(json!({"objectID":"u","id":"old"}))
    );
    assert_eq!(record(&app, "old").await, None);

    for refused in [
        json!({"requests":[
            {"action":"addObject","body":{"objectID":"late","v":1}},
            {"action":"partialUpdateObject","body":{"id":"m","v":9}}
        ]}),
        json!({"requests":[
            {"action":"addObject","body":{"objectID":"late","v":1}},
            {"action":"addObject","body":{"objectID":"","v":1}}
        ]}),
    ] {
        let (status, body) = send(&app, "POST", &batch, Some(refused.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}: {body}");
    }
    assert_eq!(record(&app, "late").await, None);
    assert_eq!(state.manager.tenant_doc_count(INDEX), Some(4));
    state.manager.graceful_shutdown().await;
}
