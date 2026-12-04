use super::*;

async fn replica_fixture(tmp: &TempDir, ha: bool, physical: bool) -> Arc<AppState> {
    let state = fixture(tmp);
    let mut source = (*state.manager.get_settings("keys").unwrap()).clone();
    source.unretrievable_attributes = Some(vec!["cost".into(), "primarySecret".into()]);
    source
        .attributes_for_faceting
        .push("searchable(primarySecret)".into());
    source.replicas = Some(vec![if ha || physical {
        "view".into()
    } else {
        "virtual(view)".into()
    }]);
    let mut view = source.clone();
    view.primary = Some("keys".into());
    view.replicas = None;
    view.unretrievable_attributes = Some(vec!["viewSecret".into()]);
    if ha {
        source.ha_replica_settings = Some(BTreeMap::from([("view".into(), view.clone())]));
    }
    save_index_settings(&state, "keys", &source);
    if physical {
        state.manager.create_tenant("view").unwrap();
    } else {
        std::fs::create_dir_all(tmp.path().join("view")).unwrap();
    }
    save_index_settings(&state, "view", &view);
    let mut doc = Document::from_json(
        &json!({"objectID":"a","title":"trail","cost":42,"viewSecret":"private","public":"kept","primarySecret":"hidden trail"}),
    )
    .unwrap();
    doc.fields.insert(
        "primarySecret".into(),
        FieldValue::Facet("hidden trail".into()),
    );
    state
        .manager
        .add_documents_sync("keys", vec![doc.clone()])
        .await
        .unwrap();
    if physical {
        state
            .manager
            .add_documents_sync("view", vec![doc])
            .await
            .unwrap();
    }
    if ha {
        let config = flapjack::index::ha_log::HaLogConfig::from_env()
            .unwrap()
            .unwrap();
        state.manager.enable_ha_log(config).await.unwrap();
        assert!(state.manager.ha_log().is_some());
    }
    state
}

fn read_routes() -> Vec<(&'static str, Option<Value>)> {
    vec![
        ("/1/indexes/view/query", Some(json!({"query":"trail"}))),
        ("/1/indexes/view?query=trail", None),
        (
            "/1/indexes/*/queries",
            Some(json!({"requests":[{"indexName":"view","query":"trail"}]})),
        ),
        ("/1/indexes/view/browse", Some(json!({}))),
        ("/1/indexes/view/a", None),
        (
            "/1/indexes/*/objects",
            Some(json!({"requests":[{"indexName":"view","objectID":"a"}]})),
        ),
    ]
}

async fn check_replica_routes(ha: bool, physical: bool) {
    let mut failed = Vec::new();
    let mut checked = 0;
    for (position, (path, body)) in read_routes().into_iter().enumerate() {
        // Ordinary virtual replicas expose search; their direct record routes
        // are not aliases. Physical ordinary replicas own their records.
        if !ha && !physical && position >= 3 {
            continue;
        }
        let tmp = TempDir::new().unwrap();
        let state = replica_fixture(&tmp, ha, physical).await;
        let app = router(Arc::clone(&state));
        let control = call(&app, path, body.clone(), &[]).await;
        assert_eq!(control.status(), StatusCode::OK, "control {path}");
        let control = body_json(control).await;
        assert_eq!(ids(&control), vec!["a"], "control {path}: {control}");
        assert_eq!(records(&control)[0]["cost"], 42);
        assert_eq!(records(&control)[0]["viewSecret"], "private");
        let response = call(&app, path, body, &[(HIDE, "true".into())]).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        ack(&response, "hide-unretrievable");
        let body = body_json(response).await;
        assert_eq!(ids(&body), vec!["a"]);
        for hit in records(&body) {
            if hit.get("viewSecret").is_some()
                || hit.get("cost").is_some()
                || hit.get("primarySecret").is_some()
            {
                failed.push(path.to_owned());
            }
            assert_eq!(hit["public"], "kept");
        }
        checked += 1;
        state.manager.graceful_shutdown().await;
    }
    assert!(
        failed.is_empty(),
        "replica policies not both applied: {failed:?}"
    );
    assert_eq!(checked, if ha || physical { 6 } else { 3 });
    if ha {
        println!("HA policy fixture checked {checked} routes");
    }
}

#[tokio::test]
async fn key_header_virtual_replica_uses_both_settings_policies() {
    check_replica_routes(false, false).await;
}

#[tokio::test]
async fn key_header_physical_replica_uses_both_policies_on_every_route() {
    check_replica_routes(false, true).await;
}

#[test]
fn key_header_ha_replica_uses_both_policies_on_every_route() {
    let module = module_path!().split_once("::").unwrap().1;
    let child = format!("{module}::key_header_ha_replica_child");
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    for (key, _) in std::env::vars_os() {
        if key
            .to_str()
            .is_some_and(|key| key.starts_with("FLAPJACK_") || key.starts_with("AWS_"))
        {
            command.env_remove(key);
        }
    }
    let output = command
        .args(["--exact", &child, "--ignored", "--nocapture"])
        .env("FJ_KEY_POLICY_HA_CHILD", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("HA policy fixture checked 6 routes"),
        "all six HA cases must execute"
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("HA policy errors checked 12 cases"),
        "each policy error on each HA route must execute"
    );
}

#[tokio::test]
#[ignore = "invoked by isolated parent so HA environment cannot affect other tests"]
async fn key_header_ha_replica_child() {
    assert_eq!(std::env::var("FJ_KEY_POLICY_HA_CHILD").as_deref(), Ok("1"));
    for (key, value) in [
        ("FLAPJACK_HA_S3_LOG", "1"),
        ("FLAPJACK_S3_BUCKET", "policy-fixture"),
        ("FLAPJACK_S3_REGION", "us-east-1"),
        ("FLAPJACK_S3_ENDPOINT", "http://127.0.0.1:9"),
        ("FLAPJACK_HA_INDEX_IDENTITIES", "{}"),
        ("AWS_ACCESS_KEY_ID", "local-test"),
        ("AWS_SECRET_ACCESS_KEY", "local-test"),
    ] {
        std::env::set_var(key, value);
    }
    std::env::remove_var("AWS_SESSION_TOKEN");
    std::env::remove_var("AWS_SECURITY_TOKEN");
    check_replica_routes(true, false).await;
    check_replica_policy_failures(true, false).await;
}

async fn check_replica_policy_failures(ha: bool, physical: bool) {
    let mut checked = 0;
    for (position, (path, body)) in read_routes().into_iter().enumerate() {
        if !ha && !physical && position >= 3 {
            continue;
        }
        for bad_index in ["keys", "view"] {
            let tmp = TempDir::new().unwrap();
            let state = replica_fixture(&tmp, ha, physical).await;
            let app = router(Arc::clone(&state));
            let control = body_json(call(&app, path, body.clone(), &[]).await).await;
            assert_eq!(ids(&control), vec!["a"]);
            std::fs::write(tmp.path().join(bad_index).join("settings.json"), "{invalid").unwrap();
            state.manager.invalidate_settings_cache(bad_index);
            let response = call(&app, path, body.clone(), &[(HIDE, "true".into())]).await;
            assert!(
                response.status().is_server_error(),
                "{path} {bad_index}: {}",
                response.status()
            );
            assert!(!response.headers().contains_key(APPLIED));
            state.manager.graceful_shutdown().await;
            checked += 1;
        }
    }
    assert_eq!(checked, if ha || physical { 12 } else { 6 });
    if ha {
        println!("HA policy errors checked {checked} cases");
    }
}

#[tokio::test]
async fn key_header_virtual_replica_source_policy_read_failure_is_5xx() {
    check_replica_policy_failures(false, false).await;
}

#[tokio::test]
async fn key_header_physical_replica_policy_read_failure_is_5xx() {
    check_replica_policy_failures(false, true).await;
}

#[tokio::test]
async fn key_header_invalid_primary_link_is_a_configuration_failure() {
    let tmp = TempDir::new().unwrap();
    let state = replica_fixture(&tmp, false, true).await;
    let mut settings = (*state.manager.get_settings("view").unwrap()).clone();
    settings.primary = Some("../other".into());
    save_index_settings(&state, "view", &settings);
    let app = router(Arc::clone(&state));
    let control = call(&app, "/1/indexes/view/a", None, &[]).await;
    assert_eq!(control.status(), StatusCode::OK);
    assert_eq!(body_json(control).await["cost"], 42);
    let response = call(&app, "/1/indexes/view/a", None, &[(HIDE, "true".into())]).await;
    assert!(response.status().is_server_error());
    assert!(!response.headers().contains_key(APPLIED));
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn key_header_hidden_geoloc_removes_matched_coordinates() {
    for hidden in ["_geoloc", "_geoloc.lat", "_geoloc.lng"] {
        let tmp = TempDir::new().unwrap();
        let state = fixture(&tmp);
        save_index_settings(
            &state,
            "keys",
            &flapjack::index::settings::IndexSettings {
                unretrievable_attributes: Some(vec![hidden.into()]),
                ..Default::default()
            },
        );
        state
            .manager
            .add_documents_sync(
                "keys",
                vec![Document::from_json(
                    &json!({"objectID":"place","title":"place","_geoloc":{"lat":48.85,"lng":2.35}}),
                )
                .unwrap()],
            )
            .await
            .unwrap();
        let app = router(Arc::clone(&state));
        let query = json!({"aroundLatLng":"48.85,2.35","getRankingInfo":true});
        for (path, request) in [
            ("/1/indexes/keys/query", query.clone()),
            (
                "/1/indexes/*/queries",
                json!({"requests":[{"indexName":"keys","aroundLatLng":"48.85,2.35","getRankingInfo":true}]}),
            ),
        ] {
            let control = body_json(call(&app, path, Some(request.clone()), &[]).await).await;
            assert_eq!(ids(&control), vec!["place"]);
            assert_eq!(
                records(&control)[0]["_rankingInfo"]["matchedGeoLocation"]["lat"],
                48.85
            );
            let response = call(&app, path, Some(request), &[(HIDE, "true".into())]).await;
            assert_eq!(response.status(), StatusCode::OK);
            ack(&response, "hide-unretrievable");
            let body = body_json(response).await;
            let hit = records(&body)[0];
            assert!(
                hit["_rankingInfo"].get("matchedGeoLocation").is_none(),
                "{hidden} {path}: {hit}"
            );
            if hidden == "_geoloc" {
                assert!(hit.get("_geoloc").is_none());
            } else {
                assert!(hit["_geoloc"]
                    .get(hidden.split('.').nth(1).unwrap())
                    .is_none());
            }
            assert!(hit["_rankingInfo"]["geoDistance"].is_number());
        }
        state.manager.graceful_shutdown().await;
    }
}

#[tokio::test]
async fn key_header_replica_projections_and_facets_keep_primary_policy() {
    for physical in [false, true] {
        let tmp = TempDir::new().unwrap();
        let state = replica_fixture(&tmp, false, physical).await;
        let app = router(Arc::clone(&state));
        let query = json!({"query":"trail","attributesToHighlight":["primarySecret"],"attributesToSnippet":["primarySecret:5"]});
        let control =
            body_json(call(&app, "/1/indexes/view/query", Some(query.clone()), &[]).await).await;
        assert_eq!(ids(&control), vec!["a"]);
        for metadata in ["_highlightResult", "_snippetResult"] {
            assert!(
                control["hits"][0][metadata]["primarySecret"]["value"]
                    .as_str()
                    .is_some_and(|value| value.contains("hidden")),
                "{control}"
            );
        }
        let response = call(
            &app,
            "/1/indexes/view/query",
            Some(query),
            &[(HIDE, "true".into())],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        ack(&response, "hide-unretrievable");
        let body = body_json(response).await;
        assert_eq!(ids(&body), vec!["a"]);
        for metadata in ["_highlightResult", "_snippetResult"] {
            assert!(
                body["hits"][0][metadata].get("primarySecret").is_none(),
                "{body}"
            );
        }
        // Listed facet values/counts intentionally remain available.
        let facet = json!({"requests":[{"indexName":"view","type":"facet","facet":"primarySecret","facetQuery":"hidden"}]});
        let control =
            body_json(call(&app, "/1/indexes/*/queries", Some(facet.clone()), &[]).await).await;
        assert_eq!(
            control["results"][0]["facetHits"][0]["value"],
            "hidden trail"
        );
        assert_eq!(control["results"][0]["facetHits"][0]["count"], 1);
        let response = call(
            &app,
            "/1/indexes/*/queries",
            Some(facet.clone()),
            &[(HIDE, "true".into())],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        ack(&response, "hide-unretrievable");
        let body = body_json(response).await;
        assert_eq!(
            body["results"][0]["facetHits"],
            control["results"][0]["facetHits"]
        );
        for path in [
            "/1/indexes/view/facets/primarySecret/query",
            "/1/indexes/view/facets/primarySecret/searchForFacetValues",
        ] {
            let response = call(
                &app,
                path,
                Some(json!({"facetQuery":"hidden"})),
                &[(HIDE, "true".into())],
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                body_json(response).await["facetHits"],
                control["results"][0]["facetHits"]
            );
        }
        std::fs::write(tmp.path().join("keys/settings.json"), "{invalid").unwrap();
        state.manager.invalidate_settings_cache("keys");
        let response = call(
            &app,
            "/1/indexes/*/queries",
            Some(facet),
            &[(HIDE, "true".into())],
        )
        .await;
        assert!(response.status().is_server_error());
        assert!(!response.headers().contains_key(APPLIED));
        state.manager.graceful_shutdown().await;
    }
}

#[tokio::test]
async fn key_header_interleaving_batch_refusal_names_the_reason() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    seed(&state).await;
    state.manager.create_tenant("variant").unwrap();
    state
        .manager
        .add_documents_sync(
            "variant",
            vec![Document::from_json(&json!({"objectID":"v","title":"trail"})).unwrap()],
        )
        .await
        .unwrap();
    let store = state.experiment_store.as_ref().unwrap();
    store
        .create(interleaving_experiment("batch-arms", "keys", "variant"))
        .unwrap();
    store.start("batch-arms").unwrap();
    let app = router(state);
    let body = json!({"requests":[{"indexName":"keys","query":"trail"}]});
    let control = call(&app, "/1/indexes/*/queries", Some(body.clone()), &[]).await;
    assert_eq!(control.status(), StatusCode::OK);
    assert!(ids(&body_json(control).await).contains(&"v"));
    let response = call(
        &app,
        "/1/indexes/*/queries",
        Some(body),
        &[(HIDE, "true".into())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.headers().contains_key(APPLIED));
    assert_eq!(
        body_json(response).await["message"],
        "Hidden attributes are unavailable with interleaving"
    );
}

#[tokio::test]
async fn key_header_browse_continuation_keeps_redaction() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    seed(&state).await;
    let app = router(state);
    let first = call(
        &app,
        "/1/indexes/keys/browse",
        Some(json!({"hitsPerPage":1})),
        &[(HIDE, "true".into())],
    )
    .await;
    assert_eq!(first.status(), StatusCode::OK);
    ack(&first, "hide-unretrievable");
    let first = body_json(first).await;
    assert_eq!(records(&first).len(), 1);
    assert!(records(&first)[0].get("secret").is_none());
    let cursor = first["cursor"].as_str().expect("continuation cursor");
    let body = json!({"cursor":cursor});
    let control =
        body_json(call(&app, "/1/indexes/keys/browse", Some(body.clone()), &[]).await).await;
    assert_eq!(records(&control).len(), 1);
    assert_eq!(records(&control)[0]["secret"], "hidden trail");
    let next = call(
        &app,
        "/1/indexes/keys/browse",
        Some(body),
        &[(HIDE, "true".into())],
    )
    .await;
    assert_eq!(next.status(), StatusCode::OK);
    ack(&next, "hide-unretrievable");
    let next = body_json(next).await;
    assert_eq!(ids(&next), ids(&control));
    assert_ne!(ids(&next), ids(&first));
    assert!(records(&next)[0].get("secret").is_none());
    assert!(records(&next)[0]["profile"].get("email").is_none());
}

#[tokio::test]
async fn key_header_get_objects_checks_later_index_settings() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    seed(&state).await;
    state.manager.create_tenant("later").unwrap();
    save_index_settings(
        &state,
        "later",
        &flapjack::index::settings::IndexSettings {
            unretrievable_attributes: Some(vec!["laterSecret".into()]),
            ..Default::default()
        },
    );
    state
        .manager
        .add_documents_sync(
            "later",
            vec![Document::from_json(&json!({"objectID":"z","laterSecret":"private"})).unwrap()],
        )
        .await
        .unwrap();
    let app = router(Arc::clone(&state));
    let body = json!({"requests":[{"indexName":"keys","objectID":"a"},{"indexName":"later","objectID":"z"}]});
    let control =
        body_json(call(&app, "/1/indexes/*/objects", Some(body.clone()), &[]).await).await;
    assert_eq!(ids(&control), vec!["a", "z"]);
    assert_eq!(control["results"][1]["laterSecret"], "private");
    std::fs::write(tmp.path().join("later/settings.json"), "{invalid").unwrap();
    state.manager.invalidate_settings_cache("later");
    let response = call(
        &app,
        "/1/indexes/*/objects",
        Some(body),
        &[(HIDE, "true".into())],
    )
    .await;
    assert!(response.status().is_server_error());
    assert!(!response.headers().contains_key(APPLIED));
    assert!(body_json(response).await.get("results").is_none());
}

#[tokio::test]
async fn key_header_empty_hide_value_is_refused() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    seed(&state).await;
    let app = router(state);
    for (path, body) in [
        ("/1/indexes/keys/query", Some(json!({}))),
        ("/1/indexes/keys?query=trail", None),
        (
            "/1/indexes/*/queries",
            Some(json!({"requests":[{"indexName":"keys"}]})),
        ),
        ("/1/indexes/keys/browse", Some(json!({}))),
        ("/1/indexes/keys/a", None),
        (
            "/1/indexes/*/objects",
            Some(json!({"requests":[{"indexName":"keys","objectID":"a"}]})),
        ),
    ] {
        assert_eq!(
            call(&app, path, body.clone(), &[]).await.status(),
            StatusCode::OK,
            "valid control {path}"
        );
        let response = call(&app, path, body, &[(HIDE, String::new())]).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        assert!(!response.headers().contains_key(APPLIED));
    }
}

#[tokio::test]
async fn key_header_replica_link_without_forwarding_hides_source_cost() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    state
        .manager
        .add_documents_sync(
            "keys",
            vec![Document::from_json(&json!({"objectID":"a","title":"trail","cost":42})).unwrap()],
        )
        .await
        .unwrap();
    let settings = Router::new()
        .route(
            "/1/indexes/:indexName/settings",
            axum::routing::put(crate::handlers::settings::set_settings),
        )
        .with_state(Arc::clone(&state));
    let app = router(Arc::clone(&state)).merge(settings);
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/1/indexes/keys/settings")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"replicas":["virtual(api-view)"],"unretrievableAttributes":["cost"]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let task = body_json(response).await["taskID"]
        .as_u64()
        .unwrap()
        .to_string();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let status = state.manager.get_task(&task).unwrap().status;
            if status == flapjack::TaskStatus::Succeeded {
                break;
            }
            assert!(
                !matches!(&status, flapjack::TaskStatus::Failed(_)),
                "{status:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        !state
            .manager
            .try_get_settings("api-view")
            .unwrap()
            .unwrap()
            .unretrievable_attributes
            .as_ref()
            .is_some_and(|attrs| attrs.iter().any(|attr| attr == "cost")),
        "fixture requires separate source policy"
    );
    let control =
        body_json(call(&app, "/1/indexes/api-view/query", Some(json!({})), &[]).await).await;
    assert_eq!(ids(&control), vec!["a"]);
    assert_eq!(control["hits"][0]["cost"], 42);
    let response = call(
        &app,
        "/1/indexes/api-view/query",
        Some(json!({})),
        &[(HIDE, "true".into())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    ack(&response, "hide-unretrievable");
    let body = body_json(response).await;
    assert_eq!(ids(&body), vec!["a"]);
    assert!(body["hits"][0].get("cost").is_none());
}

#[tokio::test]
async fn key_header_routed_variant_keeps_named_index_policy() {
    let tmp = TempDir::new().unwrap();
    let state = fixture(&tmp);
    save_index_settings(
        &state,
        "keys",
        &flapjack::index::settings::IndexSettings {
            unretrievable_attributes: Some(vec!["cost".into()]),
            ..Default::default()
        },
    );
    state.manager.create_tenant("variant").unwrap();
    save_index_settings(
        &state,
        "variant",
        &flapjack::index::settings::IndexSettings {
            unretrievable_attributes: Some(vec!["viewSecret".into()]),
            ..Default::default()
        },
    );
    state
        .manager
        .add_documents_sync(
            "variant",
            vec![Document::from_json(
                &json!({"objectID":"v","title":"trail","cost":42,"viewSecret":"private"}),
            )
            .unwrap()],
        )
        .await
        .unwrap();
    let experiment = mode_b_experiment("routed-privacy", "keys", "variant");
    let token = find_user_token_for_arm(&experiment, "variant");
    let store = state.experiment_store.as_ref().unwrap();
    store.create(experiment).unwrap();
    store.start("routed-privacy").unwrap();
    let app = router(state);
    let request = json!({"query":"trail","userToken":token});
    let control =
        body_json(call(&app, "/1/indexes/keys/query", Some(request.clone()), &[]).await).await;
    assert_eq!(ids(&control), vec!["v"]);
    assert_eq!(control["hits"][0]["cost"], 42);
    assert_eq!(control["hits"][0]["viewSecret"], "private");
    let response = call(
        &app,
        "/1/indexes/keys/query",
        Some(request),
        &[(HIDE, "true".into())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    ack(&response, "hide-unretrievable");
    let body = body_json(response).await;
    assert_eq!(ids(&body), vec!["v"]);
    assert!(
        body["hits"][0].get("cost").is_none(),
        "named policy follows the routed read"
    );
    assert!(body["hits"][0].get("viewSecret").is_none());
}
