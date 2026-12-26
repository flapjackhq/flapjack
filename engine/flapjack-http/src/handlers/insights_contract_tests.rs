use super::*;

const Q1: &str = "0123456789abcdef0123456789abcdef";
const Q2: &str = "abcdef0123456789abcdef0123456789";

fn object_event(kind: &str) -> serde_json::Value {
    json!({"eventType": kind, "eventName": "Contract", "index": "products",
        "userToken": "customer-1", "objectIDs": ["sku-1"]})
}

#[tokio::test]
async fn official_event_shapes_are_accepted_and_stored() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let app = app_router(collector.clone());
    let mut cases = Vec::new();
    for kind in ["click", "conversion", "view"] {
        cases.push(object_event(kind));
        let mut filters = object_event(kind);
        filters.as_object_mut().unwrap().remove("objectIDs");
        filters["filters"] = json!(["brand:apple", "discount:10%25"]);
        cases.push(filters);
    }
    for subtype in [None, Some("addToCart"), Some("purchase")] {
        let mut bare = object_event("conversion");
        if let Some(subtype) = subtype {
            bare["eventSubtype"] = json!(subtype);
        }
        cases.push(bare.clone());
        let mut linked = bare.clone();
        linked["queryID"] = json!(Q1);
        cases.push(linked);
        bare["objectIDs"] = json!(["sku-1", "sku-2"]);
        bare["objectData"] = json!([{"price": "19.99", "discount": 3.99, "quantity": 3}, {"price": 59.99, "quantity": 2}]);
        bare["value"] = json!("179.95");
        bare["currency"] = json!("USD");
        cases.push(bare.clone());
        bare["objectData"][0]["queryID"] = json!(Q1);
        bare["objectData"][1]["queryID"] = json!(Q2);
        bare["objectIDsWithInferredQueryID"] = json!(["sku-1", "sku-2"]);
        cases.push(bare);
    }
    let mut boundary = object_event("click");
    boundary["queryID"] = json!(Q1);
    boundary["objectIDs"] = json!(vec!["sku"; 20]);
    boundary["positions"] = json!((1..=20).collect::<Vec<_>>());
    cases.push(boundary);
    let encoded = json!({"eventType": "view", "eventName": "SDK", "index": "products", "userToken": "customer-1", "filters": ["brand%3Aapple", "discount%3A10%25"]});
    cases.push(encoded);
    let mut max_filters = object_event("view");
    max_filters.as_object_mut().unwrap().remove("objectIDs");
    max_filters["filters"] = json!(vec!["brand:apple"; 20]);
    cases.push(max_filters);
    let mut zero = object_event("conversion");
    zero["eventSubtype"] = json!("purchase");
    zero["objectData"] = json!([{"price": "0", "discount": "0", "quantity": 0}]);
    zero["value"] = json!(0);
    zero["currency"] = json!("USD");
    cases.push(zero);
    for (i, event) in cases.iter_mut().enumerate() {
        event["eventName"] = json!(format!("Shape {i:02}"));
        let response = send_json_request(
            &app,
            Method::POST,
            "/1/events",
            json!({"events": [event.clone()]}),
        )
        .await;
        let status = response.status();
        assert_eq!(
            status,
            StatusCode::OK,
            "shape {i} rejected: {:?}",
            body_json(response).await
        );
    }
    collector.flush_all();
    let rows = AnalyticsQueryEngine::new(config)
        .query_events("products", "SELECT * FROM events ORDER BY event_name")
        .await
        .unwrap();
    assert_eq!(rows.len(), cases.len());
    for (row, event) in rows.iter().zip(&cases) {
        assert_eq!(row["event_type"], event["eventType"]);
        assert_eq!(row["user_token"], event["userToken"]);
        let number = |v: &serde_json::Value| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        };
        assert_eq!(number(&row["value"]), number(&event["value"]));
        assert_eq!(row["currency"], event["currency"]);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(row["object_ids"].as_str().unwrap()).unwrap(),
            event.get("objectIDs").cloned().unwrap_or(json!([]))
        );
        for (wire, stored) in [("filters", "filters"), ("objectData", "object_data")] {
            let actual = row[stored]
                .as_str()
                .map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap())
                .unwrap_or(json!(null));
            // Numeric strings are normalized in storage; their numeric value is asserted below.
            if wire == "filters" {
                assert_eq!(actual, event.get(wire).cloned().unwrap_or(json!(null)));
            } else if let Some(expected) = event.get(wire) {
                assert_eq!(
                    actual.as_array().unwrap().len(),
                    expected.as_array().unwrap().len()
                );
                for (actual, expected) in actual
                    .as_array()
                    .unwrap()
                    .iter()
                    .zip(expected.as_array().unwrap())
                {
                    for key in ["price", "discount", "quantity"] {
                        let number = |v: &serde_json::Value| {
                            v.as_f64()
                                .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
                        };
                        assert_eq!(number(&actual[key]), number(&expected[key]), "{key}");
                    }
                    assert_eq!(actual["queryID"], expected["queryID"]);
                }
            } else {
                assert!(actual.is_null());
            }
        }
    }
    assert_eq!(
        collector.analytics_metrics_snapshot().accepted_events_total,
        cases.len() as u64
    );
}

#[tokio::test]
async fn invalid_official_shapes_reject_whole_batches_without_effects() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let app = app_router(collector.clone());
    let mut cases = Vec::new();
    let mut both = object_event("view");
    both["filters"] = json!(["brand:apple"]);
    cases.push(both.clone());
    both["objectIDs"] = json!([]);
    cases.push(both);
    for filters in [json!([]), json!(vec!["brand:apple"; 21])] {
        let mut e = object_event("view");
        e.as_object_mut().unwrap().remove("objectIDs");
        e["filters"] = filters;
        cases.push(e);
    }
    for data in [
        json!([]),
        json!([{}, {}]),
        json!([{"unknown": 1}]),
        json!([{"queryID": "bad"}]),
        json!([{"queryID": null}]),
        json!([{"quantity": 1.5}]),
        json!([{"quantity": null}]),
        json!([{"price": null}]),
        json!([{"discount": null}]),
        json!([{"quantity": 2147483648_i64}]),
        json!([{"price": "NaN"}]),
        json!([{"price": "12345678901234567"}]),
    ] {
        let mut e = object_event("conversion");
        e["eventSubtype"] = json!("purchase");
        e["objectData"] = data;
        e["currency"] = json!("USD");
        cases.push(e);
    }
    for (field, value) in [
        ("value", json!("bogus")),
        ("value", json!(null)),
        ("value", json!(10)),
        ("objectData", json!([{"price": 10}])),
        ("authenticatedUserToken", json!("../person")),
        ("eventName", json!("bad\nname")),
    ] {
        let mut e = object_event("conversion");
        e[field] = value;
        cases.push(e);
    }
    for field in ["objectIDs", "objectData", "filters", "queryID"] {
        let mut event = object_event("conversion");
        event[field] = json!(null);
        cases.push(event);
    }
    let mut linked = object_event("click");
    linked["queryID"] = json!(Q1);
    cases.push(linked);
    let mut null_positions = object_event("click");
    null_positions["positions"] = json!(null);
    cases.push(null_positions);
    for invalid in cases {
        let response = send_json_request(
            &app,
            Method::POST,
            "/1/events",
            json!({"events": [object_event("view"), invalid.clone()]}),
        )
        .await;
        assert_rejected_event_status(response.status());
        if response.status() == StatusCode::BAD_REQUEST {
            let body = body_json(response).await;
            assert_eq!(body["status"], 400);
            assert!(body["message"]
                .as_str()
                .unwrap()
                .starts_with("Event batch rejected:"));
        }
    }
    let response = send_json_request(
        &app,
        Method::POST,
        "/1/events",
        json!({"events": vec![object_event("view"); 1001]}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    assert_eq!(body["status"], 400);
    assert!(body["message"].is_string());
    assert!(collector
        .get_debug_events(100, None, None, None, None, None)
        .is_empty());
    collector.flush_all();
    assert!(AnalyticsQueryEngine::new(config)
        .query_events("products", "SELECT * FROM events")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        collector.analytics_metrics_snapshot().accepted_events_total,
        0
    );
}

#[tokio::test]
async fn unlinked_clicks_count_as_events_but_never_search_metrics() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    collector.record_search(pbv3_search_event("products", Q1, "customer-1"));
    for (query, positions) in [
        (Some(Q1), Some(vec![3])),
        (None, Some(vec![19])),
        (None, None),
    ] {
        let mut body = object_event("click");
        if let Some(query) = query {
            body["queryID"] = json!(query);
        }
        if let Some(positions) = positions {
            body["positions"] = json!(positions);
        }
        // Persist raw events so this test independently exercises the metric consumers.
        collector.record_insight(serde_json::from_value(body).unwrap());
    }
    collector.flush_all();
    let query = AnalyticsQueryEngine::new(config);
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    assert_eq!(
        query
            .query_events("products", "SELECT * FROM events")
            .await
            .unwrap()
            .len(),
        3
    );
    let ctr = query
        .click_through_rate("products", &today, &today)
        .await
        .unwrap();
    assert_eq!(ctr["clickCount"], 1);
    assert_eq!(ctr["rate"], 1.0);
    assert_eq!(
        query
            .overview_for_index("products", &today, &today)
            .await
            .unwrap()["clickThroughRate"],
        1.0
    );
    let avg = query
        .average_click_position("products", &today, &today)
        .await
        .unwrap();
    assert_eq!(avg["clickCount"], 1);
    assert_eq!(avg["average"], 3.0);
    assert_eq!(
        query
            .click_positions("products", &today, &today)
            .await
            .unwrap()["clickCount"],
        1
    );
}

#[tokio::test]
async fn filter_events_survive_debugger_queries_personalization_and_deletion() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let app = app_router(collector.clone());
    for kind in ["click", "conversion", "view"] {
        let body = json!({"events": [{"eventType": kind, "eventName": "Filtered", "index": "products", "userToken": "customer-1", "filters": ["brand:banana"]}]});
        assert_eq!(
            send_json_request(&app, Method::POST, "/1/events", body)
                .await
                .status(),
            StatusCode::OK
        );
    }
    collector.flush_all();
    let query = AnalyticsQueryEngine::new(config);
    let rows = query
        .query_events("products", "SELECT object_ids, filters FROM events")
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows
        .iter()
        .all(|r| r["object_ids"] == "[]" && r["filters"] == "[\"brand:banana\"]"));
    let debug = body_json(send_empty_request(&app, Method::GET, "/1/events/debug").await).await;
    assert_eq!(debug["count"], 3);
    assert!(debug["events"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["filters"] == json!(["brand:banana"])));
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    assert_eq!(
        query
            .top_hits("products", &today, &today, 10)
            .await
            .unwrap()["hits"],
        json!([])
    );
    assert_eq!(
        query
            .average_click_position("products", &today, &today)
            .await
            .unwrap()["clickCount"],
        0
    );
    let manager = flapjack::IndexManager::new(tmp.path());
    manager.create_tenant("products").unwrap();
    manager
        .add_documents_sync(
            "products",
            vec![flapjack::Document {
                id: "sku-1".into(),
                fields: std::collections::HashMap::from([(
                    "brand".into(),
                    flapjack::FieldValue::Facet("apple".into()),
                )]),
            }],
        )
        .await
        .unwrap();
    assert_eq!(
        send_json_request(
            &app,
            Method::POST,
            "/1/events",
            json!({"events":[object_event("view")]})
        )
        .await
        .status(),
        StatusCode::OK
    );
    collector.flush_all();
    let strategy = serde_json::from_value(json!({"eventsScoring": [
        {"eventName": "Filtered", "eventType": "click", "score": 10},
        {"eventName":"Contract", "eventType":"view", "score":1}],
        "facetsScoring": [{"facetName": "brand", "score": 10}], "personalizationImpact": 80}))
    .unwrap();
    let profile = flapjack::personalization::profile::compute_profile_from_storage(
        &manager,
        &query,
        &strategy,
        "customer-1",
        chrono::Utc::now().timestamp_millis(),
    )
    .await
    .unwrap();
    assert_eq!(
        profile.scores,
        std::collections::BTreeMap::from([(
            "brand".into(),
            std::collections::BTreeMap::from([("apple".into(), 20)])
        )]),
        "filter-only clicks must not invent affinity or erase a real object profile"
    );
    assert_eq!(
        send_empty_request(&app, Method::DELETE, "/1/usertokens/customer-1")
            .await
            .status(),
        StatusCode::OK
    );
    assert!(query
        .query_events("products", "SELECT * FROM events")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn commerce_preserves_items_and_attributes_only_linked_revenue() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let app = app_router(collector.clone());
    collector.record_search(pbv3_search_event("products", Q1, "customer-1"));
    let mut second = pbv3_search_event("products", Q2, "customer-1");
    second.query = "hats".into();
    collector.record_search(second);
    let purchase = json!({"eventType": "conversion", "eventSubtype": "purchase", "eventName": "Basket", "index": "products", "userToken": "customer-1", "objectIDs": ["a", "b", "c"], "objectData": [{"queryID": Q1, "price": "10.00", "quantity": 2, "discount": "5"}, {"queryID": Q2, "price": 4, "quantity": 3}, {"price": 100, "quantity": 1}], "value": "132.00", "currency": "USD"});
    assert_eq!(
        send_json_request(
            &app,
            Method::POST,
            "/1/events",
            json!({"events": [purchase]})
        )
        .await
        .status(),
        StatusCode::OK
    );
    collector.flush_all();
    let query = AnalyticsQueryEngine::new(config);
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let rows = query
        .query_events("products", "SELECT value, object_data FROM events")
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["value"], 132.0);
    let data: serde_json::Value =
        serde_json::from_str(rows[0]["object_data"].as_str().unwrap()).unwrap();
    assert_eq!(data[0]["discount"], 5.0);
    assert_eq!(data[2]["quantity"], 1);
    assert_eq!(
        query.revenue("products", &today, &today).await.unwrap()["currencies"]["USD"]["revenue"],
        32.0
    );
    let purchases = query
        .conversion_rate_for_subtype("products", &today, &today, "purchase")
        .await
        .unwrap();
    assert_eq!(
        purchases["purchaseCount"], 1,
        "one basket must count 1 event, not 2 search attributions"
    );
    assert_eq!(purchases["rate"], 1.0, "one basket converts 2/2 searches");
    assert_eq!(purchases["dates"][0]["purchaseCount"], 1);
    let params = flapjack::analytics::query::AnalyticsQueryParams {
        index_name: "products",
        start_date: &today,
        end_date: &today,
        limit: 10,
        tags: None,
    };
    let searches = query.top_searches(&params, true, None).await.unwrap();
    assert_eq!(searches["searches"].as_array().unwrap().len(), 2);
    assert!(searches["searches"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["conversionCount"] == 1));
}

#[tokio::test]
async fn official_token_characters_use_safe_profile_paths_and_delete_exactly() {
    let tmp = TempDir::new().unwrap();
    let profiles = flapjack::personalization::PersonalizationProfileStore::new(tmp.path());
    let tokens = [
        "A/B".to_owned(),
        "A+B".to_owned(),
        "A=B".to_owned(),
        "A/BC+_=-".to_owned(),
        "/".repeat(129),
    ];
    for token in &tokens {
        profiles
            .save_profile(&flapjack::personalization::PersonalizationProfile {
                user_token: token.clone(),
                last_event_at: None,
                scores: Default::default(),
            })
            .unwrap();
    }
    for token in &tokens {
        assert_eq!(
            profiles.load_profile(token).unwrap().unwrap().user_token,
            *token,
            "5 special tokens must retain 5 distinct profiles in one directory"
        );
    }
    for token in [
        "A/B".to_owned(),
        "A+B".to_owned(),
        "A=B".to_owned(),
        "A/BC+_=-".to_owned(),
        "/".repeat(129),
    ] {
        let config = test_analytics_config(&tmp);
        let collector = AnalyticsCollector::new(config.clone());
        let app = app_router(collector.clone());
        let mut events = Vec::new();
        for kind in ["view", "click", "conversion"] {
            let mut event = object_event(kind);
            event["userToken"] = json!(token);
            event["authenticatedUserToken"] = json!(token);
            if kind != "view" {
                event["queryID"] = json!(Q1);
            }
            if kind == "click" {
                event["positions"] = json!([1]);
            }
            if kind == "conversion" {
                event["eventSubtype"] = json!("purchase");
                event["objectData"] = json!([{"price":7,"quantity":1}]);
                event["currency"] = json!("USD");
            }
            events.push(event);
        }
        let mut neighbour = object_event("view");
        neighbour["userToken"] = json!("other");
        events.push(neighbour);
        let response =
            send_json_request(&app, Method::POST, "/1/events", json!({"events": events})).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "token {token:?}: {:?}",
            body_json(response).await
        );
        collector.flush_all();
        let engine = AnalyticsQueryEngine::new(config);
        let rows = engine
            .query_events(
                "products",
                "SELECT user_token, authenticated_user_token, event_type FROM events",
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows.iter().filter(|row| row["user_token"] == token && row["authenticated_user_token"] == token).count(), 3);
        assert_eq!(
            collector.analytics_metrics_snapshot().accepted_events_total,
            4
        );
        let profiles = flapjack::personalization::PersonalizationProfileStore::new(tmp.path());
        let profile = flapjack::personalization::PersonalizationProfile {
            user_token: token.clone(),
            last_event_at: None,
            scores: std::collections::BTreeMap::from([(
                "brand".into(),
                std::collections::BTreeMap::from([("apple".into(), 20)]),
            )]),
        };
        let other = flapjack::personalization::PersonalizationProfile {
            user_token: "other".into(),
            ..profile.clone()
        };
        let path = profiles.profile_path(&token).unwrap();
        assert_eq!(
            path.parent(),
            profiles.profile_path("other").unwrap().parent(),
            "token escaped its profile directory"
        );
        assert!(
            path.file_name().unwrap().to_str().unwrap().starts_with('%'),
            "special token filename must use its reserved encoding"
        );
        assert!(path.file_name().unwrap().len() < 255);
        assert_ne!(
            profiles.profile_path("A/B").unwrap(),
            profiles.profile_path("A_B").unwrap()
        );
        profiles.save_profile(&profile).unwrap();
        profiles.save_profile(&other).unwrap();
        assert_eq!(profiles.load_profile(&token).unwrap(), Some(profile));
        let response = send_empty_request(
            &app,
            Method::DELETE,
            &format!("/1/usertokens/{}", urlencoding::encode(&token)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(profiles.load_profile(&token).unwrap().is_none());
        assert_eq!(profiles.load_profile("other").unwrap(), Some(other));
        collector.flush_all();
        let survivors = engine
            .query_events("products", "SELECT user_token FROM events")
            .await
            .unwrap();
        assert_eq!(
            survivors,
            vec![json!({"user_token":"other"})],
            "exact deletion must preserve neighbouring events"
        );
        let debug = collector.get_debug_events(10, None, None, None, None, None);
        assert_eq!(
            debug.len(),
            1,
            "exact deletion must preserve neighbouring debugger events"
        );
        assert_eq!(debug[0].user_token, "other");
        assert_eq!(
            send_empty_request(&app, Method::DELETE, "/1/usertokens/other")
                .await
                .status(),
            StatusCode::OK
        );
    }
}

#[tokio::test]
async fn deleting_an_authenticated_token_removes_disk_buffer_and_debug_matches_only() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let app = app_router(Arc::clone(&collector));
    let mut events = Vec::new();
    for (user, auth) in [("anon-disk", "A/B"), ("neighbour", "A/BC")] {
        let mut event = object_event("view");
        event["userToken"] = json!(user);
        event["authenticatedUserToken"] = json!(auth);
        events.push(event);
    }
    assert_eq!(
        send_json_request(&app, Method::POST, "/1/events", json!({"events":events}))
            .await
            .status(),
        StatusCode::OK
    );
    collector.flush_all();
    let mut buffered = object_event("view");
    buffered["userToken"] = json!("anon-buffer");
    buffered["authenticatedUserToken"] = json!("A/B");
    assert_eq!(
        send_json_request(
            &app,
            Method::POST,
            "/1/events",
            json!({"events":[buffered]})
        )
        .await
        .status(),
        StatusCode::OK
    );
    let profiles = flapjack::personalization::PersonalizationProfileStore::new(tmp.path());
    for token in ["anon-disk", "anon-buffer", "neighbour"] {
        profiles
            .save_profile(&flapjack::personalization::PersonalizationProfile {
                user_token: token.into(),
                last_event_at: None,
                scores: std::collections::BTreeMap::from([(
                    "brand".into(),
                    std::collections::BTreeMap::from([("apple".into(), 20)]),
                )]),
            })
            .unwrap();
    }
    let held = profiles.begin_user_operation("anon-disk").await.unwrap();
    let probe = profiles.user_operation_probe_for_test("anon-disk").unwrap();
    let deleting_app = app.clone();
    let mut deletion = tokio::spawn(async move {
        send_empty_request(&deleting_app, Method::DELETE, "/1/usertokens/A%2FB").await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while probe.admission_count() < 2 && !deletion.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        !deletion.is_finished(),
        "deletion must wait for 1 anonymous profile operation, not bypass it"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), &mut deletion)
            .await
            .is_err()
    );
    drop(held);
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(2), deletion)
            .await
            .unwrap()
            .unwrap()
            .status(),
        StatusCode::OK
    );
    for token in ["anon-disk", "anon-buffer"] {
        assert!(
            profiles.load_profile(token).unwrap().is_none(),
            "authenticated deletion must leave 0 anonymous profiles, not 1"
        );
    }
    assert!(
        profiles.load_profile("neighbour").unwrap().is_some(),
        "neighbour must retain 1 profile"
    );
    collector.flush_all();
    let rows = AnalyticsQueryEngine::new(config)
        .query_events(
            "products",
            "SELECT user_token, authenticated_user_token FROM events",
        )
        .await
        .unwrap();
    assert_eq!(
        rows,
        vec![json!({"user_token":"neighbour","authenticated_user_token":"A/BC"})],
        "authenticated-only deletion lost a neighbour or retained a match"
    );
    let debug = collector.get_debug_events(10, None, None, None, None, None);
    assert_eq!(
        debug.len(),
        1,
        "authenticated-only deletion left debugger data"
    );
    assert_eq!(debug[0].user_token, "neighbour");
}

#[tokio::test]
async fn unlinked_positioned_click_counts_as_an_object_event_only() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    collector.record_search(pbv3_search_event("products", Q1, "customer-1"));
    let app = app_router(Arc::clone(&collector));
    let mut linked = object_event("click");
    linked["queryID"] = json!(Q1);
    linked["positions"] = json!([3]);
    let mut unlinked = object_event("click");
    unlinked["positions"] = json!([19]);
    let response = send_json_request(
        &app,
        Method::POST,
        "/1/events",
        json!({"events":[linked,unlinked]}),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "unlinked positioned clicks must retain the existing acceptance promise"
    );
    collector.flush_all();
    let engine = AnalyticsQueryEngine::new(config);
    let rows = engine
        .query_events("products", "SELECT query_id, positions FROM events")
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .any(|row| row["query_id"].is_null() && row["positions"] == "[19]"),
        "unlinked positions must be stored unchanged"
    );
    assert_eq!(
        engine
            .get_click_counts_for_objects("products", &["sku-1".into()])
            .await
            .unwrap()
            .get("sku-1"),
        Some(&2)
    );
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let ctr = engine
        .click_through_rate("products", &today, &today)
        .await
        .unwrap();
    assert_eq!(ctr["clickCount"], 1);
    assert_eq!(ctr["rate"], 1.0);
    let average = engine
        .average_click_position("products", &today, &today)
        .await
        .unwrap();
    assert_eq!(average["clickCount"], 1);
    assert_eq!(average["average"], 3.0);
    assert_eq!(
        engine
            .click_positions("products", &today, &today)
            .await
            .unwrap()["clickCount"],
        1
    );
    let top = engine
        .top_hits("products", &today, &today, 10)
        .await
        .unwrap();
    assert_eq!(
        top["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["count"].as_i64().unwrap())
            .sum::<i64>(),
        2
    );
}

#[tokio::test]
async fn empty_event_batch_retains_the_existing_noop_contract() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let app = app_router(Arc::clone(&collector));
    let response = send_json_request(&app, Method::POST, "/1/events", json!({"events":[]})).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "existing empty-batch probes must remain successful no-ops"
    );
    assert_eq!(
        body_json(response).await,
        json!({"status":200,"message":"OK"})
    );
    assert_eq!(
        collector.analytics_metrics_snapshot().accepted_events_total,
        0
    );
    assert!(collector
        .get_debug_events(10, None, None, None, None, None)
        .is_empty());
    collector.flush_all();
    assert!(AnalyticsQueryEngine::new(config)
        .query_events("products", "SELECT * FROM events")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn non_click_positions_reject_the_entire_batch() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let app = app_router(collector.clone());
    for kind in ["conversion", "view"] {
        for positions in [json!([0]), json!([1]), json!([])] {
            let mut invalid = object_event(kind);
            invalid["queryID"] = json!(Q1);
            invalid["positions"] = positions;
            let response = send_json_request(
                &app,
                Method::POST,
                "/1/events",
                json!({"events":[object_event("view"), invalid]}),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "non-click positions must reject 2 events, not accept 2"
            );
        }
    }
    collector.flush_all();
    assert_eq!(
        collector.analytics_metrics_snapshot().accepted_events_total,
        0,
        "a rejected batch must accept 0 events, not 2"
    );
    assert!(collector
        .get_debug_events(10, None, None, None, None, None)
        .is_empty());
    assert!(AnalyticsQueryEngine::new(config)
        .query_events("products", "SELECT * FROM events")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn explicit_null_positions_and_item_query_id_are_rejected_on_the_wire() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let app = app_router(collector.clone());
    let mut click = object_event("click");
    click["positions"] = json!(null);
    let mut purchase = object_event("conversion");
    purchase["eventSubtype"] = json!("purchase");
    purchase["objectData"] = json!([{"queryID":null,"price":2}]);
    purchase["currency"] = json!("USD");
    for invalid in [click, purchase] {
        let response = send_json_request(
            &app,
            Method::POST,
            "/1/events",
            json!({"events":[object_event("view"),invalid]}),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "explicit null must reject 2 wire events, not accept 2"
        );
    }
    assert_eq!(
        collector.analytics_metrics_snapshot().accepted_events_total,
        0
    );
    assert!(collector
        .get_debug_events(10, None, None, None, None, None)
        .is_empty());
    collector.flush_all();
    assert!(AnalyticsQueryEngine::new(config)
        .query_events("products", "SELECT * FROM events")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn interrupted_event_erasure_keeps_links_for_restart_retry() {
    let tmp = TempDir::new().unwrap();
    let config = test_analytics_config(&tmp);
    let collector = AnalyticsCollector::new(config.clone());
    let app = app_router(collector.clone());
    let mut event = object_event("view");
    event["userToken"] = json!("anon");
    event["authenticatedUserToken"] = json!("A/B");
    assert_eq!(
        send_json_request(&app, Method::POST, "/1/events", json!({"events":[event]}))
            .await
            .status(),
        StatusCode::OK
    );
    collector.flush_all();
    let store = flapjack::personalization::PersonalizationProfileStore::new(tmp.path());
    store
        .save_profile(&flapjack::personalization::PersonalizationProfile {
            user_token: "anon".into(),
            last_event_at: None,
            scores: std::collections::BTreeMap::from([(
                "brand".into(),
                std::collections::BTreeMap::from([("apple".into(), 20)]),
            )]),
        })
        .unwrap();
    let held = store.begin_user_operation("anon").await.unwrap();
    let probe = store.user_operation_probe_for_test("anon").unwrap();
    let deleting_app = app.clone();
    let deletion = tokio::spawn(async move {
        send_empty_request(&deleting_app, Method::DELETE, "/1/usertokens/A%2FB").await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while probe.admission_count() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let events_dir = config.events_dir("products");
    let held_events = tmp.path().join("held-events");
    std::fs::rename(&events_dir, &held_events).unwrap();
    std::fs::write(&events_dir, b"interrupt the event phase").unwrap();
    drop(held);
    let response = tokio::time::timeout(std::time::Duration::from_secs(2), deletion)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        store.load_profile("anon").unwrap().is_none(),
        "an interrupted event phase must leave 0 derived profiles, not 1"
    );
    std::fs::remove_file(&events_dir).unwrap();
    std::fs::rename(&held_events, &events_dir).unwrap();
    drop(app);
    drop(collector);
    let restarted = AnalyticsCollector::new(config.clone());
    let query = AnalyticsQueryEngine::new(config);
    assert_eq!(
        query
            .query_events(
                "products",
                "SELECT user_token, authenticated_user_token FROM events"
            )
            .await
            .unwrap(),
        vec![json!({"user_token":"anon","authenticated_user_token":"A/B"})],
        "interruption must retain 1 discovery link for retry"
    );
    let app = app_router(restarted);
    assert_eq!(
        send_empty_request(&app, Method::DELETE, "/1/usertokens/A%2FB")
            .await
            .status(),
        StatusCode::OK
    );
    assert!(query
        .query_events("products", "SELECT * FROM events")
        .await
        .unwrap()
        .is_empty());
    assert!(store.load_profile("anon").unwrap().is_none());
    let _guard = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        store.begin_user_operation("anon"),
    )
    .await
    .unwrap()
    .unwrap();
}

#[tokio::test]
async fn authenticated_delete_erases_retained_failed_batch_and_profile_before_retry_flush() {
    use std::sync::atomic::{AtomicBool, Ordering};

    for fail_after_publish in [false, true] {
        let tmp = TempDir::new().unwrap();
        let config = test_analytics_config(&tmp);
        let collector = AnalyticsCollector::new(config.clone());
        let app = app_router(collector.clone());
        let mut target = object_event("view");
        target["userToken"] = json!("anon-retained");
        target["authenticatedUserToken"] = json!("A/B");
        let mut neighbour = object_event("view");
        neighbour["userToken"] = json!("neighbour");
        neighbour["authenticatedUserToken"] = json!("other-account");
        assert_eq!(
            send_json_request(
                &app,
                Method::POST,
                "/1/events",
                json!({"events":[target,neighbour]})
            )
            .await
            .status(),
            StatusCode::OK
        );
        let failed = Arc::new(AtomicBool::new(false));
        let observed_failure = Arc::clone(&failed);
        collector.set_insight_write_hook_for_test(Some(Arc::new(move |after_publish| {
            if after_publish == fail_after_publish {
                observed_failure.store(true, Ordering::SeqCst);
                Err("injected disk failure".into())
            } else {
                Ok(())
            }
        })));
        collector.flush_insights();
        assert!(
            failed.load(Ordering::SeqCst),
            "the retained-batch failure checkpoint must actually run"
        );
        assert_eq!(
            collector.pending_insight_events(),
            2,
            "the failed batch must retain both accepted events"
        );
        let store = flapjack::personalization::PersonalizationProfileStore::new(tmp.path());
        for token in ["anon-retained", "neighbour"] {
            store
                .save_profile(&flapjack::personalization::PersonalizationProfile {
                    user_token: token.into(),
                    last_event_at: None,
                    scores: std::collections::BTreeMap::from([(
                        "brand".into(),
                        std::collections::BTreeMap::from([("apple".into(), 20)]),
                    )]),
                })
                .unwrap();
        }
        assert_eq!(
            send_empty_request(&app, Method::DELETE, "/1/usertokens/A%2FB")
                .await
                .status(),
            StatusCode::OK
        );
        assert!(
            store.load_profile("anon-retained").unwrap().is_none(),
            "a retained failed batch must leave 0 deleted-user profiles, not 1"
        );
        assert!(store.load_profile("neighbour").unwrap().is_some());
        assert_eq!(
            collector.pending_insight_events(),
            1,
            "deletion must keep only 1 neighbouring retry event, not 2"
        );
        collector.set_insight_write_hook_for_test(None);
        collector.flush_insights();
        collector.flush_insights();
        assert_eq!(collector.pending_insight_events(), 0);
        let rows = AnalyticsQueryEngine::new(config)
            .query_events(
                "products",
                "SELECT user_token, authenticated_user_token FROM events",
            )
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![json!({"user_token":"neighbour","authenticated_user_token":"other-account"})],
            "a successful retry flush must publish 1 neighbour and 0 deleted events"
        );
        assert!(
            store.load_profile("anon-retained").unwrap().is_none(),
            "successful retry flush must not restore 1 erased profile"
        );
        assert!(store.load_profile("neighbour").unwrap().is_some());
        assert_eq!(
            collector.analytics_metrics_snapshot().accepted_events_total,
            2
        );
        assert_eq!(
            collector.analytics_metrics_snapshot().dropped_events_total,
            0
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn completed_and_interrupted_deletion_leave_equal_events_and_rebuilt_profiles() {
    use flapjack::personalization::profile::compute_and_cache_profile;
    use flapjack::personalization::PersonalizationProfileStore;
    use std::os::unix::fs::PermissionsExt;

    let now = chrono::Utc::now().timestamp_millis();
    let mut outcomes = Vec::new();
    for interrupted in [false, true] {
        let tmp = TempDir::new().unwrap();
        let config = test_analytics_config(&tmp);
        let collector = AnalyticsCollector::new(config.clone());
        let app = app_router(collector.clone());
        let manager = flapjack::IndexManager::new(tmp.path());
        for (index, brand) in [
            ("a-linked", "linked"),
            ("b-unlinked", "allowed"),
            ("c-blocked", "linked"),
        ] {
            manager.create_tenant(index).unwrap();
            manager
                .add_documents_sync(
                    index,
                    vec![flapjack::Document {
                        id: "sku".into(),
                        fields: std::collections::HashMap::from([(
                            "brand".into(),
                            flapjack::FieldValue::Facet(brand.into()),
                        )]),
                    }],
                )
                .await
                .unwrap();
        }
        for (index, user, auth) in [
            ("a-linked", "anon", Some("A/B")),
            ("b-unlinked", "anon", None),
            ("c-blocked", "A/B", None),
            ("c-blocked", "other", None),
        ] {
            let mut event = json!({"eventType":"view","eventName":"Scored","index":index,"userToken":user,"objectIDs":["sku"],"timestamp":now});
            if let Some(auth) = auth {
                event["authenticatedUserToken"] = json!(auth);
            }
            collector.record_insight(serde_json::from_value(event).unwrap());
        }
        collector.flush_all();
        let query = AnalyticsQueryEngine::new(config.clone());
        let store = PersonalizationProfileStore::new(tmp.path());
        let strategy = serde_json::from_value(json!({"eventsScoring":[{"eventName":"Scored","eventType":"view","score":100}],"facetsScoring":[{"facetName":"brand","score":100}],"personalizationImpact":100})).unwrap();
        let initial = compute_and_cache_profile(&store, &manager, &query, &strategy, "anon", now)
            .await
            .unwrap();
        assert_eq!(initial.scores["brand"].len(), 2);
        let blocked = std::fs::read_dir(config.events_dir("c-blocked"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.is_dir())
            .unwrap();
        let permissions = std::fs::metadata(&blocked).unwrap().permissions();
        if interrupted {
            std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o500)).unwrap();
        }
        let response = send_empty_request(&app, Method::DELETE, "/1/usertokens/A%2FB").await;
        if interrupted {
            std::fs::set_permissions(&blocked, permissions).unwrap();
            assert_eq!(
                response.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "the final partition rewrite must actually fail"
            );
            assert!(
                query
                    .query_events("a-linked", "SELECT * FROM events")
                    .await
                    .unwrap()
                    .is_empty(),
                "the first anonymous/authenticated link must already be erased"
            );
            assert!(store.load_profile("anon").unwrap().is_none());
            let rebuilt =
                compute_and_cache_profile(&store, &manager, &query, &strategy, "anon", now)
                    .await
                    .unwrap();
            assert_eq!(
                rebuilt.scores["brand"],
                std::collections::BTreeMap::from([("allowed".into(), 20)])
            );
            assert_eq!(
                send_empty_request(&app, Method::DELETE, "/1/usertokens/A%2FB")
                    .await
                    .status(),
                StatusCode::OK
            );
        } else {
            assert_eq!(response.status(), StatusCode::OK);
        }
        let profile = compute_and_cache_profile(&store, &manager, &query, &strategy, "anon", now)
            .await
            .unwrap();
        assert_eq!(
            profile.scores["brand"],
            std::collections::BTreeMap::from([("allowed".into(), 20)]),
            "1 allowed unlinked affinity must remain; 0 linked affinities may survive"
        );
        let mut events = Vec::new();
        for index in ["a-linked", "b-unlinked", "c-blocked"] {
            let mut rows = query
                .query_events(index, "SELECT * FROM events ORDER BY user_token")
                .await
                .unwrap();
            for row in &mut rows {
                let receipt = row.as_object_mut().unwrap().remove("received_at_ms");
                assert!(
                    receipt
                        .as_ref()
                        .and_then(serde_json::Value::as_i64)
                        .is_some_and(|time| time > 0),
                    "each run must persist a server receipt timestamp"
                );
            }
            assert!(
                rows.iter()
                    .all(|r| r["user_token"] != "A/B" && r["authenticated_user_token"] != "A/B"),
                "0 events linked to A/B may remain"
            );
            events.push((index.to_owned(), rows));
        }
        assert_eq!(
            events.iter().map(|(_, r)| r.len()).sum::<usize>(),
            2,
            "only 1 unlinked anonymous event and 1 neighbour remain"
        );
        assert_eq!(store.load_profile("anon").unwrap(), Some(profile.clone()));
        outcomes.push((events, profile));
    }
    assert_eq!(outcomes[0],outcomes[1],"complete deletion and interrupted deletion plus retry must leave equal events and equal rebuilt profiles");
}
