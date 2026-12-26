//! Real records and an integer-scaled loop oracle; no compiler helpers in expectations.
use super::restriction_forms::published;
use super::*;
use axum::{body::Body, http::Request};
use tower::ServiceExt;

#[derive(Clone)]
struct Record {
    json: Value,
    quarters: Vec<i128>,
}
struct Case {
    body: Value,
    expected: Vec<String>,
}

fn records(kind: usize) -> Vec<Record> {
    let numbers: Vec<Value> = match kind {
        0 => vec![
            json!(-3),
            json!(-4503599627370496i64),
            json!(-4503599627370495i64),
            json!(-1),
            json!(0),
            json!(1),
            json!(2),
            json!(3),
            json!(i64::MIN),
            json!(i64::MAX),
            json!(1000000000000000100i64),
            json!(1000000000000000128i64),
            json!(9007199254740993i64),
            json!(9007199254740992i64),
            json!(9007199254740994i64),
            json!(4503599627370495i64),
            json!(4503599627370496i64),
        ],
        1 => vec![
            json!(0),
            json!(1),
            json!(2),
            json!(3),
            json!(i64::MAX),
            json!(1000000000000000100i64),
            json!(1000000000000000128i64),
            json!(9007199254740993i64),
            json!(9007199254740992i64),
            json!(9007199254740994i64),
            json!(4503599627370495i64),
            json!(4503599627370496i64),
        ],
        2 => vec![
            json!(-1.5),
            json!(-0.25),
            json!(0.25),
            json!(1.5),
            json!(2.5),
            json!(9007199254740992.0),
            json!(9007199254740994.0),
        ],
        _ => vec![
            json!(-1),
            json!(0),
            json!(1),
            json!(2),
            json!(2.5),
            json!(9007199254740992i64),
            json!(9007199254740994.0),
        ],
    };
    let mut result: Vec<_> = numbers
        .into_iter()
        .enumerate()
        .map(|(id, number)| {
            let scaled = number
                .as_i64()
                .map(|n| n as i128 * 4)
                .unwrap_or_else(|| (number.as_f64().unwrap() * 4.0) as i128);
            Record {
                json: json!({"objectID":format!("p{id:02}"),"n":number,"kind":format!("p{id:02}")}),
                quarters: vec![scaled],
            }
        })
        .collect();
    result.push(Record {
        json: json!({"objectID":"split","n":if kind==2 {json!([0.0,10.0])} else {json!([0,10])},"kind":"split"}),
        quarters: vec![0, 40],
    });
    result.push(Record {
        json: json!({"objectID":"missing","kind":"missing"}),
        quarters: vec![],
    });
    result
}

fn expected(records: &[Record], predicate: impl Fn(&[i128]) -> bool) -> Vec<String> {
    let mut ids: Vec<_> = records
        .iter()
        .filter(|record| predicate(&record.quarters))
        .map(|record| record.json["objectID"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    ids
}
fn quarter_text(value: i128) -> String {
    let magnitude = value.unsigned_abs();
    format!(
        "{}{}.{:02}",
        if value < 0 { "-" } else { "" },
        magnitude / 4,
        (magnitude % 4) * 25
    )
}
fn interval(records: &[Record], lo: i128, hi: i128, text: String) -> Case {
    Case {
        body: json!({"numericFilters":[text]}),
        expected: expected(records, |values| {
            values.iter().any(|v| lo <= *v && *v <= hi)
        }),
    }
}
fn cases(records: &[Record], kind: usize) -> Vec<Case> {
    let mut rows = vec![
        interval(
            records,
            36_028_797_018_963_972,
            36_028_797_018_963_972,
            "n:9007199254740993 TO 9007199254740993".into(),
        ),
        interval(records, 6, 10, "n:1.5 TO 2.5".into()),
        interval(records, -8, -4, "n:-2 TO -1".into()),
    ];
    if kind < 2 {
        rows.extend(decimal_cases(records));
    }
    // 64 generated intervals per column class, including empty/reversed ones.
    for lo in -4..4 {
        for width in -2..6 {
            let hi = lo + width;
            rows.push(interval(
                records,
                lo,
                hi,
                format!("n:{} TO {}", quarter_text(lo), quarter_text(hi)),
            ));
        }
    }
    for bound in [
        i64::MIN as i128,
        -1,
        0,
        3,
        9007199254740993,
        1000000000000000100,
        i64::MAX as i128,
        u64::MAX as i128,
    ] {
        rows.push(interval(
            records,
            bound * 4,
            bound * 4,
            format!("n:{bound} TO {bound}"),
        ));
    }
    for (text, threshold) in [
        ("1.5", 6),
        ("-0.5", -2),
        ("9007199254740993", 36_028_797_018_963_972),
    ] {
        for op in ["=", "!=", ">", ">=", "<", "<="] {
            let ids = expected(records, |values| {
                let equal = values.contains(&threshold);
                match op {
                    "=" => equal,
                    "!=" => !equal,
                    ">" => values.iter().any(|v| *v > threshold),
                    ">=" => values.iter().any(|v| *v >= threshold),
                    "<" => values.iter().any(|v| *v < threshold),
                    _ => values.iter().any(|v| *v <= threshold),
                }
            });
            rows.push(Case {
                body: json!({"filters":format!("n{op}{text}")}),
                expected: ids,
            });
        }
    }
    rows.push(Case {
        body: json!({"filters":"NOT n:1.5 TO 2.5"}),
        expected: expected(records, |v| !v.iter().any(|n| 6 <= *n && *n <= 10)),
    });
    rows.push(Case {
        body: json!({"numericFilters":["n:0 TO 1","n:9 TO 10"]}),
        expected: expected(records, |v| {
            v.iter().any(|n| 0 <= *n && *n <= 4) && v.iter().any(|n| 36 <= *n && *n <= 40)
        }),
    });
    rows.push(Case {
        body: json!({"filters":"n:1.5 TO 2.5"}),
        expected: expected(records, |v| v.iter().any(|n| 6 <= *n && *n <= 10)),
    });
    rows
}
fn decimal_cases(records: &[Record]) -> Vec<Case> {
    // Floors/ceilings in quarter units, from the written digits, not f64.
    let mut cases = Vec::new();
    for (text, floor, ceil) in [
        (
            "9007199254740993.0",
            36028797018963972i128,
            36028797018963972,
        ),
        ("9007199254740993e0", 36028797018963972, 36028797018963972),
        ("4503599627370495.9", 18014398509481983, 18014398509481984),
        (
            "-4503599627370495.5",
            -18014398509481982,
            -18014398509481982,
        ),
        ("0.1e1", 4, 4),
        ("1e-400", 0, 1),
        ("1e300", i128::MAX, i128::MAX),
        (
            "18446744073709551615.0",
            73786976294838206460,
            73786976294838206460,
        ),
        ("1e999999999", i128::MAX, i128::MAX),
    ] {
        cases.push(Case {
            body: json!({"numericFilters":[format!("n:{text} TO {text}")]}),
            expected: expected(records, |values| {
                values.iter().any(|n| ceil <= *n && *n <= floor)
            }),
        });
        cases.push(Case {
            body: json!({"numericFilters":[format!("n:{text} TO 18446744073709551615")]}),
            expected: expected(records, |values| values.iter().any(|n| *n >= ceil)),
        });
        cases.push(Case {
            body: json!({"numericFilters":[format!("n:-9223372036854775808 TO {text}")]}),
            expected: expected(records, |values| values.iter().any(|n| *n <= floor)),
        });
        cases.push(Case {
            body: json!({"filters":format!("n>{text}")}),
            expected: expected(records, |values| values.iter().any(|n| *n > floor)),
        });
    }
    cases
}

async fn seed(state: &Arc<AppState>, records: &[Record]) {
    let documents = records
        .iter()
        .map(|r| Document::from_json(&r.json).unwrap())
        .collect();
    let task = state
        .manager
        .add_documents_durable(INDEX, documents)
        .await
        .unwrap();
    published(state, &task.id).await;
}

fn verify_facet_ids(response: &Value, case: &Case, label: &str) {
    let mut actual: Vec<_> = response["facetHits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["value"].as_str().unwrap().to_owned())
        .collect();
    actual.sort();
    assert_eq!(actual, case.expected, "{label} {}", case.body);
}

async fn verify_reads(app: &Router, case: &Case) {
    let mut request = case.body.clone();
    request["facets"] = json!(["kind"]);
    let response = send_json_request(app, Method::POST, "/1/indexes/exact/query", request).await;
    let status = response.status();
    let response = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{}: {response}", case.body);
    let mut actual = ids(&response);
    actual.sort();
    assert_eq!(actual, case.expected, "search {}", case.body);
    let mut facets: Vec<_> = response["facets"]["kind"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.keys().cloned())
        .collect();
    facets.sort();
    assert_eq!(facets, case.expected, "ordinary facets {}", case.body);
    let mut facet = case.body.clone();
    facet["indexName"] = json!(INDEX);
    facet["type"] = json!("facet");
    facet["maxFacetHits"] = json!(100);
    facet["facet"] = json!("kind");
    let params = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(case.body.as_object().unwrap().iter().map(|(k, v)| {
            (
                k.clone(),
                v.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string()),
            )
        }))
        .finish();
    let response = send_json_request(
        app,
        Method::POST,
        "/1/indexes/exact/queries",
        json!({"requests":[{"indexName":INDEX,"params":params},facet]}),
    )
    .await;
    let status = response.status();
    let response = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "multi {}: {response}", case.body);
    let mut actual = ids(&response["results"][0]);
    actual.sort();
    assert_eq!(actual, case.expected, "multi {}", case.body);
    verify_facet_ids(&response["results"][1], case, "multi-facet");
    let mut facet_request = case.body.clone();
    facet_request["maxFacetHits"] = json!(100);
    let response = send_json_request(
        app,
        Method::POST,
        "/1/indexes/exact/facets/kind/query",
        facet_request,
    )
    .await;
    let status = response.status();
    let response = body_json(response).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "direct facet {}: {response}",
        case.body
    );
    verify_facet_ids(&response, case, "direct facet");
    let mut body = case.body.clone();
    body["hitsPerPage"] = json!(2);
    let (seen, _) = browse_all(app, body).await;
    let mut actual: Vec<_> = seen.into_keys().collect();
    actual.sort();
    assert_eq!(actual, case.expected, "browse {}", case.body);
}
async fn verify_delete(state: &Arc<AppState>, app: &Router, records: &[Record], case: &Case) {
    let before = state.manager.get_oplog(INDEX).unwrap().current_seq();
    let response = send_json_request(
        app,
        Method::POST,
        "/1/indexes/exact/deleteByQuery",
        case.body.clone(),
    )
    .await;
    let status = response.status();
    let response = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{}: {response}", case.body);
    published(state, &response["taskID"].as_i64().unwrap().to_string()).await;
    let left = expected(records, |_| true)
        .into_iter()
        .filter(|id| state.manager.get_document(INDEX, id).unwrap().is_some())
        .collect::<Vec<_>>();
    let expected_left = expected(records, |_| true)
        .into_iter()
        .filter(|id| !case.expected.contains(id))
        .collect::<Vec<_>>();
    assert_eq!(left, expected_left, "delete {}", case.body);
    if state.manager.ha_log().is_some() {
        let mut logged: Vec<_> = state
            .manager
            .get_oplog(INDEX)
            .unwrap()
            .read_committed_since(before)
            .unwrap()
            .ops
            .into_iter()
            .filter(|op| op.op_type == "delete")
            .map(|op| op.payload["objectID"].as_str().unwrap().to_owned())
            .collect();
        logged.sort();
        assert_eq!(logged, case.expected, "HA effects {}", case.body);
    }
}

fn verify_column_type(state: &Arc<AppState>, kind: usize) {
    use tantivy::columnar::ColumnType;

    // Public record ingestion stores even nonnegative integers as I64.
    // The core fixtures use u64::MAX to force a native U64 column instead.
    let expected = if kind < 2 {
        ColumnType::I64
    } else {
        ColumnType::F64
    };
    let index = state.manager.get_or_load(INDEX).unwrap();
    let searcher = index.reader().searcher();
    assert!(!searcher.segment_readers().is_empty());
    for segment in searcher.segment_readers() {
        let (_, actual) = segment
            .fast_fields()
            .u64_lenient_for_type(
                Some(&[ColumnType::I64, ColumnType::U64, ColumnType::F64]),
                "_json_filter.n",
            )
            .unwrap()
            .unwrap();
        assert_eq!(actual, expected, "fixture kind {kind} physical column");
    }
}

pub(super) async fn exercise(state: &Arc<AppState>, kind: usize, shard: Option<usize>) {
    let settings = flapjack::index::settings::IndexSettings {
        attributes_for_faceting: vec!["searchable(kind)".into()],
        ..Default::default()
    };
    settings
        .save(state.manager.base_path.join(INDEX).join("settings.json"))
        .unwrap();
    state.manager.invalidate_settings_cache(INDEX);
    let records = records(kind);
    let app = app(state);
    for (number, case) in cases(&records, kind).iter().enumerate() {
        // Every shard carries the precision regression as well as its controls.
        if number != 0 && shard.is_some_and(|shard| number % 4 != shard) {
            continue;
        }
        seed(state, &records).await;
        if number == 0 {
            verify_column_type(state, kind);
        }
        verify_reads(&app, case).await;
        verify_delete(state, &app, &records, case).await;
    }
    if shard.is_none() {
        rule_and_keys(state, &app, &records).await;
    }
}

async fn rule_and_keys(state: &Arc<AppState>, app: &Router, records: &[Record]) {
    seed(state, records).await;
    for (text, lo, hi) in [
        ("n:1.5 TO 2.5", 6, 10),
        (
            "n:1000000000000000100 TO 1000000000000000100",
            4_000_000_000_000_000_400,
            4_000_000_000_000_000_400,
        ),
    ] {
        let expected = expected(records, |v| v.iter().any(|n| lo <= *n && *n <= hi));
        std::fs::write(state.manager.base_path.join(INDEX).join("rules.json"),json!([{"objectID":"precision","conditions":[{"context":"precision"}],"consequence":{"params":{"numericFilters":[text]}}}]).to_string()).unwrap();
        state.manager.invalidate_rules_cache(INDEX);
        for restriction in [0, 1, 2] {
            let body = if restriction == 0 {
                json!({"ruleContexts":["precision"]})
            } else {
                json!({})
            };
            let mut request = Request::builder()
                .method(Method::POST)
                .uri("/1/indexes/exact/query")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let params = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("numericFilters", &json!([text]).to_string())
                .finish();
            if restriction == 1 {
                request
                    .extensions_mut()
                    .insert(crate::auth::SecuredKeyRestrictions::from_params(&params).unwrap());
            }
            if restriction == 2 {
                request.extensions_mut().insert(serde_json::from_value::<crate::auth::ApiKey>(json!({"hash":"fixture","salt":"fixture","createdAt":0,"acl":["search"],"queryParameters":params})).unwrap());
            }
            let response = app.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let response = body_json(response).await;
            assert_eq!(status, StatusCode::OK, "rule/key {restriction}: {response}");
            let mut actual = ids(&response);
            actual.sort();
            assert_eq!(actual, expected, "rule/key {restriction}: {text}");
        }
    }
}

async fn direct(kind: usize) {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    state.manager.create_tenant(INDEX).unwrap();
    exercise(&state, kind, None).await;
}
#[tokio::test]
async fn signed_numeric_precision_search_browse_delete_oracle() {
    direct(0).await;
}
#[tokio::test]
async fn nonnegative_integer_numeric_precision_search_browse_delete_oracle() {
    direct(1).await;
}
#[tokio::test]
async fn decimal_numeric_precision_search_browse_delete_oracle() {
    direct(2).await;
}
#[tokio::test]
async fn mixed_numeric_precision_search_browse_delete_oracle() {
    direct(3).await;
}
