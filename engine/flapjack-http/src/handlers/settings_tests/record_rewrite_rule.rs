//! When a settings change rewrites stored records, and when it does not.
//!
//! Records are rewritten only when what they must store changes: a newly
//! stored facet attribute or an `indexLanguages` change. Facet modifiers,
//! reorders and removals publish without touching a record.
use super::*;
use flapjack::index::write_queue::facet_rebuild_rewritten_records_for_test as rewrites;

fn rule_router(state: Arc<AppState>) -> Router {
    use axum::routing::post;
    replica_sync_router(Arc::clone(&state)).merge(
        Router::new()
            .route(
                "/1/indexes/:indexName/facets/:facetName/query",
                post(crate::handlers::facets::search_facet_values),
            )
            .with_state(state),
    )
}

async fn add_records(state: &AppState, index: &str, records: &[(&str, &str, &str)]) {
    let documents = records
        .iter()
        .map(|(id, brand, color)| {
            flapjack::Document::from_json(
                &serde_json::json!({"objectID": id, "brand": brand, "color": color}),
            )
            .unwrap()
        })
        .collect();
    state
        .manager
        .add_documents_sync(index, documents)
        .await
        .unwrap();
}

async fn set_settings(app: &Router, index: &str, body: serde_json::Value) {
    let response = post_settings_for(app, index, &body.to_string()).await;
    assert_eq!(response.status(), StatusCode::OK, "settings {body}");
}

async fn facets(app: &Router, index: &str, names: &[&str]) -> serde_json::Value {
    post_search_json(
        app,
        index,
        serde_json::json!({"query": "", "facets": names, "hitsPerPage": 0}),
    )
    .await["facets"]
        .clone()
}

const RECORDS: [(&str, &str, &str); 3] = [
    ("1", "acme", "red"),
    ("2", "acme", "blue"),
    ("3", "zenith", "red"),
];

#[tokio::test]
async fn facet_modifier_change_rewrites_no_records_and_facet_search_works() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let app = rule_router(Arc::clone(&state));
    let index = "rule_modifier";
    state.manager.create_tenant(index).unwrap();
    add_records(&state, index, &RECORDS).await;
    set_settings(
        &app,
        index,
        serde_json::json!({"attributesForFaceting": ["brand"]}),
    )
    .await;
    let before = rewrites(index);
    assert_eq!(before, 3, "adding the facet rewrites every record");

    for list in [
        "searchable(brand)",
        "filterOnly(brand)",
        "afterDistinct(brand)",
        "searchable(brand)",
    ] {
        set_settings(
            &app,
            index,
            serde_json::json!({"attributesForFaceting": [list]}),
        )
        .await;
        assert_eq!(rewrites(index), before, "{list} must rewrite no record");
    }
    let response = post_json(
        &app,
        &format!("/1/indexes/{index}/facets/brand/query"),
        r#"{"facetQuery":"ac"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["facetHits"][0]["value"], "acme");
    assert_eq!(body["facetHits"][0]["count"], 2);
    assert_eq!(
        facets(&app, index, &["brand"]).await,
        serde_json::json!({"brand": {"acme": 2, "zenith": 1}})
    );
}

#[tokio::test]
async fn facet_reorder_rewrites_no_records_and_keeps_counts() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let app = rule_router(Arc::clone(&state));
    let index = "rule_reorder";
    state.manager.create_tenant(index).unwrap();
    add_records(&state, index, &RECORDS).await;
    set_settings(
        &app,
        index,
        serde_json::json!({"attributesForFaceting": ["brand", "color"]}),
    )
    .await;
    let before = rewrites(index);
    let counts = facets(&app, index, &["brand", "color"]).await;
    assert_eq!(
        counts,
        serde_json::json!({"brand": {"acme": 2, "zenith": 1}, "color": {"red": 2, "blue": 1}})
    );

    set_settings(
        &app,
        index,
        serde_json::json!({"attributesForFaceting": ["color", "brand"]}),
    )
    .await;
    assert_eq!(rewrites(index), before, "a reorder must rewrite no record");
    assert_eq!(facets(&app, index, &["brand", "color"]).await, counts);
}

#[tokio::test]
async fn facet_removal_rewrites_no_records_and_stops_returning_the_facet() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let app = rule_router(Arc::clone(&state));
    let index = "rule_removal";
    state.manager.create_tenant(index).unwrap();
    add_records(&state, index, &RECORDS).await;
    set_settings(
        &app,
        index,
        serde_json::json!({"attributesForFaceting": ["brand", "color"]}),
    )
    .await;
    let before = rewrites(index);

    set_settings(
        &app,
        index,
        serde_json::json!({"attributesForFaceting": ["brand"]}),
    )
    .await;
    assert_eq!(rewrites(index), before, "a removal must rewrite no record");
    assert_eq!(
        facets(&app, index, &["brand", "color"]).await,
        serde_json::json!({"brand": {"acme": 2, "zenith": 1}})
    );
    assert_eq!(
        facets(&app, index, &["*"]).await,
        serde_json::json!({"brand": {"acme": 2, "zenith": 1}})
    );
}

#[tokio::test]
async fn facet_removed_then_added_back_rewrites_and_counts_records_written_between() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let app = rule_router(Arc::clone(&state));
    let index = "rule_readd";
    state.manager.create_tenant(index).unwrap();
    add_records(&state, index, &RECORDS).await;
    set_settings(
        &app,
        index,
        serde_json::json!({"attributesForFaceting": ["brand"]}),
    )
    .await;
    let before = rewrites(index);

    set_settings(
        &app,
        index,
        serde_json::json!({"attributesForFaceting": []}),
    )
    .await;
    assert_eq!(rewrites(index), before, "a removal must rewrite no record");
    add_records(&state, index, &[("4", "acme", "green")]).await;
    set_settings(
        &app,
        index,
        serde_json::json!({"attributesForFaceting": ["brand"]}),
    )
    .await;
    assert_eq!(
        rewrites(index),
        before + 4,
        "adding the facet back rewrites every live record"
    );
    assert_eq!(
        facets(&app, index, &["brand"]).await,
        serde_json::json!({"brand": {"acme": 3, "zenith": 1}})
    );
}

#[tokio::test]
async fn new_facet_rewrites_and_counts_records_written_before_and_after() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let app = rule_router(Arc::clone(&state));
    let index = "rule_new_facet";
    state.manager.create_tenant(index).unwrap();
    add_records(&state, index, &RECORDS).await;
    set_settings(
        &app,
        index,
        serde_json::json!({"attributesForFaceting": ["brand"]}),
    )
    .await;
    let before = rewrites(index);

    set_settings(
        &app,
        index,
        serde_json::json!({"attributesForFaceting": ["brand", "color"]}),
    )
    .await;
    assert_eq!(
        rewrites(index),
        before + 3,
        "a new facet rewrites every record"
    );
    add_records(&state, index, &[("4", "zenith", "blue")]).await;
    assert_eq!(
        facets(&app, index, &["brand", "color"]).await,
        serde_json::json!({"brand": {"acme": 2, "zenith": 2}, "color": {"red": 2, "blue": 2}})
    );
}

#[tokio::test]
async fn index_languages_change_rewrites_records() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let app = rule_router(Arc::clone(&state));
    let index = "rule_languages";
    state.manager.create_tenant(index).unwrap();
    add_records(&state, index, &RECORDS).await;
    set_settings(&app, index, serde_json::json!({"indexLanguages": ["en"]})).await;
    let before = rewrites(index);

    set_settings(&app, index, serde_json::json!({"indexLanguages": ["fr"]})).await;
    assert_eq!(rewrites(index), before + 3);
}

/// Camel-case splitting is applied when a record is written, so removing it
/// must rewrite (and restamp) every record: a record kept as written would
/// still hold the split word "phone" from "iPhone". setSettings does not take
/// this key, so the change arrives as a whole settings document (replica
/// population, the settings task); this applies one the same way. Typo
/// tolerance is off so "phone" cannot reach "iphone" by one typo.
#[tokio::test]
async fn camel_case_removal_rewrites_records_and_drops_the_split_word() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let app = rule_router(Arc::clone(&state));
    let index = "rule_camel_case";
    let apply = |camel_case: &[&str]| {
        let settings = IndexSettings {
            searchable_attributes: Some(vec!["title".into()]),
            camel_case_attributes: camel_case.iter().map(|name| name.to_string()).collect(),
            ..Default::default()
        };
        let state = Arc::clone(&state);
        async move {
            apply_exact_index_settings_no_oplog(
                &state,
                index,
                &settings,
                false,
                flapjack::index::manager::CreateCause::WriteTarget,
            )
            .await
            .unwrap_or_else(|_| panic!("settings apply failed"));
        }
    };
    apply(&["title"]).await;
    let record =
        flapjack::Document::from_json(&serde_json::json!({"objectID": "1", "title": "iPhone"}))
            .unwrap();
    state
        .manager
        .add_documents_sync(index, vec![record])
        .await
        .unwrap();
    let phone = serde_json::json!({"query": "phone", "typoTolerance": false});
    let hits = |body: serde_json::Value| body["nbHits"].clone();
    assert_eq!(hits(post_search_json(&app, index, phone.clone()).await), 1);
    let before = rewrites(index);

    apply(&[]).await;
    assert_eq!(rewrites(index), before + 1, "removing camel case rewrites");
    assert_eq!(hits(post_search_json(&app, index, phone).await), 0);
}

#[tokio::test]
async fn forwarded_facet_modifier_change_rewrites_no_replica_records() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let app = rule_router(Arc::clone(&state));
    let (primary, replica) = ("rule_fwd_primary", "rule_fwd_replica");
    state.manager.create_tenant(primary).unwrap();
    add_records(&state, primary, &RECORDS).await;
    set_settings(
        &app,
        primary,
        serde_json::json!({"attributesForFaceting": ["brand"], "replicas": [replica]}),
    )
    .await;
    state.manager.drain_all_write_queues().await.unwrap();
    assert_eq!(
        facets(&app, replica, &["brand"]).await,
        serde_json::json!({"brand": {"acme": 2, "zenith": 1}}),
        "the replica holds the primary's records under the brand facet"
    );
    let before = rewrites(replica);

    let response = post_settings_for_with_forward(
        &app,
        primary,
        r#"{"attributesForFaceting": ["searchable(brand)"]}"#,
        true,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        get_settings_json_for(&app, replica).await["attributesForFaceting"],
        serde_json::json!(["searchable(brand)"])
    );
    assert_eq!(
        rewrites(replica),
        before,
        "a forwarded modifier change must rewrite no replica record"
    );
    assert_eq!(
        facets(&app, replica, &["brand"]).await,
        serde_json::json!({"brand": {"acme": 2, "zenith": 1}})
    );
}

/// How a splitting setting reaches the index: `setSettings`, or a whole
/// settings document (replica population, the settings task) for the keys
/// `setSettings` does not take.
#[derive(Clone, Copy)]
enum Via {
    Http,
    Document,
}

async fn apply_via(
    state: &Arc<AppState>,
    app: &Router,
    via: Via,
    index: &str,
    body: serde_json::Value,
) {
    match via {
        Via::Http => set_settings(app, index, body).await,
        Via::Document => {
            let settings: IndexSettings = serde_json::from_value(body).unwrap();
            apply_exact_index_settings_no_oplog(
                state,
                index,
                &settings,
                false,
                flapjack::index::manager::CreateCause::WriteTarget,
            )
            .await
            .unwrap_or_else(|_| panic!("settings apply failed"));
        }
    }
}

/// Per query, the sorted ids a search returns; typo tolerance is off so
/// only the indexed tokens decide.
async fn answers(app: &Router, index: &str, queries: &[&str]) -> Vec<(String, Vec<String>)> {
    let mut all = Vec::new();
    for query in queries {
        let body = post_search_json(
            app,
            index,
            serde_json::json!({"query": query, "typoTolerance": false}),
        )
        .await;
        let mut ids: Vec<String> = body["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["objectID"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        all.push((query.to_string(), ids));
    }
    all
}

/// A setting that changes how text is split or normalized: records written
/// before it is added, then before it is removed, are rewritten each time,
/// and every query answers exactly as an index built fresh with the setting
/// then answers. At least one query must tell the two settings apart.
async fn splitting_change_rewrites_like_a_fresh_index(
    via: Via,
    name: &str,
    on: serde_json::Value,
    off: serde_json::Value,
    titles: &[&str],
    queries: &[&str],
) {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let app = rule_router(Arc::clone(&state));
    let with = |extra: &serde_json::Value| {
        let mut body = serde_json::json!({"searchableAttributes": ["title"]});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    let write = |index: String| {
        let state = Arc::clone(&state);
        let records = titles
            .iter()
            .enumerate()
            .map(|(id, title)| {
                flapjack::Document::from_json(
                    &serde_json::json!({"objectID": id.to_string(), "title": title}),
                )
                .unwrap()
            })
            .collect();
        async move {
            state
                .manager
                .add_documents_sync(&index, records)
                .await
                .unwrap()
        }
    };
    let mut fresh = Vec::new();
    for (label, setting) in [("on", &on), ("off", &off)] {
        let index = format!("{name}_fresh_{label}");
        state.manager.create_tenant(&index).unwrap();
        apply_via(&state, &app, via, &index, with(setting)).await;
        write(index.clone()).await;
        fresh.push(answers(&app, &index, queries).await);
    }
    assert_ne!(
        fresh[0], fresh[1],
        "{name}: no query tells the settings apart"
    );

    let index = format!("{name}_changed");
    state.manager.create_tenant(&index).unwrap();
    apply_via(&state, &app, via, &index, with(&off)).await;
    write(index.clone()).await;
    for (step, setting, expected) in [("added", &on, &fresh[0]), ("removed", &off, &fresh[1])] {
        let before = rewrites(&index);
        apply_via(&state, &app, via, &index, with(setting)).await;
        assert_eq!(
            rewrites(&index),
            before + titles.len(),
            "{name} {step}: every record is rewritten"
        );
        assert_eq!(
            &answers(&app, &index, queries).await,
            expected,
            "{name} {step}: answers as a fresh index"
        );
        // A record written after the change, with record 0's title, is
        // found exactly where the rewritten record 0 is; then it goes again.
        let added = format!("added_{step}");
        let record = flapjack::Document::from_json(
            &serde_json::json!({"objectID": added, "title": titles[0]}),
        )
        .unwrap();
        state
            .manager
            .add_documents_sync(&index, vec![record])
            .await
            .unwrap();
        for (query, ids) in answers(&app, &index, queries).await {
            assert_eq!(
                ids.contains(&added),
                ids.contains(&"0".to_string()),
                "{name} {step} {query:?}: {ids:?}"
            );
        }
        state
            .manager
            .delete_documents_sync(&index, vec![added])
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn separators_to_index_change_rewrites_records_like_a_fresh_index() {
    splitting_change_rewrites_like_a_fresh_index(
        Via::Http,
        "rule_separators",
        serde_json::json!({"separatorsToIndex": "#"}),
        serde_json::json!({"separatorsToIndex": ""}),
        &["c# guide", "c guide", "notes"],
        &["c#", "#", "c"],
    )
    .await;
}

#[tokio::test]
async fn keep_diacritics_change_rewrites_records_like_a_fresh_index() {
    splitting_change_rewrites_like_a_fresh_index(
        Via::Document,
        "rule_diacritics",
        serde_json::json!({"keepDiacriticsOnCharacters": "ö"}),
        serde_json::json!({"keepDiacriticsOnCharacters": ""}),
        &["schön", "schon", "notes"],
        &["schön", "schon"],
    )
    .await;
}

#[tokio::test]
async fn custom_normalization_change_rewrites_records_like_a_fresh_index() {
    splitting_change_rewrites_like_a_fresh_index(
        Via::Document,
        "rule_normalization",
        serde_json::json!({"customNormalization": {"default": {"ä": "ae"}}}),
        serde_json::json!({}),
        &["käse", "kase", "kaese"],
        &["käse", "kase", "kaese"],
    )
    .await;
}
