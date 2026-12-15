use super::*;

async fn query(router: &Router, body: Value) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/1/indexes/geo-params/query")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    (status, body_json(response).await)
}

async fn fixture() -> (TempDir, Arc<AppState>, Router) {
    let root = TempDir::new().unwrap();
    let state = make_basic_search_state(&root);
    state.manager.create_tenant("geo-params").unwrap();
    let records = [("east", 179.0), ("west", -179.0), ("middle", 0.0)];
    let mut documents: Vec<_> = records
        .into_iter()
        .map(|(id, lng)| {
            Document::from_json(&json!({"objectID":id,"_geoloc":{"lat":0,"lng":lng}})).unwrap()
        })
        .collect();
    documents.push(
        Document::from_json(&json!({"objectID":"no-location","title":"unfiltered"})).unwrap(),
    );
    state
        .manager
        .add_documents_durable("geo-params", documents)
        .await
        .unwrap();
    let router = search_router(state.clone());
    (root, state, router)
}

#[tokio::test]
async fn geo_param_errors_reject_invalid_active_geometry_instead_of_unfiltered_hits() {
    let (_root, state, router) = fixture().await;
    let cases = [
        ("aroundLatLng", json!("bad")),
        ("aroundLatLng", json!("0,0,0")),
        ("aroundLatLng", json!("91,0")),
        ("aroundLatLng", json!("0,-181")),
        ("aroundLatLng", json!("NaN,0")),
        ("insideBoundingBox", json!([[]])),
        ("insideBoundingBox", json!([1, 2, 3])),
        ("insideBoundingBox", json!([1, 2, 3, 4, 5])),
        ("insideBoundingBox", json!([1, 2, "bad", 3, 4])),
        ("insideBoundingBox", json!([[1, 2, 3, 4], [1, 2, 3]])),
        ("insideBoundingBox", json!([91, 0, 0, 1])),
        ("insideBoundingBox", json!([1, -181, 0, 1])),
        ("insideBoundingBox", json!("0,0,bad,1,1")),
        ("insidePolygon", json!([[]])),
        ("insidePolygon", json!([0, 0, 1, 1])),
        ("insidePolygon", json!([0, 0, 1, 1, 2, 2, 3])),
        ("insidePolygon", json!([0, 0, "bad", 1, 1, 2, 2])),
        ("insidePolygon", json!([[0, 0, 1, 1, 2, 2], [0, 0]])),
        ("insidePolygon", json!([0, 0, 91, 1, 2, 2])),
        ("insidePolygon", json!("0,0,1,1,NaN,2")),
    ];
    for (parameter, value) in cases {
        let (status, body) = query(&router, json!({parameter:value})).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{parameter}={value}: {body}"
        );
        assert!(
            body["message"].as_str().unwrap().contains(parameter),
            "{body}"
        );
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn geo_param_errors_also_cover_encoded_params_and_get_queries() {
    let (_root, state, router) = fixture().await;
    for parameter in [
        "aroundLatLng",
        "insideBoundingBox",
        "insidePolygon",
        "aroundRadius",
    ] {
        let mut encoded = url::form_urlencoded::Serializer::new(String::new());
        if parameter == "aroundRadius" {
            encoded.append_pair("aroundLatLng", "0,0");
        }
        let params = encoded.append_pair(parameter, "invalid").finish();
        let (status, body) = query(&router, json!({"params":params})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{parameter}: {body}");
        assert!(body["message"].as_str().unwrap().contains(parameter));
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/1/indexes/geo-params?{params}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{parameter}");
        assert!(body_json(response).await["message"]
            .as_str()
            .unwrap()
            .contains(parameter));
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn geo_param_errors_boxes_are_nonwrapping_in_both_corner_orders() {
    let (_root, state, router) = fixture().await;
    for (shape, expected) in [
        (json!([10, 170, -10, -170]), vec!["middle"]),
        (json!([-10, -170, 10, 170]), vec!["middle"]),
        (json!([10, 105, -10, -105]), vec!["middle"]),
        (json!([-10, -105, 10, 105]), vec!["middle"]),
        (json!("10,170,-10,-170"), vec!["middle"]),
        (
            json!([[10, 170, -10, 180], [10, -180, -10, -170]]),
            vec!["east", "west"],
        ),
        (
            json!([[-10, 180, 10, 170], [-10, -170, 10, -180]]),
            vec!["east", "west"],
        ),
    ] {
        let (status, body) = query(&router, json!({"insideBoundingBox":shape})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let ids: std::collections::BTreeSet<_> = body["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["objectID"].as_str().unwrap())
            .collect();
        assert_eq!(ids, expected.into_iter().collect(), "{shape}: {body}");
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn geo_param_errors_preserve_null_and_empty_defaults() {
    let (_root, state, router) = fixture().await;
    for (parameter, value) in [
        ("aroundLatLng", Value::Null),
        ("aroundLatLng", json!("")),
        ("insideBoundingBox", Value::Null),
        ("insideBoundingBox", json!([])),
        ("insideBoundingBox", json!("")),
        ("insidePolygon", Value::Null),
        ("insidePolygon", json!([])),
        ("insidePolygon", json!("")),
        ("aroundRadius", Value::Null),
        ("aroundPrecision", Value::Null),
        ("aroundPrecision", json!([])),
        ("minimumAroundRadius", Value::Null),
        ("aroundLatLngViaIP", Value::Null),
        ("aroundLatLngViaIP", json!(false)),
    ] {
        let (status, body) = query(&router, json!({parameter:value})).await;
        assert_eq!(status, StatusCode::OK, "{parameter}={value}: {body}");
        assert_eq!(
            body["nbHits"], 4,
            "cleared geometry must preserve unfiltered records"
        );
    }
    for parameter in ["insideBoundingBox", "insidePolygon"] {
        for value in [Value::Null, json!([]), json!("")] {
            let (status, body) = query(
                &router,
                json!({parameter:value,"aroundLatLng":"0,0","aroundRadius":1000}),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{parameter}={value}: {body}");
            assert_eq!(
                body["nbHits"], 1,
                "an unset shape must not suppress the active center"
            );
            assert_eq!(body["hits"][0]["objectID"], "middle");
        }
    }
    for (parameter, raw) in [
        ("aroundLatLng", ""),
        ("insideBoundingBox", "null"),
        ("insideBoundingBox", "[]"),
        ("insideBoundingBox", ""),
        ("insidePolygon", "null"),
        ("insidePolygon", "[]"),
        ("insidePolygon", ""),
        ("aroundRadius", "null"),
        ("aroundPrecision", "null"),
        ("aroundPrecision", "[]"),
        ("minimumAroundRadius", ""),
        ("aroundLatLngViaIP", ""),
    ] {
        let params = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(parameter, raw)
            .finish();
        let (status, body) = query(&router, json!({"params":params})).await;
        assert_eq!(status, StatusCode::OK, "{parameter}={raw}: {body}");
        assert_eq!(body["nbHits"], 4);
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn geo_param_errors_radius_is_a_positive_integer_or_all() {
    let (_root, state, router) = fixture().await;
    for radius in [
        json!("1000"),
        json!(-1),
        json!(1.5),
        json!(0),
        json!(""),
        json!("bad"),
        json!(true),
        json!([]),
        json!({}),
        json!(1000.0),
    ] {
        let (status, body) =
            query(&router, json!({"aroundLatLng":"0,0","aroundRadius":radius})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{radius}: {body}");
        assert!(body["message"].as_str().unwrap().contains("aroundRadius"));
    }
    for (radius, count) in [(json!(1), 1), (json!("all"), 3), (Value::Null, 3)] {
        let (status, body) =
            query(&router, json!({"aroundLatLng":"0,0","aroundRadius":radius})).await;
        assert_eq!(status, StatusCode::OK, "{radius}: {body}");
        assert_eq!(body["nbHits"], count);
    }
    // A supplied value must satisfy its type/range even if geometry won't use it.
    for request in [
        json!({"aroundRadius":"ignored"}),
        json!({"insideBoundingBox":[1,-1,-1,1],"aroundLatLng":"ignored","aroundRadius":"ignored"}),
    ] {
        let (status, body) = query(&router, request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body["message"].as_str().unwrap().contains("aroundRadius"));
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn geo_param_errors_preserve_valid_shapes_and_documented_precedence() {
    let (_root, state, router) = fixture().await;
    for request in [
        json!({"aroundLatLng":"0,0","aroundRadius":1000}),
        json!({"insideBoundingBox":[10,-10,-10,10]}),
        json!({"insideBoundingBox":[-10,10,10,-10]}),
        json!({"insideBoundingBox":[[10,-10,-10,10]]}),
        json!({"insidePolygon":[-10,-10,10,-10,10,10,-10,10]}),
        json!({"insidePolygon":[[-10,-10,10,-10,10,10,-10,10]]}),
        json!({"insideBoundingBox":[10,-10,-10,10],"aroundLatLng":"ignored","insidePolygon":"ignored"}),
        json!({"insidePolygon":[-10,-10,10,-10,10,10,-10,10],"aroundLatLng":"ignored"}),
    ] {
        let (status, body) = query(&router, request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{request}: {body}");
        assert_eq!(
            body["hits"].as_array().unwrap().len(),
            1,
            "{request}: {body}"
        );
        assert_eq!(body["hits"][0]["objectID"], "middle");
    }
    state.manager.graceful_shutdown().await;
}

#[test]
fn geo_param_errors_cleared_anchors_allow_ip_center_resolution() {
    for request in [
        json!({"aroundLatLngViaIP":true,"aroundLatLng":""}),
        json!({"aroundLatLngViaIP":true,"insideBoundingBox":null}),
        json!({"aroundLatLngViaIP":true,"insideBoundingBox":[]}),
        json!({"aroundLatLngViaIP":true,"insidePolygon":null}),
        json!({"aroundLatLngViaIP":true,"insidePolygon":[]}),
    ] {
        let parsed: crate::dto::SearchRequest = serde_json::from_value(request.clone()).unwrap();
        assert!(
            should_resolve_around_lat_lng_via_ip(&parsed),
            "unset anchors cannot block IP resolution: {request}"
        );
    }
}
