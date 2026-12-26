//! `attributesForFaceting` modifiers `filterOnly`, `searchable` and `afterDistinct`
//! in any nesting, as a stock Algolia client declares them (reproduced on 1.0.31).
use super::*;

async fn filter_contract_records(params: Vec<Value>, rows: Vec<Value>) -> (TempDir, Router) {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    state.manager.create_tenant("forms").unwrap();
    let mut settings = settings_with(&["brand", "note", "tenant", "price", "searchable(label)"]);
    settings.custom_ranking = Some(vec!["asc(price)".into()]);
    save_index_settings(&state, "forms", &settings);
    let rules: Vec<_> = params
        .into_iter()
        .enumerate()
        .map(|(i, params)| {
            json!({
                "objectID":format!("forms-{i}"), "conditions":[{"context":format!("forms-{i}")}],
                "consequence":{"params":params}
            })
        })
        .collect();
    save_rules_json(&state, "forms", &json!(rules));
    add(&state, "forms", 1, rows).await;
    (tmp, router(state))
}

async fn filter_contract_index(params: Vec<Value>) -> (TempDir, Router) {
    filter_contract_records(params, vec![
            json!({"label":"1", "price":-2.5,"brand":"Nike","note":"ACME, Inc","_tags":["red","sale"]}),
            json!({"label":"2", "price":1.0,"brand":"Adidas","note":"O'Reilly","_tags":["blue","sale"]}),
            json!({"label":"3", "price":5.0,"brand":"-Nike","note":"ACME (US)","_tags":["-red","red,blue","O'Reilly","123","true"]}),
            json!({"label":"4", "price":9.0,"brand":"Nike","_tags":["red"]}),
        ]).await
}

async fn filter_contract_response(
    app: &Router,
    mode: &str,
    params: Value,
    case_index: usize,
) -> (StatusCode, Value) {
    let encoded = || {
        url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(params.as_object().unwrap().iter().map(|(k, v)| {
                (
                    k.clone(),
                    v.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string()),
                )
            }))
            .finish()
    };
    let (uri, body) = match mode {
        "raw-params" => ("/1/indexes/forms/query", json!({"params":encoded()})),
        "multi" => (
            "/1/indexes/*/queries",
            json!({"requests":[{"indexName":"forms", "params":encoded()}]}),
        ),
        "multi-facet" => (
            "/1/indexes/*/queries",
            json!({"requests":[{"indexName":"forms", "type":"facet", "facet":"label", "params":encoded()}]}),
        ),
        "facet" => ("/1/indexes/forms/facets/label/query", params),
        "rule" => (
            "/1/indexes/forms/query",
            json!({"ruleContexts":[format!("forms-{case_index}")]}),
        ),
        _ => ("/1/indexes/forms/query", params),
    };
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let mut body = body_json(response).await;
    if mode.starts_with("multi") && status == StatusCode::OK {
        body = body["results"][0].clone();
    }
    (status, body)
}

#[tokio::test]
async fn documented_filter_forms_match_ids() {
    let mut failures = Vec::new();
    let cases: Vec<(Value, Vec<String>)> = serde_json::from_str(
        r#"[
        [{"numericFilters":"price:1 TO 5"},["2","3"]],
        [{"numericFilters":"price:1 to 5"},["2","3"]],
        [{"numericFilters":"(price < 0,price >= 5),price <= 5"},["1","3"]],
        [{"numericFilters":"price = 1"},["2"]],
        [{"numericFilters":"price != 1"},["1","3","4"]],
        [{"numericFilters":"price < 1"},["1"]],
        [{"numericFilters":"price <= 1"},["1","2"]],
        [{"numericFilters":"price > 1"},["3","4"]],
        [{"numericFilters":"price >= 5"},["3","4"]],
        [{"facetFilters":"-brand:Nike"},["2","3"]],
        [{"facetFilters":"brand:--Nike"},["1","2","4"]],
        [{"facetFilters":"brand:-\\-Nike"},["1","2","4"]],
        [{"facetFilters":"note:O'Reilly"},["2"]],
        [{"facetFilters":"note:ACME (US)"},["3"]],
        [{"facetFilters":["note:ACME, Inc"]},["1"]],
        [{"facetFilters":"note:'ACME, Inc'"},["1"]],
        [{"facetFilters":[[],"brand:Adidas"]},["2"]],
        [{"tagFilters":"sale"},["1","2"]],
        [{"tagFilters":"--red"},["1","2","4"]],
        [{"tagFilters":"123"},["3"]],
        [{"tagFilters":"true"},["3"]],
        [{"facetFilters":"price:\\-2.5"},["1"]],
        [{"facetFilters":"price:1"},["2"]],
        [{"tagFilters":[["red","blue"]]},["1","2","4"]],
        [{"tagFilters":["red,blue"]},["3"]],
        [{"tagFilters":"O'Reilly"},["3"]],
        [{"numericFilters":[" price : -2.5 TO 1 "]},["1","2"]],
        [{"numericFilters":["price:-2.5 TO 1"]},["1","2"]],
        [{"numericFilters":["price:1 TO 5.5"]},["2","3"]],
        [{"numericFilters":["price:-2 TO 5.5"]},["2","3"]],
        [{"filters":"price:-2.5 TO 1"},["1","2"]],
        [{"filters":"price:1 TO 5.5"},["2","3"]],
        [{"filters":"note:\"ACME (US)\""},["3"]],
        [{"filters":"note:\"ACME, Inc\""},["1"]],
        [{"filters":"brand:Adidas AND price >= 1"},["2"]],
        [{"filters":"brand:Adidas OR price >= 9"},["2","4"]],
        [{"filters":"(brand:Adidas OR brand:Nike) AND price <= 5"},["1","2"]],
        [{"filters":"NOT (brand:Nike) AND price >= 1"},["2","3"]],
        [{"facetFilters":"[\"note:ACME (US)\"]"},["3"]],
        [{"tagFilters":"[\"sale\",[\"red\",\"blue\"]]"},["1","2"]],
        [{"numericFilters":"price >= -2.5,price < 5"},["1","2"]],
        [{"numericFilters":"[\"price > 1\",[\"price = 5\",\"price=9\"]]"},["3","4"]],
        [{"numericFilters":[["price <= -2.5","price!=9"],"price > 0"]},["2","3"]],
        [{"numericFilters":"price:5 TO 1"},[]],
        [{"numericFilters":" price : -2.5 TO -2.5 "},["1"]],
        [{"facetFilters":" brand : Adidas "},[]],
        [{"facetFilters":" brand :Adidas"},["2"]],
        [{"tagFilters":" sale , -red "},["2"]],
        [{"numericFilters":[],"facetFilters":"[]","tagFilters":"","optionalFilters":[]},["1","2","3","4"]],
        [{"facetFilters":"brand:-Nike"},["2","3"]],
        [{"facetFilters":"brand:\\-Nike"},["3"]],
        [{"facetFilters":"(brand:Adidas,brand:\\-Nike),brand:-Nike"},["2","3"]],
        [{"facetFilters":[["brand:Nike","brand:Adidas"]]},["1","2","4"]],
        [{"facetFilters":"[\"brand:Adidas\"]"},["2"]],
        [{"tagFilters":"sale,-red"},["2"]],
        [{"tagFilters":[["blue","\\-red"]]},["2","3"]],
        [{"tagFilters":"sale,(red,blue)"},["1","2"]],
        [{"tagFilters":"[\"sale\",\"-red\"]"},["2"]]
    ]"#,
    )
    .unwrap();
    let (_tmp, app) =
        filter_contract_index(cases.iter().map(|(params, _)| params.clone()).collect()).await;
    for (case_index, (params, expected)) in cases.into_iter().enumerate() {
        for mode in [
            "single",
            "raw-params",
            "multi",
            "facet",
            "multi-facet",
            "rule",
        ] {
            let (status, body) =
                filter_contract_response(&app, mode, params.clone(), case_index).await;
            let key = if mode.contains("facet") {
                "facetHits"
            } else {
                "hits"
            };
            let id = if mode.contains("facet") {
                "value"
            } else {
                "objectID"
            };
            let mut ids: Vec<_> = body[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v[id].as_str())
                .collect();
            ids.sort();
            if status != StatusCode::OK || ids != expected {
                failures.push(format!(
                    "{mode} {params}: expected {expected:?}, got {status} IDs {ids:?}, message {}",
                    body["message"]
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "wrong matching IDs:\n{}",
        failures.join("\n")
    );
}

#[tokio::test]
async fn optional_filter_forms_rank_ids() {
    let mut failures = Vec::new();
    let cases: Vec<(Value, Vec<String>)> = serde_json::from_str(
        r#"[
        ["brand:-Nike",["2","3","1","4"]],
        ["brand:--Nike",["1","2","4","3"]],
        ["brand:-\\-Nike",["1","2","4","3"]],
        ["-brand:Nike",["2","3","1","4"]],
        ["brand:Nike",["1","4","2","3"]],
        [[],["1","2","3","4"]],
        ["brand:Nike<score=0>",["1","2","3","4"]],
        ["brand:Nike<score=65535>",["1","4","2","3"]],
        [["brand:Nike<score=2>","brand:Adidas<score=3>","brand:\\-Nike<score=65535>"],["3","2","1","4"]],
        ["brand:Nike<score=NaN>",["1","4","2","3"]],
        ["brand:Nike<score=inf>",["1","4","2","3"]],
        ["-brand:Nike<score=inf>",["2","3","1","4"]],
        ["brand:Nike<score=-2>",["1","4","2","3"]],
        ["brand:\\-Nike",["3","1","2","4"]],
        [["brand:-Nike<score=2>","brand:Adidas"],["2","3","1","4"]],
        ["[\"brand:\\\\-Nike<score=3>\"]",["3","1","2","4"]],
        ["brand:Adidas,brand:-Nike",["2","3","1","4"]],
        [["note:ACME (US)<score=3>","brand:Adidas<score=2>"],["3","2","1","4"]],
        ["[\"note:ACME (US)<score=3>\",\"brand:Adidas<score=2>\"]",["3","2","1","4"]],
        [[["brand:Adidas","brand:\\-Nike"],"brand:-Nike"],["2","3","1","4"]]
    ]"#,
    )
    .unwrap();
    let (_tmp, app) = filter_contract_index(
        cases
            .iter()
            .map(|(spec, _)| json!({"optionalFilters":spec}))
            .collect(),
    )
    .await;
    for (case_index, (spec, expected)) in cases.into_iter().enumerate() {
        for mode in ["single", "raw-params", "multi", "rule"] {
            let (status, body) =
                filter_contract_response(&app, mode, json!({"optionalFilters":spec}), case_index)
                    .await;
            let ids: Vec<_> = body["hits"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v["objectID"].as_str())
                .collect();
            if status != StatusCode::OK || ids != expected {
                failures.push(format!(
                    "{mode} {spec}: expected {expected:?}; got {status} IDs {ids:?}"
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "wrong ranking IDs:\n{}",
        failures.join("\n")
    );
}

#[tokio::test]
async fn malformed_filter_forms_return_400() {
    let mut failures = Vec::new();
    let cases: Vec<(String, Vec<Value>)> = serde_json::from_str(r#"[
        ["numericFilters",["price","price>1 AND price<5","price:1 TO nope","price>=NaN","=1",["price>0","bad"],[["price>0","bad"]],[[["price>0"]]]]],
        ["facetFilters",["brand",":Nike","brand:",["brand:Nike",7],[["brand:Nike",7]],"brand:Nike,","[broken"]],
        ["tagFilters",[{},["sale",null],[[[]]],"sale,(red,blue","-","sale,,red"]],
        ["optionalFilters",["brand","brand:",[false],["brand:Nike","bad"],[["brand:Nike",false]],[[[]]],"brand:Nike<score=oops>","brand:Nike<score=2>junk","brand:Nike<score=2"]]
    ]"#).unwrap();
    let cases: Vec<Value> = cases
        .into_iter()
        .flat_map(|(key, bad)| bad.into_iter().map(move |spec| json!({key.clone():spec})))
        .collect();
    let (_tmp, app) = filter_contract_index(cases.clone()).await;
    for (case_index, params) in cases.into_iter().enumerate() {
        let key = params.as_object().unwrap().keys().next().unwrap();
        for mode in [
            "single",
            "raw-params",
            "multi",
            "facet",
            "multi-facet",
            "rule",
        ] {
            let (status, body) =
                filter_contract_response(&app, mode, params.clone(), case_index).await;
            if status != StatusCode::BAD_REQUEST
                || !body["message"]
                    .as_str()
                    .is_some_and(|s| s.contains(key.as_str()))
            {
                failures.push(format!("{mode} {params}: expected 400 with parameter message; got {status}, message {}", body["message"]));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "malformed filters accepted:\n{}",
        failures.join("\n")
    );
}

#[tokio::test]
async fn literal_filter_atoms_keep_exact_values_and_key_boundaries() {
    let cases = vec![
        (
            json!({"optionalFilters":["brand : -Nike<score=3> "]}),
            vec!["4", "1", "2", "3"],
        ),
        (
            json!({"optionalFilters":["brand : Nike "]}),
            vec!["1", "2", "3", "4"],
        ),
        (
            json!({"optionalFilters":[" -brand:'Nike"]}),
            vec!["1", "2", "4", "3"],
        ),
        (
            json!({"optionalFilters":[" - brand : Nike <score=3> "]}),
            vec!["1", "3", "4", "2"],
        ),
        (
            json!({"optionalFilters":["brand: -Nike<score=3> "]}),
            vec!["4", "1", "2", "3"],
        ),
        (
            json!({"optionalFilters":[" brand : ' -Nike'<score=3> "]}),
            vec!["4", "1", "2", "3"],
        ),
        (
            json!({"optionalFilters":" brand : ' -Nike'<score=3> "}),
            vec!["4", "1", "2", "3"],
        ),
        (json!({"facetFilters":["brand: Nike "]}), vec!["1"]),
        (json!({"facetFilters":["brand:'Nike"]}), vec!["3"]),
        (json!({"facetFilters":["brand: -Nike"]}), vec!["4"]),
        (json!({"facetFilters":["tenant: -staff"]}), vec!["1", "4"]),
        (json!({"facetFilters":"tenant: -staff"}), vec!["1", "4"]),
        (json!({"tagFilters":" sale "}), vec!["1"]),
        (json!({"tagFilters":[" sale "]}), vec!["1"]),
        (json!({"tagFilters":[" sale"]}), vec!["4"]),
        (json!({"tagFilters":["sale "]}), vec!["4"]),
        (
            json!({"optionalFilters":["brand: Nike "]}),
            vec!["1", "2", "3", "4"],
        ),
        (
            json!({"optionalFilters":["brand:'Nike"]}),
            vec!["3", "1", "2", "4"],
        ),
        (
            json!({"optionalFilters":["brand: -Nike"]}),
            vec!["4", "1", "2", "3"],
        ),
        (json!({"tagFilters":["'90s"]}), vec!["1"]),
        (json!({"tagFilters":[" -staff"]}), vec!["1"]),
        (json!({"tagFilters":"null"}), vec!["1"]),
        (json!({"tagFilters":["\\-staff"]}), vec!["2"]),
    ];
    let rows = vec![
        json!({"label":"1","price":1,"tenant":" -staff","brand":" Nike ","_tags":[" sale ","'90s"," -staff","null"]}),
        json!({"label":"2","price":2,"tenant":"customer","brand":"Nike","_tags":["sale","90s","-staff","123","true"]}),
        json!({"label":"3","price":3,"tenant":"staff","brand":"'Nike","_tags":["staff"]}),
        json!({"label":"4","price":4,"tenant":" -staff","brand":" -Nike","_tags":[" sale","sale "]}),
    ];
    let (_tmp, app) =
        filter_contract_records(cases.iter().map(|(p, _)| p.clone()).collect(), rows).await;
    let mut failures = Vec::new();
    for (case_index, (params, expected)) in cases.into_iter().enumerate() {
        let optional = params.get("optionalFilters").is_some();
        let modes = if optional {
            &["single", "raw-params", "multi", "rule"][..]
        } else {
            &[
                "single",
                "raw-params",
                "multi",
                "facet",
                "multi-facet",
                "rule",
            ][..]
        };
        for mode in modes {
            let (status, body) =
                filter_contract_response(&app, mode, params.clone(), case_index).await;
            let key = if mode.contains("facet") {
                "facetHits"
            } else {
                "hits"
            };
            let id = if mode.contains("facet") {
                "value"
            } else {
                "objectID"
            };
            let mut ids: Vec<_> = body[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|hit| hit[id].as_str())
                .collect();
            if !optional {
                ids.sort();
            }
            if status != StatusCode::OK || ids != expected {
                failures.push(format!(
                    "{mode} {params}: expected {expected:?}, got {status} IDs {ids:?}, message {}",
                    body["message"]
                ));
            }
        }
    }
    literal_key_boundaries(&app, &mut failures).await;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/1/indexes/forms?tagFilters=null&attributesToHighlight=%5B%5D")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = body_json(response).await;
    let ids: Vec<_> = body["hits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|hit| hit["objectID"].as_str())
        .collect();
    if status != StatusCode::OK || ids != vec!["1"] {
        failures.push(format!(
            "GET tagFilters=null: expected [1], got {status} IDs {ids:?}"
        ));
    }
    assert!(
        failures.is_empty(),
        "literal atoms changed records or widened key access:\n{}",
        failures.join("\n")
    );
}

async fn literal_key_boundaries(app: &Router, failures: &mut Vec<String>) {
    for (parameter, atom, array, expected) in [
        ("facetFilters", "tenant: -staff", true, vec!["1", "4"]),
        ("facetFilters", "tenant: -staff", false, vec!["1", "4"]),
        ("tagFilters", "'90s", true, vec!["1"]),
        ("tagFilters", "'90s", false, vec!["1"]),
    ] {
        let value = if array {
            json!([atom]).to_string()
        } else {
            atom.to_string()
        };
        let encoded = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(parameter, &value)
            .finish();
        let api_key:crate::auth::ApiKey=serde_json::from_value(json!({"hash":"fixture","salt":"fixture","createdAt":0,"acl":["search"],"queryParameters":encoded})).unwrap();
        for secured in [false, true] {
            let mut request = Request::builder()
                .method(Method::POST)
                .uri("/1/indexes/forms/query")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"attributesToHighlight":[]}"#))
                .unwrap();
            if secured {
                request
                    .extensions_mut()
                    .insert(crate::auth::SecuredKeyRestrictions::from_params(&encoded).unwrap());
            } else {
                request.extensions_mut().insert(api_key.clone());
            }
            let response = app.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let body = body_json(response).await;
            let ids: Vec<_> = body["hits"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|hit| hit["objectID"].as_str())
                .collect();
            if status != StatusCode::OK || ids != expected {
                failures.push(format!("key secured={secured} {parameter}={atom:?}: expected {expected:?}, got {status} IDs {ids:?}"));
            }
        }
    }
    for (parameter, atom, array) in [
        ("facetFilters", "brand:'Nike", true),
        ("facetFilters", "brand:Nike ", true),
        ("tagFilters", " sale ", true),
        ("tagFilters", " -staff", true),
        ("facetFilters", "brand:'Nike", false),
        ("facetFilters", "brand:Nike ", false),
        ("tagFilters", " sale ", false),
        ("tagFilters", " -staff", false),
    ] {
        let value = if array {
            json!([atom]).to_string()
        } else {
            atom.to_string()
        };
        let encoded = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(parameter, &value)
            .finish();
        let api_key: crate::auth::ApiKey = serde_json::from_value(json!({"hash":"fixture","salt":"fixture","createdAt":0,"acl":["search"],"queryParameters":encoded})).unwrap();
        assert!(
            crate::auth::key_filter(Some(&api_key), None).is_err(),
            "ambiguous {parameter}={atom:?} must not create a wider secured restriction"
        );
        let mut request = Request::builder()
            .method(Method::POST)
            .uri("/1/indexes/forms/query")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"attributesToHighlight":[]}"#))
            .unwrap();
        request.extensions_mut().insert(api_key);
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = body_json(response).await;
        if status != StatusCode::BAD_REQUEST
            || !body["message"]
                .as_str()
                .is_some_and(|s| s.contains(parameter))
        {
            failures.push(format!(
                "ambiguous key {parameter}={atom:?}: expected named 400, got {status} {body}"
            ));
        }
    }
}

fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/1/indexes/:indexName/query", post(search))
        .route("/1/indexes/:indexName", get(search_get))
        .route("/1/indexes/:indexName/queries", post(batch_search))
        .route(
            "/1/indexes/:indexName/settings",
            get(crate::handlers::settings::get_settings),
        )
        .route(
            "/1/indexes/:indexName/facets/:facetName/query",
            post(crate::handlers::facets::search_facet_values),
        )
        .with_state(state)
}

/// Group g1: three Acme records; group g2: one Zen record.
fn brand_records() -> Vec<Value> {
    vec![
        json!({"group": "g1", "brand": "Acme"}),
        json!({"group": "g1", "brand": "Acme"}),
        json!({"group": "g1", "brand": "Acme"}),
        json!({"group": "g2", "brand": "Zen"}),
    ]
}

fn lvl_records() -> Vec<Value> {
    vec![
        json!({"categories": {"lvl0": "A", "lvl1": "A > B"}}),
        json!({"categories": {"lvl0": "A", "lvl1": "A > C"}}),
        json!({"categories": {"lvl0": "D", "lvl1": "D > E"}}),
    ]
}

fn settings_with(facets: &[&str]) -> flapjack::index::settings::IndexSettings {
    flapjack::index::settings::IndexSettings {
        attributes_for_faceting: facets.iter().map(|f| f.to_string()).collect(),
        attribute_for_distinct: Some("group".into()),
        ..Default::default()
    }
}

async fn add(state: &Arc<AppState>, index: &str, first_id: usize, records: Vec<Value>) {
    let documents = records
        .into_iter()
        .enumerate()
        .map(|(i, mut record)| {
            record["objectID"] = json!((first_id + i).to_string());
            Document::from_json(&record).unwrap()
        })
        .collect();
    state
        .manager
        .add_documents_sync(index, documents)
        .await
        .unwrap();
}

/// Settings first, then records `1..`: the order a stock client uses.
async fn index_with(index: &str, facets: &[&str], records: Vec<Value>) -> (TempDir, Router) {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    state.manager.create_tenant(index).unwrap();
    save_index_settings(&state, index, &settings_with(facets));
    add(&state, index, 1, records).await;
    (tmp, router(state))
}

async fn search_body(app: &Router, index: &str, params: Value) -> (StatusCode, Value) {
    let mut body = json!({"query": ""});
    body.as_object_mut()
        .unwrap()
        .extend(params.as_object().unwrap().clone());
    let response = post_search(app, index, body, None).await;
    (response.status(), body_json(response).await)
}

async fn facets(app: &Router, index: &str, requested: Value) -> Value {
    let (status, body) = search_body(app, index, json!({"facets": requested})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body.get("facets").cloned().unwrap_or(json!({}))
}

async fn nb_hits(app: &Router, index: &str, filters: &str) -> Value {
    let (status, body) =
        search_body(app, index, json!({"filters": filters, "distinct": false})).await;
    assert_eq!(status, StatusCode::OK, "{filters}: {body}");
    body["nbHits"].clone()
}

/// Status and `{value: count}` of a facet-value search.
async fn facet_search(app: &Router, index: &str, facet: &str, query: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/1/indexes/{index}/facets/{facet}/query"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"facetQuery": query}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = body_json(response).await;
    let hits = body["facetHits"]
        .as_array()
        .map(|hits| {
            hits.iter()
                .map(|hit| {
                    (
                        hit["value"].as_str().unwrap().to_string(),
                        hit["count"].clone(),
                    )
                })
                .collect::<serde_json::Map<_, _>>()
        })
        .map(Value::Object)
        .unwrap_or(Value::Null);
    (status, hits)
}

/// Status and `{value: count}` of a multi-query `type: "facet"` request on
/// `/1/indexes/*/queries`, the facet-search path InstantSearch uses.
async fn multi_query_facet_search(
    app: &Router,
    index: &str,
    facet: &str,
    query: &str,
) -> (StatusCode, Value) {
    let response = post_batch_search(
        app,
        json!({"requests": [
            {"indexName": index, "type": "facet", "facet": facet, "facetQuery": query}
        ]}),
    )
    .await;
    let status = response.status();
    let body = body_json(response).await;
    let hits = body["results"][0]["facetHits"]
        .as_array()
        .map(|hits| {
            hits.iter()
                .map(|hit| {
                    (
                        hit["value"].as_str().unwrap().to_string(),
                        hit["count"].clone(),
                    )
                })
                .collect::<serde_json::Map<_, _>>()
        })
        .map(Value::Object)
        .unwrap_or(Value::Null);
    (status, hits)
}

/// `attributesForFaceting` as `getSettings` returns it.
async fn saved_facets(app: &Router, index: &str) -> Value {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/1/indexes/{index}/settings"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    body_json(response).await["attributesForFaceting"].clone()
}

/// Algolia: "You can combine this modifier with searchable:
/// afterDistinct(searchable(attribute))". Both nestings keep the attribute
/// counted, filterable and facet-searchable, and `getSettings` returns the entry
/// exactly as saved.
#[tokio::test]
async fn nested_after_distinct_and_searchable_keep_faceting_filtering_and_facet_search() {
    for entry in [
        "afterDistinct(searchable(brand))",
        "searchable(afterDistinct(brand))",
    ] {
        let (_tmp, app) = index_with("nested", &[entry], brand_records()).await;
        assert_eq!(
            saved_facets(&app, "nested").await,
            json!([entry]),
            "{entry}"
        );
        assert_eq!(
            facets(&app, "nested", json!(["brand"])).await,
            json!({"brand": {"Acme": 3, "Zen": 1}}),
            "{entry}"
        );
        assert_eq!(
            facets(&app, "nested", json!(["*"])).await,
            json!({"brand": {"Acme": 3, "Zen": 1}}),
            "{entry}"
        );
        assert_eq!(
            nb_hits(&app, "nested", "brand:Acme").await,
            json!(3),
            "{entry}"
        );
        assert_eq!(
            facet_search(&app, "nested", "brand", "Acme").await,
            (StatusCode::OK, json!({"Acme": 3})),
            "{entry}"
        );
    }
}

/// `filterOnly(x)`: filterable, never returned or counted as a facet, never
/// facet-searchable (filter-only wins over searchable).
#[tokio::test]
async fn filter_only_filters_but_is_never_a_facet() {
    for entry in [
        "filterOnly(brand)",
        "filterOnly(searchable(brand))",
        "searchable(filterOnly(brand))",
    ] {
        let (_tmp, app) = index_with("fo", &[entry, "group"], brand_records()).await;
        assert_eq!(
            saved_facets(&app, "fo").await,
            json!([entry, "group"]),
            "{entry}"
        );
        assert_eq!(
            facets(&app, "fo", json!(["brand"])).await,
            json!({}),
            "{entry}"
        );
        let star = facets(&app, "fo", json!(["*"])).await;
        assert!(
            star.get("brand").is_none() && star.get("group").is_some(),
            "{entry}: {star}"
        );
        assert_eq!(nb_hits(&app, "fo", "brand:Acme").await, json!(3), "{entry}");
        let (status, _) = facet_search(&app, "fo", "brand", "Acme").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{entry}");
    }
}

/// The multi-query `type: "facet"` gate reads modifiers through the same parser:
/// a nested `searchable` is facet-searchable there, and a filter-only entry
/// answers 200 with no facet hits (this path never answers 400).
#[tokio::test]
async fn multi_query_facet_search_reads_nested_and_filter_only_modifiers() {
    for entry in [
        "afterDistinct(searchable(brand))",
        "searchable(afterDistinct(brand))",
    ] {
        let (_tmp, app) = index_with("mq", &[entry], brand_records()).await;
        assert_eq!(
            multi_query_facet_search(&app, "mq", "brand", "Ac").await,
            (StatusCode::OK, json!({"Acme": 3})),
            "{entry}"
        );
    }
    for entry in ["filterOnly(brand)", "filterOnly(searchable(brand))"] {
        let (_tmp, app) = index_with("mq", &[entry], brand_records()).await;
        assert_eq!(
            multi_query_facet_search(&app, "mq", "brand", "Ac").await,
            (StatusCode::OK, json!({})),
            "{entry}"
        );
    }
}

/// Modifiers apply per entry, not per name: a `filterOnly` entry does not hide
/// a name that another entry declares countable or searchable.
#[tokio::test]
async fn filter_only_in_one_entry_does_not_hide_the_name_another_entry_declares() {
    for facets_list in [
        ["filterOnly(brand)", "searchable(brand)"],
        ["searchable(brand)", "filterOnly(brand)"],
    ] {
        let (_tmp, app) = index_with("mixed", &facets_list, brand_records()).await;
        let label = format!("{facets_list:?}");
        assert_eq!(
            facets(&app, "mixed", json!(["brand"])).await,
            json!({"brand": {"Acme": 3, "Zen": 1}}),
            "{label}"
        );
        assert_eq!(
            facets(&app, "mixed", json!(["*"])).await,
            json!({"brand": {"Acme": 3, "Zen": 1}}),
            "{label}"
        );
        assert_eq!(
            facet_search(&app, "mixed", "brand", "Ac").await,
            (StatusCode::OK, json!({"Acme": 3})),
            "{label}"
        );
        assert_eq!(
            nb_hits(&app, "mixed", "brand:Acme").await,
            json!(3),
            "{label}"
        );
    }
    // A filter-only parent does not hide a child declared on its own.
    let (_tmp, app) = index_with(
        "parent",
        &["filterOnly(categories)", "categories.lvl0"],
        lvl_records(),
    )
    .await;
    assert_eq!(
        facets(&app, "parent", json!(["categories.lvl0"])).await,
        json!({"categories.lvl0": {"A": 2, "D": 1}})
    );
}

/// `afterDistinct` is parsed and changes no count: it answers like the plain name.
#[tokio::test]
async fn after_distinct_alone_counts_like_the_plain_name() {
    let (_tmp, plain) = index_with("plain", &["brand"], brand_records()).await;
    let (_tmp2, after) = index_with("after", &["afterDistinct(brand)"], brand_records()).await;
    for request in [
        json!({"facets": ["brand"]}),
        json!({"facets": ["brand"], "distinct": true}),
    ] {
        let (_, p) = search_body(&plain, "plain", request.clone()).await;
        let (_, a) = search_body(&after, "after", request.clone()).await;
        assert_eq!(p["facets"], a["facets"], "{request}");
        assert_eq!(p["nbHits"], a["nbHits"], "{request}");
    }
}

/// Malformed and unknown entries answer as they always have: without its
/// closing `)`, `searchable(brand` is the searchable name `brand`; an unknown
/// wrapper stays part of the name, so `unknown(brand)` declares no `brand`.
#[tokio::test]
async fn malformed_and_unknown_modifiers_answer_as_before() {
    let (_tmp, app) = index_with("open", &["searchable(brand"], brand_records()).await;
    assert_eq!(
        saved_facets(&app, "open").await,
        json!(["searchable(brand"])
    );
    assert_eq!(
        facets(&app, "open", json!(["brand"])).await,
        json!({"brand": {"Acme": 3, "Zen": 1}})
    );
    assert_eq!(
        facet_search(&app, "open", "brand", "Ac").await,
        (StatusCode::OK, json!({"Acme": 3}))
    );

    let (_tmp2, app) = index_with("unknown", &["unknown(brand)"], brand_records()).await;
    assert_eq!(
        saved_facets(&app, "unknown").await,
        json!(["unknown(brand)"])
    );
    assert_eq!(facets(&app, "unknown", json!(["brand"])).await, json!({}));
    assert_eq!(nb_hits(&app, "unknown", "brand:Acme").await, json!(0));
    let (status, _) = facet_search(&app, "unknown", "brand", "Ac").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// The `lvl` paths under a declared parent are already stored, so with only
/// `searchable(categories)` declared its `lvl` children count and facet-search.
#[tokio::test]
async fn a_declared_parent_counts_and_facet_searches_its_lvl_children() {
    let (_tmp, app) = index_with("lvl", &["searchable(categories)"], lvl_records()).await;
    assert_eq!(
        facets(&app, "lvl", json!(["categories.lvl0", "categories.lvl1"])).await,
        json!({
            "categories.lvl0": {"A": 2, "D": 1},
            "categories.lvl1": {"A > B": 1, "A > C": 1, "D > E": 1}
        })
    );
    assert_eq!(
        facet_search(&app, "lvl", "categories.lvl0", "A").await,
        (StatusCode::OK, json!({"A": 2}))
    );
}

/// Named limit: an index that already holds `afterDistinct(searchable(x))` has
/// no stored facet path for `x` in records written before this change (the old
/// reading was the name `searchable(x`), so `x` counts only records written
/// after, until the one-time rewrite. Filters read the whole record and are
/// right at once.
#[tokio::test]
async fn records_written_before_the_parser_change_are_not_counted_until_rewritten() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    state.manager.create_tenant("old").unwrap();
    // Records written while `brand` stored no path: the same as under the old
    // reading of the entry.
    save_index_settings(&state, "old", &settings_with(&["group"]));
    add(&state, "old", 1, brand_records()).await;
    save_index_settings(
        &state,
        "old",
        &settings_with(&["afterDistinct(searchable(brand))"]),
    );
    add(
        &state,
        "old",
        5,
        vec![json!({"group": "g3", "brand": "Acme"})],
    )
    .await;
    let app = router(state);
    assert_eq!(
        facets(&app, "old", json!(["brand"])).await,
        json!({"brand": {"Acme": 1}})
    );
    assert_eq!(nb_hits(&app, "old", "brand:Acme").await, json!(4));
}

#[tokio::test]
async fn optional_trailing_space_promotes_later_record() {
    let params = json!({"optionalFilters":["brand: Tail "]});
    let (_tmp, app) = filter_contract_records(
        vec![params.clone()],
        vec![
            json!({"label":"1","price":1,"brand":"Other"}),
            json!({"label":"2","price":2,"brand":" Tail "}),
            json!({"label":"3","price":3,"brand":" Tail"}),
        ],
    )
    .await;
    for mode in ["single", "raw-params", "multi", "rule"] {
        let (status, body) = filter_contract_response(&app, mode, params.clone(), 0).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let ids: Vec<_> = body["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["objectID"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            ["2", "1", "3"],
            "trailing-space optional value failed to promote later record: {mode} {body}"
        );
    }
}
