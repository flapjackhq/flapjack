//! Faceted string values longer than 1,000 bytes, through the public routes.
//!
//! A facet value is cut to at most 1,000 characters, never inside a character
//! (Algolia: "Each facet value is truncated to a maximum of 1,000 characters").
//! Cutting at byte 1000 used to panic the index's write thread when that byte
//! fell inside a multi-byte character, which left every later write answering
//! 429 and, after a restart replayed the row, every read answering 500. The
//! restart case is `index::manager::tests::poisoned_facet_replay_tests` in the core
//! crate, which can write the crate-private admission log directly.
use axum::http::{Method, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::time::{timeout, Duration};

use crate::test_helpers::{body_json, build_test_router, send_empty_request, send_json_request};

const INDEX: &str = "long_facets";
/// A healthy write publishes in milliseconds; this bound only turns a dead
/// write thread into a failed assertion instead of a hung test.
const WRITE_DEADLINE: Duration = Duration::from_secs(30);

fn e_acute(n: usize) -> String {
    "\u{e9}".repeat(n)
}

fn emoji(n: usize) -> String {
    "\u{1F600}".repeat(n)
}

fn chars(s: &str) -> usize {
    s.chars().count()
}

async fn call(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let response = timeout(WRITE_DEADLINE, async {
        match body {
            Some(body) => send_json_request(app, method, uri, body).await,
            None => send_empty_request(app, method, uri).await,
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{uri} gave no answer within {WRITE_DEADLINE:?}"));
    let status = response.status();
    (status, body_json(response).await)
}

async fn declare_brand_facet(app: &Router) {
    put_settings(app, json!({"attributesForFaceting": ["brand"]})).await;
}

async fn put_settings(app: &Router, settings: Value) {
    let (status, body) = call(
        app,
        Method::PUT,
        &format!("/1/indexes/{INDEX}/settings"),
        Some(settings),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    wait_published(app, &body["taskID"]).await;
}

async fn wait_published(app: &Router, task_id: &Value) {
    let uri = format!("/1/indexes/{INDEX}/task/{task_id}");
    timeout(WRITE_DEADLINE, async {
        loop {
            let response = send_empty_request(app, Method::GET, &uri).await;
            let status = response.status();
            let body = body_json(response).await;
            assert_eq!(status, StatusCode::OK, "task {task_id}: {body}");
            if body["status"] == "published" {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("task {task_id} never published"));
}

/// Save one record the way the stock client's saveObject does and wait for
/// its task, asserting both the answer and the publication.
async fn save_and_publish(app: &Router, object_id: &str, brand: &str) {
    save_value_and_publish(app, object_id, json!(brand)).await;
}

async fn save_value_and_publish(app: &Router, object_id: &str, brand: Value) {
    save_record_and_publish(app, json!({"objectID": object_id, "brand": brand})).await;
}

async fn save_record_and_publish(app: &Router, record: Value) {
    let object_id = record["objectID"].as_str().unwrap().to_string();
    let (status, body) = call(
        app,
        Method::PUT,
        &format!("/1/indexes/{INDEX}/{object_id}"),
        Some(record),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "write of {object_id}: {body}");
    wait_published(app, &body["taskID"]).await;
}

async fn search(app: &Router, params: Value) -> Value {
    let (status, body) = call(
        app,
        Method::POST,
        &format!("/1/indexes/{INDEX}/query"),
        Some(params),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The facet values `brand` answers for the whole index.
async fn brand_facet_values(app: &Router) -> Vec<String> {
    let body = search(
        app,
        json!({"query": "", "facets": ["brand"], "maxValuesPerFacet": 100}),
    )
    .await;
    let mut values: Vec<String> = body["facets"]["brand"]
        .as_object()
        .map(|values| values.keys().cloned().collect())
        .unwrap_or_default();
    values.sort();
    values
}

/// The values and counts `facet` answers for a search with `params`.
async fn facet_counts(app: &Router, facet: &str, mut params: Value) -> Vec<(String, u64)> {
    params["facets"] = json!([facet]);
    params["maxValuesPerFacet"] = json!(100);
    let body = search(app, params).await;
    let mut counts: Vec<(String, u64)> = body["facets"][facet]
        .as_object()
        .map(|values| {
            values
                .iter()
                .map(|(value, count)| (value.clone(), count.as_u64().unwrap()))
                .collect()
        })
        .unwrap_or_default();
    counts.sort();
    counts
}

async fn hit_ids(app: &Router, params: Value) -> Vec<String> {
    let body = search(app, params).await;
    let mut ids: Vec<String> = body["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["objectID"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

/// The two values from the field reproduction: over 1,000 bytes with byte
/// 1000 inside a character. Each write answers and publishes, the next
/// ordinary write to the index still publishes, and since neither value has
/// more than 1,000 characters the facet list returns it whole.
#[tokio::test]
async fn reproduction_values_publish_and_leave_the_index_writable() {
    for (label, value) in [
        ("e_acute", "a".to_string() + &e_acute(600)),
        ("emoji", "a".to_string() + &emoji(400)),
    ] {
        assert!(value.len() > 1000 && !value.is_char_boundary(1000));
        let tmp = TempDir::new().unwrap();
        let app = build_test_router(&tmp, None);
        declare_brand_facet(&app).await;

        save_and_publish(&app, label, &value).await;
        save_and_publish(&app, "ordinary_after", "Plain").await;

        let mut expected = vec![value.clone(), "Plain".to_string()];
        expected.sort();
        assert_eq!(brand_facet_values(&app).await, expected, "{label}");
    }
}

/// Values of more than 1,000 characters come back as exactly their first
/// 1,000 characters; values of 1,000 characters or fewer come back whole even
/// when they are far over 1,000 bytes.
#[tokio::test]
async fn facet_values_are_cut_to_1000_characters_and_never_inside_one() {
    let tmp = TempDir::new().unwrap();
    let app = build_test_router(&tmp, None);
    declare_brand_facet(&app).await;

    let cases = [
        ("ascii_1001", "b".repeat(1001), "b".repeat(1000)),
        ("e_acute_1000", e_acute(1000), e_acute(1000)),
        (
            "o_umlaut_1001",
            "\u{f6}".repeat(1001),
            "\u{f6}".repeat(1000),
        ),
        ("e_acute_600", e_acute(600), e_acute(600)),
        (
            "emoji_1200",
            "a".to_string() + &emoji(1200),
            "a".to_string() + &emoji(999),
        ),
    ];
    for (object_id, value, _) in &cases {
        save_and_publish(&app, object_id, value).await;
    }

    let mut expected: Vec<String> = cases.iter().map(|(_, _, cut)| cut.clone()).collect();
    expected.sort();
    let values = brand_facet_values(&app).await;
    assert_eq!(
        values.iter().map(|v| chars(v)).collect::<Vec<_>>(),
        expected.iter().map(|v| chars(v)).collect::<Vec<_>>()
    );
    assert_eq!(values, expected);
}

/// Strings inside a faceted array take the same cut: the record publishes, the
/// index stays writable, and each string is listed by at most its first 1,000
/// characters.
#[tokio::test]
async fn faceted_array_strings_are_cut_to_1000_characters() {
    let tmp = TempDir::new().unwrap();
    let app = build_test_router(&tmp, None);
    declare_brand_facet(&app).await;

    let short_multibyte = "a".to_string() + &e_acute(600);
    let long_multibyte = "c".to_string() + &emoji(1200);
    save_value_and_publish(
        &app,
        "array",
        json!(["Arr", short_multibyte, long_multibyte]),
    )
    .await;
    save_and_publish(&app, "ordinary_after", "Plain").await;

    let mut expected = vec![
        "Arr".to_string(),
        short_multibyte,
        "c".to_string() + &emoji(999),
        "Plain".to_string(),
    ];
    expected.sort();
    assert_eq!(brand_facet_values(&app).await, expected);
    assert_eq!(
        hit_ids(
            &app,
            json!({"query": "", "facetFilters": [format!("brand:c{}", emoji(999))]})
        )
        .await,
        vec!["array"]
    );
}

/// A refinement sends back the value the facet list showed, which is the cut
/// value; `filters` and `facetFilters` must find the record by it, and by the
/// full original value too.
#[tokio::test]
async fn filters_match_a_long_value_by_its_cut_and_by_its_full_text() {
    let tmp = TempDir::new().unwrap();
    let app = build_test_router(&tmp, None);
    declare_brand_facet(&app).await;

    let long = "a".to_string() + &e_acute(1200);
    save_and_publish(&app, "long", &long).await;
    save_and_publish(&app, "other", "Plain").await;
    let cut = brand_facet_values(&app)
        .await
        .into_iter()
        .find(|value| value != "Plain")
        .expect("long value is listed");
    assert_eq!(cut, "a".to_string() + &e_acute(999));

    for (label, value) in [("cut", &cut), ("full", &long)] {
        assert_eq!(
            hit_ids(
                &app,
                json!({"query": "", "filters": format!("brand:\"{value}\"")})
            )
            .await,
            vec!["long"],
            "filters by the {label} value"
        );
        assert_eq!(
            hit_ids(
                &app,
                json!({"query": "", "facetFilters": [format!("brand:{value}")]})
            )
            .await,
            vec!["long"],
            "facetFilters by the {label} value"
        );
        assert_eq!(
            hit_ids(
                &app,
                json!({"query": "", "facetFilters": [format!("-brand:{value}")]})
            )
            .await,
            vec!["other"],
            "negated facetFilters by the {label} value"
        );
    }
}

/// Two records whose values share their first 1,000 characters are counted,
/// filtered and found by facet-value search as one facet value. Filtering by
/// either full value, or by the cut, returns both; negation excludes both.
#[tokio::test]
async fn values_sharing_their_first_1000_characters_share_one_facet_value() {
    let tmp = TempDir::new().unwrap();
    let app = build_test_router(&tmp, None);
    put_settings(
        &app,
        json!({"attributesForFaceting": ["searchable(brand)"]}),
    )
    .await;

    let shared = "a".to_string() + &e_acute(999);
    let one = shared.clone() + "one";
    let two = shared.clone() + "two";
    save_and_publish(&app, "one", &one).await;
    save_and_publish(&app, "two", &two).await;
    save_and_publish(&app, "other", "Plain").await;

    assert_eq!(
        facet_counts(&app, "brand", json!({"query": ""})).await,
        vec![("Plain".to_string(), 1), (shared.clone(), 2)]
    );

    for (label, value) in [("cut", &shared), ("first", &one), ("second", &two)] {
        for (kind, params, expected) in [
            (
                "filters",
                json!({"query": "", "filters": format!("brand:\"{value}\"")}),
                vec!["one", "two"],
            ),
            (
                "negated filters",
                json!({"query": "", "filters": format!("NOT brand:\"{value}\"")}),
                vec!["other"],
            ),
            (
                "facetFilters",
                json!({"query": "", "facetFilters": [format!("brand:{value}")]}),
                vec!["one", "two"],
            ),
            (
                "negated facetFilters",
                json!({"query": "", "facetFilters": [format!("-brand:{value}")]}),
                vec!["other"],
            ),
        ] {
            assert_eq!(
                hit_ids(&app, params).await,
                expected,
                "{kind} by the {label} value"
            );
        }

        let (status, body) = call(
            &app,
            Method::POST,
            &format!("/1/indexes/{INDEX}/facets/brand/query"),
            Some(json!({"facetQuery": "", "filters": format!("brand:\"{value}\"")})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let hits: Vec<(String, u64)> = body["facetHits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| {
                (
                    hit["value"].as_str().unwrap().to_string(),
                    hit["count"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            hits,
            vec![(shared.clone(), 2)],
            "facet-value search filtered by the {label} value"
        );
    }

    let (status, body) = call(
        &app,
        Method::POST,
        &format!("/1/indexes/{INDEX}/facets/brand/query"),
        Some(json!({"facetQuery": "a\u{e9}\u{e9}"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let hits = body["facetHits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{body}");
    assert_eq!(hits[0]["value"], json!(shared));
    assert_eq!(hits[0]["count"], json!(2));
}

/// A hierarchical facet level is cut like any other string facet value, so
/// the facet list, `filters`, `facetFilters` and their negations agree: a
/// record whose level is exactly 1,000 characters and one whose level is those
/// characters plus a tail share one facet value.
#[tokio::test]
async fn hierarchical_levels_are_cut_like_plain_facet_values() {
    let tmp = TempDir::new().unwrap();
    let app = build_test_router(&tmp, None);
    put_settings(&app, json!({"attributesForFaceting": ["categories.lvl0"]})).await;

    let exact = "h".to_string() + &e_acute(999);
    assert_eq!(chars(&exact), 1000);
    let longer = exact.clone() + "tail";
    for (object_id, level) in [("a", &exact), ("b", &longer)] {
        save_record_and_publish(
            &app,
            json!({"objectID": object_id, "categories": {"lvl0": level}}),
        )
        .await;
    }
    save_record_and_publish(
        &app,
        json!({"objectID": "other", "categories": {"lvl0": "Plain"}}),
    )
    .await;

    for (label, value) in [("exact", &exact), ("longer", &longer)] {
        assert_eq!(
            hit_ids(
                &app,
                json!({"query": "", "filters": format!("categories.lvl0:\"{value}\"")})
            )
            .await,
            vec!["a", "b"],
            "filters by the {label} value"
        );
        assert_eq!(
            hit_ids(
                &app,
                json!({"query": "", "filters": format!("NOT categories.lvl0:\"{value}\"")})
            )
            .await,
            vec!["other"],
            "negated filters by the {label} value"
        );
        assert_eq!(
            hit_ids(
                &app,
                json!({"query": "", "facetFilters": [format!("categories.lvl0:{value}")]})
            )
            .await,
            vec!["a", "b"],
            "facetFilters by the {label} value"
        );
        assert_eq!(
            hit_ids(
                &app,
                json!({"query": "", "facetFilters": [format!("-categories.lvl0:{value}")]})
            )
            .await,
            vec!["other"],
            "negated facetFilters by the {label} value"
        );
    }
    assert_eq!(
        facet_counts(&app, "categories.lvl0", json!({"query": ""})).await,
        vec![("Plain".to_string(), 1), (exact.clone(), 2)]
    );
}

/// `facetingAfterDistinct` recounts facets from the returned records; it must
/// count them under the same cut value as the facet list without it.
#[tokio::test]
async fn faceting_after_distinct_counts_long_values_by_their_cut() {
    let tmp = TempDir::new().unwrap();
    let app = build_test_router(&tmp, None);
    put_settings(
        &app,
        json!({
            "attributesForFaceting": ["brand"],
            "attributeForDistinct": "group",
            "distinct": 1
        }),
    )
    .await;

    let shared = "a".to_string() + &e_acute(999);
    for (object_id, group) in [("one", "g1"), ("two", "g2")] {
        save_record_and_publish(
            &app,
            json!({"objectID": object_id, "brand": shared.clone() + object_id, "group": group}),
        )
        .await;
    }

    for faceting_after_distinct in [false, true] {
        assert_eq!(
            facet_counts(
                &app,
                "brand",
                json!({"query": "", "facetingAfterDistinct": faceting_after_distinct})
            )
            .await,
            vec![(shared.clone(), 2)],
            "facetingAfterDistinct: {faceting_after_distinct}"
        );
    }
}

/// `facetingAfterDistinct` counts a record once per facet value, as the facet
/// list without it does, even when the record's array holds two values with
/// the same cut, or the same value twice.
#[tokio::test]
async fn faceting_after_distinct_counts_a_record_once_per_value() {
    let tmp = TempDir::new().unwrap();
    let app = build_test_router(&tmp, None);
    put_settings(
        &app,
        json!({
            "attributesForFaceting": ["brand"],
            "attributeForDistinct": "group",
            "distinct": 1
        }),
    )
    .await;

    let shared = "a".to_string() + &e_acute(999);
    save_record_and_publish(
        &app,
        json!({
            "objectID": "long",
            "group": "g1",
            "brand": [shared.clone() + "one", shared.clone() + "two"]
        }),
    )
    .await;
    save_record_and_publish(
        &app,
        json!({"objectID": "twice", "group": "g2", "brand": ["x", "x"]}),
    )
    .await;

    for faceting_after_distinct in [false, true] {
        assert_eq!(
            facet_counts(
                &app,
                "brand",
                json!({"query": "", "facetingAfterDistinct": faceting_after_distinct})
            )
            .await,
            vec![(shared.clone(), 1), ("x".to_string(), 1)],
            "facetingAfterDistinct: {faceting_after_distinct}"
        );
    }
}
