use super::*;
use axum::Json;

fn fixture(state: &Arc<AppState>, name: &str) {
    use flapjack::index::settings::IndexSettings;
    state.manager.create_tenant(name).unwrap();
    let settings: IndexSettings = serde_json::from_value(json!({
        "searchableAttributes":["title","second","third","fourth"],
        "attributesForFaceting":["brand","tenant"],"attributeForDistinct":"family",
        "customRanking":["desc(rank)"]
    }))
    .unwrap();
    save_index_settings(state, name, &settings);
    let index = state.manager.get_or_load(name).unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    let words = [
        "cedar", "amber", "maple", "linen", "cobalt", "velvet", "birch", "navy", "ocean",
    ];
    {
        let add = |row: Value| {
            let doc = Document::from_json(&row).unwrap();
            writer
                .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
                .unwrap();
        };
        // A large segment where both halves occur but the changed phrase is empty.
        for i in 0..4096 {
            add(
                json!({"objectID":format!("noise-{i}"),"title":format!("{} shoe copper rack",words.join(" ")),"brand":"noise","tenant":"allowed","rank":10000+i}),
            );
        }
    }
    writer.commit().unwrap();
    {
        let add = |row: Value| {
            let doc = Document::from_json(&row).unwrap();
            writer
                .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
                .unwrap();
        };
        for i in 0..12 {
            add(
                json!({"objectID":format!("hit-{i:02}"),"title":format!("{} shoe rack",words.join(" ")),"brand":if i%2==0 {"even"}else{"odd"},"family":i/2,"tenant":"allowed","rank":i}),
            );
        }
        for row in [
            json!({"objectID":"red","title":"red shoe rack","tenant":"allowed"}),
            json!({"objectID":"redwood","title":"redwood shoe rack","tenant":"allowed"}),
            json!({"objectID":"joined","title":"bluetoothspeaker","tenant":"allowed"}),
            json!({"objectID":"short-tail","title":"shoe rack lantern","tenant":"allowed"}),
            json!({"objectID":"hidden","title":"zircon shoe rack","tenant":"hidden"}),
            json!({"objectID":"deleted","title":"zircon shoe rack","tenant":"allowed"}),
        ] {
            add(row);
        }
    }
    writer.commit().unwrap();
    // A present phrase on a later attribute must stand alone: another record's
    // title phrase in the same segment would mask a first-three-path regression.
    let fourth = Document::from_json(
        &json!({"objectID":"fourth","fourth":"zircon shoe rack","tenant":"allowed"}),
    )
    .unwrap();
    writer
        .add_document(
            index
                .converter()
                .to_tantivy(&fourth, Some(&settings))
                .unwrap(),
        )
        .unwrap();
    writer.commit().unwrap();
    let id_field = index.inner().schema().get_field("_id").unwrap();
    writer.delete_term(tantivy::Term::from_field_text(id_field, "deleted"));
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    assert_eq!(index.reader().searcher().segment_readers().len(), 3);
    let searcher = index.reader().searcher();
    let fourth = tantivy::query::TermQuery::new(
        tantivy::Term::from_field_text(id_field, "fourth"),
        tantivy::schema::IndexRecordOption::Basic,
    );
    let found = searcher
        .search(&fourth, &tantivy::collector::DocSetCollector)
        .unwrap();
    assert_eq!(found.len(), 1);
    let segment = searcher.segment_reader(found.iter().next().unwrap().segment_ord);
    assert_eq!(
        segment.num_docs(),
        1,
        "the fourth-path match must have its own segment, without a title phrase masking it"
    );
}

fn gate_reason(reason: &str) -> f64 {
    flapjack::query::executor::gather_query_phase_metric_families()
        .iter()
        .filter(|f| f.get_name() == "flapjack_search_second_run_gate_total")
        .flat_map(|f| f.get_metric())
        .filter(|m| {
            m.get_label()
                .iter()
                .any(|l| l.get_name() == "reason" && l.get_value() == reason)
        })
        .map(|m| m.get_counter().get_value())
        .sum()
}

async fn compare(state: &Arc<AppState>, mut req: SearchRequest) -> Value {
    let mut before_req = req.clone();
    before_req.disable_variant_early_stop = true;
    req.disable_variant_early_stop = false;
    state.manager.invalidate_facet_cache("gate");
    let Json(mut before) = search_single(
        axum::extract::State(state.clone()),
        "gate".into(),
        before_req,
    )
    .await
    .unwrap();
    state.manager.invalidate_facet_cache("gate");
    let Json(mut after) = search_single(axum::extract::State(state.clone()), "gate".into(), req)
        .await
        .unwrap();
    // Only elapsed time is nondeterministic. All result and request metadata remains.
    for body in [&mut before, &mut after] {
        body.as_object_mut().unwrap().remove("processingTimeMS");
        body.as_object_mut().unwrap().remove("processingTimingsMS");
        body.as_object_mut().unwrap().remove("serverTimeMS");
    }
    assert_eq!(after, before);
    after
}
fn req(v: Value) -> SearchRequest {
    serde_json::from_value(v).unwrap()
}
fn ids(body: &Value) -> Vec<&str> {
    body["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["objectID"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn split_gate_generated_two_to_ten_word_full_responses_and_pages_equal_native() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    fixture(&state, "gate");
    let empty_before = gate_reason("changed_empty");
    let disabled_before = gate_reason("forced_off");
    let words = [
        "cedar", "amber", "maple", "linen", "cobalt", "velvet", "birch", "navy", "ocean",
    ];
    // Deterministically shuffled query words, with the compound in different positions.
    let mut random = 0x5421_u64;
    for n in 2..=10 {
        let mut tokens = words[..n - 1].to_vec();
        for i in (1..tokens.len()).rev() {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            tokens.swap(i, random as usize % (i + 1));
        }
        tokens.insert(n / 2, "shoerack");
        for page in 0..=2 {
            let body=compare(&state,req(json!({"query":tokens.join(" "),"hitsPerPage":2,"page":page,"facets":["brand"],"getRankingInfo":true,"attributesToHighlight":["title"]}))).await;
            assert_eq!(body["nbHits"], 12, "{n} words, page {page}");
            assert_eq!(body["hits"].as_array().unwrap().len(), 2);
            assert!(ids(&body).iter().all(|id| id.starts_with("hit-")));
        }
    }
    assert!(
        gate_reason("changed_empty") > empty_before,
        "generated cases must exercise the gate"
    );
    assert!(
        gate_reason("forced_off") > disabled_before,
        "baseline must exercise the disabled gate"
    );
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn split_gate_preserves_prefix_paths_filters_deletes_and_fallback_shapes() {
    let tmp = TempDir::new().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&tmp)
        .with_analytics()
        .build_shared();
    fixture(&state, "gate");
    let body = compare(
        &state,
        req(json!({"query":"red shoerack","typoTolerance":false})),
    )
    .await;
    assert_eq!(ids(&body), ["red"]);
    let body = compare(
        &state,
        req(json!({"query":"blue tooth","typoTolerance":false})),
    )
    .await;
    assert_eq!(ids(&body), ["joined"]);
    let body = compare(
        &state,
        req(json!({"query":"shoerack la","typoTolerance":false})),
    )
    .await;
    assert_eq!(ids(&body), ["short-tail"]);
    let mut filtered = req(json!({"query":"zircon shoerack","typoTolerance":false}));
    // This is the same trusted tree the authenticated secured-key route injects.
    filtered.key_filter = Some(
        flapjack::query::algolia_filters::parse_facet_filter_string("tenant:allowed").unwrap(),
    );
    let body = compare(&state, filtered).await;
    assert_eq!(ids(&body), ["fourth"]);
    let body = compare(
        &state,
        req(json!({"query":"zircon shoerack","filters":"tenant:allowed","typoTolerance":false})),
    )
    .await;
    assert_eq!(ids(&body), ["fourth"]);
    let store = Arc::new(crate::auth::KeyStore::load_or_create(
        tmp.path(),
        "gate-test-admin",
    ));
    let plain = store
        .list_all()
        .into_iter()
        .find(|key| key.description == "Default Search API Key")
        .unwrap()
        .hmac_key
        .unwrap();
    let signed = crate::auth::generate_secured_api_key(
        &plain,
        "filters=tenant%3Aallowed&validUntil=9999999999",
    );
    let app = crate::test_helpers::build_test_router_for_state(
        state.clone(),
        &tmp,
        Some(store),
        tmp.path(),
    );
    for (params, expected) in [
        (
            json!({"query":"zircon shoerack","typoTolerance":false}),
            vec!["fourth"],
        ),
        (
            json!({"query":"zircon shoerack","typoTolerance":false,"filters":"tenant:hidden"}),
            vec![],
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/1/indexes/gate/query")
                    .header("content-type", "application/json")
                    .header("x-algolia-application-id", "gate-test")
                    .header("x-algolia-api-key", &signed)
                    .body(Body::from(params.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(ids(&body_json(response).await), expected);
    }
    for (params, reason) in [
        (
            json!({"query":"cedar shoerack","optionalWords":["shoerack"]}),
            Some("optional_words"),
        ),
        (json!({"similarQuery":"cedar shoerack"}), None),
        (
            json!({"query":"\"cedar amber\" shoerack","advancedSyntax":true}),
            Some("advanced_syntax"),
        ),
        (
            json!({"query":"cedar shoerack -copper","advancedSyntax":true}),
            Some("advanced_syntax"),
        ),
        (
            json!({"query":"cedar shoerack","distinct":1,"facets":["brand"]}),
            None,
        ),
        (
            json!({"query":"zircon shoerack","restrictSearchableAttributes":["fourth"],"filters":"tenant:allowed"}),
            None,
        ),
    ] {
        let before = reason.map(gate_reason);
        let body = compare(&state, req(params.clone())).await;
        assert!(
            !ids(&body).is_empty(),
            "non-vacuous native control: {params}"
        );
        if let Some(reason) = reason {
            assert!(
                gate_reason(reason) > before.unwrap(),
                "fallback reason {reason}"
            );
        }
    }
    let mut settings = (*state.manager.get_settings("gate").unwrap()).clone();
    settings.optional_words = vec!["shoerack".into()];
    save_index_settings(&state, "gate", &settings);
    let before = gate_reason("optional_words");
    compare(&state, req(json!({"query":"cedar shoerack"}))).await;
    assert!(gate_reason("optional_words") > before);
    save_rules_json(
        &state,
        "gate",
        &json!([{"objectID":"query-rule","conditions":[{"anchoring":"is","pattern":"displayrack"}],"consequence":{"params":{"query":"cedar shoerack"}}}]),
    );
    let body = compare(
        &state,
        req(json!({"query":"displayrack","enableRules":true})),
    )
    .await;
    assert_eq!(body["nbHits"], 12);
    state.manager.graceful_shutdown().await;
}

#[test]
fn early_stop_comparison_switch_cannot_be_set_through_customer_json() {
    let req = req(json!({"disableVariantEarlyStop":true,"optionalWords":["shoe"]}));
    assert!(!req.disable_variant_early_stop);
    assert!(req.variant_optional_words.is_some());
    let mut encoded: SearchRequest =
        serde_json::from_value(json!({"params":"optionalWords=%5B%22shoe%22%5D"})).unwrap();
    encoded.apply_params_string();
    assert!(encoded.variant_optional_words.is_some());
}
