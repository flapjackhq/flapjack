use super::*;

async fn fixture() -> (TempDir, Arc<AppState>, Router) {
    let tmp = TempDir::new().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&tmp)
        .with_analytics()
        .with_experiments()
        .build_shared();
    state.manager.create_tenant("bags").unwrap();
    let mut synonyms = flapjack::index::synonyms::SynonymStore::new();
    synonyms.insert(
        serde_json::from_value(json!({
            "objectID":"bags", "type":"synonym", "synonyms":["rucksack", "backpack"]
        }))
        .unwrap(),
    );
    synonyms
        .save(tmp.path().join("bags/synonyms.json"))
        .unwrap();
    let mut rules = flapjack::index::rules::RuleStore::new();
    for (context, name, enabled) in [
        ("synonyms", "synonyms", false),
        ("enableSynonyms", "enableSynonyms", false),
        ("enabled", "synonyms", true),
    ] {
        rules.insert(
            serde_json::from_value(json!({
            "objectID":context, "conditions":[{"context":context}],
            "consequence":{"params":{name:enabled}}
            }))
            .unwrap(),
        );
    }
    rules.save(&tmp.path().join("bags/rules.json")).unwrap();
    state
        .manager
        .add_documents_sync(
            "bags",
            [
                json!({"objectID":"pack", "title":"backpack"}),
                json!({"objectID":"pack-2", "title":"backpack"}),
                json!({"objectID":"decoy", "title":"chair"}),
            ]
            .iter()
            .map(|doc| Document::from_json(doc).unwrap())
            .collect(),
        )
        .await
        .unwrap();
    let app = search_router(Arc::clone(&state)).merge(batch_router(Arc::clone(&state)));
    (tmp, state, app)
}

async fn expect_ids(response: axum::http::Response<Body>, expected: &[&str], case: &str) {
    assert_eq!(response.status(), StatusCode::OK, "{case}");
    let body = body_json(response).await;
    assert_eq!(hit_ids(&body), expected, "{case}: {body}");
}

#[tokio::test]
async fn synonyms_parameter_experiment_override_controls_real_matches() {
    for name in ["enableSynonyms", "synonyms"] {
        let (_tmp, state, app) = fixture().await;
        expect_ids(
            post_search(
                &app,
                "bags",
                json!({"query":"rucksack", "typoTolerance":false}),
                None,
            )
            .await,
            &["pack-2", "pack"],
            "no experiment",
        )
        .await;
        let mut experiment = mode_a_experiment("synonym-override", "bags");
        experiment.variant.query_overrides =
            Some(serde_json::from_value(json!({name:false})).unwrap());
        let token = find_user_token_for_arm(&experiment, "variant");
        let store = state.experiment_store.as_ref().unwrap();
        store.create(experiment).unwrap();
        store.start("synonym-override").unwrap();
        let response = post_search(
            &app,
            "bags",
            json!({"query":"rucksack", "typoTolerance":false, "userToken":token}),
            None,
        )
        .await;
        expect_ids(response, &[], name).await;
    }
}

#[tokio::test]
async fn synonyms_parameter_json_and_params_control_real_matches() {
    let (_tmp, _state, app) = fixture().await;
    for (extra, expected) in [
        (json!({}), vec!["pack-2", "pack"]),
        (json!({"synonyms":true}), vec!["pack-2", "pack"]),
        (json!({"synonyms":false}), vec![]),
        (json!({"enableSynonyms":false}), vec![]),
        (json!({"params":"synonyms=false"}), vec![]),
        (
            json!({"synonyms":true,"params":"enableSynonyms=false"}),
            vec![],
        ),
        (
            json!({"enableSynonyms":false,"params":"synonyms=true"}),
            vec!["pack-2", "pack"],
        ),
        (
            json!({"params":"synonyms=true&enableSynonyms=false"}),
            vec![],
        ),
        (
            json!({"params":"enableSynonyms=false&synonyms=true"}),
            vec!["pack-2", "pack"],
        ),
    ] {
        let mut request = json!({"query":"rucksack", "typoTolerance":false});
        request
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        expect_ids(
            post_search(&app, "bags", request, None).await,
            &expected,
            &extra.to_string(),
        )
        .await;
    }
    let response = post_search(
        &app,
        "bags",
        json!({
            "query":"rucksack", "synonyms":false,"enableSynonyms":true
        }),
        None,
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "both JSON names are ambiguous"
    );
}

#[tokio::test]
async fn synonyms_parameter_get_and_multi_query_control_real_matches() {
    let (_tmp, _state, app) = fixture().await;
    for (params, expected) in [
        ("", vec!["pack-2", "pack"]),
        ("&synonyms=false", vec![]),
        ("&enableSynonyms=false", vec![]),
    ] {
        expect_ids(
            get_search(
                &app,
                &format!("/1/indexes/bags?query=rucksack&typoTolerance=false{params}"),
            )
            .await,
            &expected,
            params,
        )
        .await;
    }
    let response = post_batch_search(
        &app,
        json!({"requests":[
            {"indexName":"bags", "query":"rucksack", "typoTolerance":false, "synonyms":false},
            {"indexName":"bags", "params":"query=rucksack&typoTolerance=false&synonyms=false"},
            {"indexName":"bags", "query":"rucksack", "typoTolerance":false}
        ]}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    for (i, expected) in [vec![], vec![], vec!["pack-2", "pack"]].iter().enumerate() {
        assert_eq!(
            hit_ids(&body["results"][i]),
            *expected,
            "multi-query {i}: {body}"
        );
    }
}

#[tokio::test]
async fn synonyms_parameter_rule_consequences_control_real_matches() {
    let (_tmp, state, app) = fixture().await;
    for name in ["synonyms", "enableSynonyms"] {
        expect_ids(
            post_search(
                &app,
                "bags",
                json!({
                    "query":"rucksack", "typoTolerance":false, "ruleContexts":[name]
                }),
                None,
            )
            .await,
            &[],
            name,
        )
        .await;
    }
    let response = post_search(
        &app,
        "bags",
        json!({
            "query":"rucksack", "typoTolerance":false, "synonyms":false,
            "ruleContexts":["enabled"]
        }),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(hit_ids(&body), ["pack-2", "pack"]);
    assert_eq!(
        body["hits"][0]["_highlightResult"]["title"]["value"],
        "<em>backpack</em>"
    );

    state
        .manager
        .add_documents_sync(
            "bags",
            vec![Document::from_json(&json!({
                "objectID":"native", "title":"rucksack", "detail":"backpack"
            }))
            .unwrap()],
        )
        .await
        .unwrap();
    let response = post_search(
        &app,
        "bags",
        json!({
            "query":"rucksack", "typoTolerance":false, "ruleContexts":["synonyms"]
        }),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(hit_ids(&body), ["native"]);
    assert_eq!(
        body["hits"][0]["_highlightResult"]["detail"]["value"],
        "backpack"
    );
}

#[tokio::test]
async fn synonyms_parameter_saved_key_overrides_request() {
    let (tmp, state, _app) = fixture().await;
    let store = Arc::new(crate::auth::KeyStore::load_or_create(
        tmp.path(),
        "bags-test-admin",
    ));
    let template = store
        .list_all()
        .into_iter()
        .find(|key| key.description == "Default Search API Key")
        .unwrap();
    let app = crate::test_helpers::build_test_router_for_state(
        state,
        &tmp,
        Some(Arc::clone(&store)),
        tmp.path(),
    );
    for name in ["synonyms", "enableSynonyms"] {
        let mut parent = template.clone();
        parent.query_parameters = format!("{name}=false");
        parent.indexes = vec!["bags".into()];
        let (_, plain) = store.create_key(parent);
        let request = Request::builder()
            .method(Method::POST)
            .uri("/1/indexes/bags/query")
            .header("content-type", "application/json")
            .header("x-algolia-application-id", "bags-test")
            .header("x-algolia-api-key", &plain)
            .body(Body::from(
                json!({"query":"rucksack", "typoTolerance":false, "synonyms":true}).to_string(),
            ))
            .unwrap();
        expect_ids(app.clone().oneshot(request).await.unwrap(), &[], name).await;
        let request = Request::builder()
            .method(Method::GET)
            .uri("/1/indexes/bags/pack")
            .header("x-algolia-application-id", "bags-test")
            .header("x-algolia-api-key", &plain)
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{name} also permits record reads"
        );
        assert_eq!(body_json(response).await["objectID"], "pack");
    }
}

fn authenticated_router(
    tmp: &TempDir,
    state: Arc<AppState>,
    params: &str,
    signed: bool,
) -> (Router, String) {
    let store = Arc::new(crate::auth::KeyStore::load_or_create(
        tmp.path(),
        "bags-test-admin",
    ));
    let mut parent = store
        .list_all()
        .into_iter()
        .find(|key| key.description == "Default Search API Key")
        .unwrap();
    let key = if signed {
        crate::auth::generate_secured_api_key(
            parent.hmac_key.as_ref().unwrap(),
            &format!("{params}&validUntil=9999999999"),
        )
    } else {
        parent.query_parameters = params.to_owned();
        store.create_key(parent).1
    };
    (
        crate::test_helpers::build_test_router_for_state(state, tmp, Some(store), tmp.path()),
        key,
    )
}

async fn authenticated_search(app: &Router, key: &str, body: Value) -> axum::http::Response<Body> {
    app.clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/1/indexes/bags/query")
                .header("content-type", "application/json")
                .header("x-algolia-application-id", "bags-test")
                .header("x-algolia-api-key", key)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

fn assert_synonyms_echo(body: &Value, enabled: bool) {
    let pairs: Vec<_> = url::form_urlencoded::parse(body["params"].as_str().unwrap().as_bytes())
        .filter(|(name, _)| name == "synonyms" || name == "enableSynonyms")
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    assert_eq!(
        pairs,
        [("synonyms".into(), enabled.to_string())],
        "synonyms echo"
    );
}

async fn key_overrides_other_synonyms(experiment: bool) {
    for signed in [false, true] {
        for name in ["synonyms", "enableSynonyms"] {
            for enabled in [false, true] {
                let (tmp, state, _app) = fixture().await;
                state
                    .manager
                    .add_documents_sync(
                        "bags",
                        vec![Document::from_json(&json!({
                            "objectID":"native", "title":"rucksack", "detail":"backpack"
                        }))
                        .unwrap()],
                    )
                    .await
                    .unwrap();
                let mut request =
                    json!({"query":"rucksack", "typoTolerance":false, "synonyms":!enabled});
                if experiment {
                    let mut test = mode_a_experiment("bound-synonyms", "bags");
                    test.variant.query_overrides =
                        Some(serde_json::from_value(json!({name:!enabled})).unwrap());
                    request["userToken"] = json!(find_user_token_for_arm(&test, "variant"));
                    let store = state.experiment_store.as_ref().unwrap();
                    store.create(test).unwrap();
                    store.start("bound-synonyms").unwrap();
                } else {
                    request["ruleContexts"] = json!([if enabled { "synonyms" } else { "enabled" }]);
                }
                let (app, key) =
                    authenticated_router(&tmp, state, &format!("{name}={enabled}"), signed);
                let response = authenticated_search(&app, &key, request).await;
                assert_eq!(response.status(), StatusCode::OK);
                let body = body_json(response).await;
                let mut ids = hit_ids(&body);
                ids.sort();
                let expected = if enabled {
                    vec!["native", "pack", "pack-2"]
                } else {
                    vec!["native"]
                };
                assert_eq!(
                    ids, expected,
                    "key wins: signed={signed}, {name}={enabled}, experiment={experiment}"
                );
                let native = body["hits"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|hit| hit["objectID"] == "native")
                    .unwrap();
                assert_eq!(
                    native["_highlightResult"]["detail"]["value"],
                    if enabled {
                        "<em>backpack</em>"
                    } else {
                        "backpack"
                    },
                    "key controls highlighting"
                );
                assert_synonyms_echo(&body, enabled);
            }
        }
    }
}

#[tokio::test]
async fn synonyms_parameter_key_wins_over_context_rule() {
    key_overrides_other_synonyms(false).await;
}

#[tokio::test]
async fn synonyms_parameter_key_wins_over_experiment() {
    key_overrides_other_synonyms(true).await;
}

#[tokio::test]
async fn synonyms_parameter_signed_key_rejects_repeated_aliases() {
    for params in [
        "synonyms=false&enableSynonyms=true",
        "enableSynonyms=false&synonyms=true",
        "synonyms=false&synonyms=true",
        "enableSynonyms=false&enableSynonyms=true",
    ] {
        let (tmp, state, _app) = fixture().await;
        let (app, key) = authenticated_router(&tmp, state, params, true);
        let response = authenticated_search(
            &app,
            &key,
            json!({"query":"rucksack","typoTolerance":false}),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "duplicate synonym key parameters must be refused: {params}"
        );
    }
    for name in ["synonyms", "enableSynonyms"] {
        let (tmp, state, _app) = fixture().await;
        let (app, key) = authenticated_router(&tmp, state, &format!("{name}=false"), true);
        expect_ids(
            authenticated_search(
                &app,
                &key,
                json!({"query":"rucksack","typoTolerance":false}),
            )
            .await,
            &[],
            name,
        )
        .await;
    }
}

fn virtual_synonym_view(state: &Arc<AppState>, primary: &str, view: &str) {
    assert!(state.manager.ha_log().is_none());
    let mut settings = state
        .manager
        .get_settings(primary)
        .map(|settings| settings.as_ref().clone())
        .unwrap_or_default();
    settings.replicas = Some(vec![format!("virtual({view})")]);
    save_index_settings(state, primary, &settings);
    crate::handlers::replicas::persist_replica_primary_links(
        state,
        primary,
        &[flapjack::index::replica::ReplicaEntry::Virtual(
            view.to_string(),
        )],
    )
    .unwrap();
    assert!(!state
        .manager
        .base_path
        .join(view)
        .join("meta.json")
        .exists());
    assert!(!state
        .manager
        .base_path
        .join(view)
        .join("synonyms.json")
        .exists());
}

#[tokio::test]
async fn synonyms_parameter_virtual_replica_highlights_from_physical_dictionary_without_ha() {
    let (_tmp, state, app) = fixture().await;
    virtual_synonym_view(&state, "bags", "bags_view");
    let response = post_search(
        &app,
        "bags_view",
        json!({"query":"rucksack","typoTolerance":false,"synonyms":true}),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(hit_ids(&body), ["pack-2", "pack"]);
    for hit in body["hits"].as_array().unwrap() {
        assert_eq!(
            hit["_highlightResult"]["title"]["value"], "<em>backpack</em>",
            "virtual replica must highlight using its physical dictionary: {hit}"
        );
    }
}

#[tokio::test]
async fn synonyms_parameter_params_echo_replays_matching_and_order() {
    let (_tmp, _state, app) = fixture().await;
    for name in ["synonyms", "enableSynonyms"] {
        for (requested, context, effective) in [
            (false, None, false),
            (true, None, true),
            (false, Some("enabled"), true),
            (true, Some("synonyms"), false),
        ] {
            let mut request = json!({"query":"rucksack","typoTolerance":false,name:requested});
            if let Some(context) = context {
                request["ruleContexts"] = json!([context]);
            }
            let response = post_search(&app, "bags", request, None).await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = body_json(response).await;
            let expected = if effective {
                vec!["pack-2", "pack"]
            } else {
                vec![]
            };
            assert_eq!(hit_ids(&body), expected, "rule/request ordered hits");
            assert_synonyms_echo(&body, effective);
            let replay = post_search(&app, "bags", json!({"params":body["params"]}), None).await;
            assert_eq!(replay.status(), StatusCode::OK);
            assert_eq!(
                hit_ids(&body_json(replay).await),
                expected,
                "echo replays ordered hits"
            );
        }
    }
}

#[tokio::test]
async fn synonyms_parameter_interleaving_uses_each_arms_setting_and_store() {
    let mut failures = Vec::new();
    for variant_enabled in [true, false] {
        let (tmp, state, _app) = fixture().await;
        state.manager.create_tenant("bags_variant").unwrap();
        let word = if variant_enabled {
            "satchel"
        } else {
            "backpack"
        };
        let mut synonyms = flapjack::index::synonyms::SynonymStore::new();
        synonyms.insert(
            serde_json::from_value(
                json!({"objectID":"variant","type":"synonym","synonyms":["rucksack",word]}),
            )
            .unwrap(),
        );
        synonyms
            .save(tmp.path().join("bags_variant/synonyms.json"))
            .unwrap();
        let records = if variant_enabled {
            vec![
                json!({"objectID":"variant-1","title":word}),
                json!({"objectID":"variant-2","title":word}),
            ]
        } else {
            let mut rules = flapjack::index::rules::RuleStore::new();
            rules.insert(serde_json::from_value(json!({"objectID":"off","conditions":[{"context":"enabled"}],"consequence":{"params":{"synonyms":false}}})).unwrap());
            rules
                .save(&tmp.path().join("bags_variant/rules.json"))
                .unwrap();
            vec![json!({"objectID":"variant","title":"rucksack","detail":word})]
        };
        state
            .manager
            .add_documents_sync(
                "bags_variant",
                records
                    .iter()
                    .map(|record| Document::from_json(record).unwrap())
                    .collect(),
            )
            .await
            .unwrap();
        if variant_enabled {
            state.manager.add_documents_sync(
                "bags",
                vec![Document::from_json(&json!({"objectID":"control-native","title":"rucksack","detail":"backpack"})).unwrap()],
            ).await.unwrap();
        }
        virtual_synonym_view(&state, "bags", "bags_view");
        virtual_synonym_view(&state, "bags_variant", "variant_view");
        let store = state.experiment_store.as_ref().unwrap();
        store
            .create(interleaving_experiment(
                "synonym-arms",
                "bags_view",
                "variant_view",
            ))
            .unwrap();
        store.start("synonym-arms").unwrap();
        let app = search_router(state);
        let response = post_search(&app, "bags_view", json!({"query":"rucksack","typoTolerance":false,"ruleContexts":[if variant_enabled {"synonyms"} else {"enabled"}]}), None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let mut ids = hit_ids(&body);
        ids.sort();
        assert_eq!(
            ids,
            if variant_enabled {
                vec!["control-native", "variant-1", "variant-2"]
            } else {
                vec!["pack", "pack-2", "variant"]
            }
        );
        for hit in body["hits"].as_array().unwrap() {
            let id = hit["objectID"].as_str().unwrap();
            let variant = id.starts_with("variant");
            assert_eq!(
                body["interleavedTeams"][id],
                if variant { "variant" } else { "control" }
            );
            let (field, expected) = if variant != variant_enabled {
                ("detail", "backpack")
            } else if variant {
                ("title", "<em>satchel</em>")
            } else {
                ("title", "<em>backpack</em>")
            };
            if hit["_highlightResult"][field]["value"] != expected {
                failures.push(format!(
                    "variant_enabled={variant_enabled}, {id}: {} expected {expected}",
                    hit["_highlightResult"][field]["value"]
                ));
            }
        }
    }
    assert!(failures.is_empty(), "per-arm highlights: {failures:?}");
}
