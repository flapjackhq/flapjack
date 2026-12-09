use super::*;

#[tokio::test]
async fn typo_tolerant_multiword_keeps_all_exact_matches_across_union_windows() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    let name = "multiword-recall";
    state.manager.create_tenant(name).unwrap();
    let settings = flapjack::index::settings::IndexSettings {
        searchable_attributes: Some(vec!["title".into(), "description".into()]),
        custom_ranking: Some(vec!["desc(sequence)".into()]),
        ..Default::default()
    };
    save_index_settings(&state, name, &settings);
    let index = state.manager.get_or_load(name).unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    let mut expected = Vec::new();
    // Several 4096-document union horizons in one deterministic segment.
    for position in 0..16000 {
        // At the next union horizon, "cobalt" matches but "anchor" does not.
        // Seeking past this row must retain the following buffered matches.
        let i = match position {
            4096 => 4014,
            4014 => 4096,
            other => other,
        };
        let n = (i + 52000) % 4001;
        let title = if n < 31 { "anchorage" } else { "anchor" };
        let description = if n % 3 == 0 { "cobalt nebula" } else { "quiet" };
        let id = format!("r{i:05}");
        if title == "anchor" && description == "cobalt nebula" {
            expected.push(id.clone());
        }
        let document = Document::from_json(&json!({
            "objectID":id, "title":title, "description":description, "sequence":i
        }))
        .unwrap();
        writer
            .add_document(
                index
                    .converter()
                    .to_tantivy(&document, Some(&settings))
                    .unwrap(),
            )
            .unwrap();
    }
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    assert_eq!(index.reader().searcher().segment_readers().len(), 1);
    let reference: Value =
        serde_json::from_str(include_str!("algolia_multiword_recall_reference.json")).unwrap();
    assert_eq!(
        expected.len(),
        reference["expectedCount"].as_u64().unwrap() as usize
    );
    let app = search_router(state);
    for query_type in ["prefixNone", "prefixLast"] {
        for typo_tolerance in [false, true] {
            let body = body_json(
                post_search(
                    &app,
                    name,
                    json!({
                        "query":"anchor cobalt", "queryType":query_type,
                        "typoTolerance":typo_tolerance, "hitsPerPage":20,
                        "attributesToHighlight":[]
                    }),
                    None,
                )
                .await,
            )
            .await;
            assert_eq!(
                body["nbHits"],
                expected.len(),
                "{query_type}, typos={typo_tolerance}"
            );
            assert_eq!(
                hit_ids(&body),
                serde_json::from_value::<Vec<String>>(reference["expectedIds"].clone()).unwrap(),
                "{query_type}, typos={typo_tolerance}"
            );
        }
    }
}

// Golden pages from main, before the low-hit execution change. A large pair
// of independent posting lists has only 25 joint matches plus 3 joined hits.
#[tokio::test]
async fn low_hit_second_run_golden_pages() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    let name = "low-hit-golden";
    state.manager.create_tenant(name).unwrap();
    let mut settings = flapjack::index::settings::IndexSettings {
        searchable_attributes: Some(vec!["title".into()]),
        attributes_for_faceting: vec!["brand".into()],
        custom_ranking: Some(vec!["desc(price)".into()]),
        attribute_for_distinct: Some("group".into()),
        ..Default::default()
    };
    save_index_settings(&state, name, &settings);
    let index = state.manager.get_or_load(name).unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    for i in 0..20028 {
        let (id, title, brand, group, price) = if i < 25 {
            (
                format!("orig-{i:02}"),
                "alpha beta",
                "original",
                format!("group-{}", i / 2),
                i,
            )
        } else if i < 28 {
            (
                format!("alt-{}", i - 25),
                "alphabeta",
                "alternative",
                "group-0".into(),
                100 + i,
            )
        } else {
            (
                format!("noise-{i}"),
                if i % 2 == 0 { "alpha" } else { "beta" },
                "noise",
                format!("noise-{i}"),
                i,
            )
        };
        let doc = Document::from_json(
            &json!({"objectID":id, "title":title, "brand":brand, "group":group, "price":price}),
        )
        .unwrap();
        writer
            .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
            .unwrap();
        if i == 10000 {
            writer.commit().unwrap();
        }
    }
    writer.commit().unwrap();
    // A deleted copy shares the object ID with its replacement in a later segment.
    let id_field = index.inner().schema().get_field("_id").unwrap();
    writer.delete_term(tantivy::Term::from_field_text(id_field, "orig-00"));
    let replacement = Document::from_json(&json!({"objectID":"orig-00", "title":"alpha beta", "brand":"original", "group":"group-0", "price":0})).unwrap();
    writer
        .add_document(
            index
                .converter()
                .to_tantivy(&replacement, Some(&settings))
                .unwrap(),
        )
        .unwrap();
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    assert_eq!(index.reader().searcher().segment_readers().len(), 3);
    let strategy_path =
        flapjack::personalization::PersonalizationProfileStore::new(&*state.manager.base_path)
            .strategy_path();
    std::fs::create_dir_all(strategy_path.parent().unwrap()).unwrap();
    std::fs::write(
        strategy_path,
        serde_json::to_vec(
            &json!({"eventsScoring":[], "facetsScoring":[], "personalizationImpact":100}),
        )
        .unwrap(),
    )
    .unwrap();
    let personalization_request: SearchRequest = serde_json::from_value(
        json!({"enablePersonalization":true,"personalizationFilters":["brand:alternative"]}),
    )
    .unwrap();
    assert!(
        resolve_personalization_context(&state, &personalization_request, Some(&settings))
            .await
            .is_some()
    );
    let app = search_router(Arc::clone(&state));
    let mut captured = serde_json::Map::new();
    for (label, ranking, mut request) in [
        ("default", None, json!({})),
        (
            "custom-first",
            Some(vec![
                "custom",
                "typo",
                "geo",
                "words",
                "filters",
                "proximity",
                "attribute",
                "exact",
            ]),
            json!({}),
        ),
        ("page-3", None, json!({"page":3, "hitsPerPage":5})),
        ("distinct", None, json!({"distinct":1})),
        ("strictness", None, json!({"relevancyStrictness":50})),
        (
            "personalization",
            None,
            json!({"enablePersonalization":true, "userToken":"low-hit-user", "personalizationFilters":["brand:alternative"]}),
        ),
        ("zero-first", None, json!({"query":"a lphabeta"})),
        ("hidden-pinned", None, json!({"ruleContexts":["shaped"]})),
    ] {
        settings.ranking = ranking.map(|r| r.into_iter().map(str::to_owned).collect());
        save_index_settings(&state, name, &settings);
        if label == "hidden-pinned" {
            let mut rules = flapjack::index::rules::RuleStore::new();
            rules.insert(serde_json::from_value(json!({"objectID":"shape", "conditions":[{"context":"shaped"}], "consequence":{"hide":[{"objectID":"orig-24"}],"promote":[{"objectID":"alt-0","position":0}]}})).unwrap());
            rules
                .save(&tmp.path().join(name).join("rules.json"))
                .unwrap();
        }
        state.manager.invalidate_rules_cache(name);
        if request.get("query").is_none() {
            request["query"] = json!("alpha beta");
        }
        if request.get("hitsPerPage").is_none() {
            request["hitsPerPage"] = json!(40);
        }
        request["facets"] = json!(["brand"]);
        request["getRankingInfo"] = json!(true);
        request["attributesToHighlight"] = json!([]);
        let response = post_search(&app, name, request.clone(), None).await;
        assert_eq!(response.status(), StatusCode::OK, "{label}");
        let body = body_json(response).await;
        assert!(body["nbHits"].as_u64().unwrap() > 0, "{label}: {body}");
        let expected_total = match label {
            "distinct" => 13,
            "zero-first" => 3,
            "hidden-pinned" => 27,
            _ => 28,
        };
        assert_eq!(body["nbHits"], expected_total, "{label}: {body}");
        if label == "hidden-pinned" {
            assert_eq!(body["hits"][0]["objectID"], "alt-0");
        }
        let hits: Vec<_> = body["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| json!({"objectID":hit["objectID"], "_rankingInfo":hit["_rankingInfo"]}))
            .collect();
        captured.insert(label.into(), json!({"hits":hits, "nbHits":body["nbHits"], "facets":body["facets"], "exhaustive":body["exhaustive"], "page":body["page"], "nbPages":body["nbPages"]}));
    }
    let actual = Value::Object(captured);
    if let Some(path) = std::env::var_os("LOW_HIT_GOLDEN_CAPTURE") {
        std::fs::write(path, serde_json::to_vec_pretty(&actual).unwrap()).unwrap();
    } else {
        let expected: Value =
            serde_json::from_str(include_str!("low_hit_second_run_reference.json")).unwrap();
        assert_eq!(actual, expected);
    }
    state.manager.graceful_shutdown().await;
}

#[tokio::test]
async fn joined_prefix_beyond_stored_edge_prefixes_keeps_recall() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    let name = "long-joined-prefix";
    state.manager.create_tenant(name).unwrap();
    save_index_settings(
        &state,
        name,
        &flapjack::index::settings::IndexSettings {
            searchable_attributes: Some(vec!["title".into()]),
            ..Default::default()
        },
    );
    state
        .manager
        .add_documents_sync(
            name,
            vec![Document::from_json(&json!({
                "objectID":"long", "title":"pneumonoultramicroscopicsilicovolcanoconiosis"
            }))
            .unwrap()],
        )
        .await
        .unwrap();
    let app = search_router(Arc::clone(&state));
    for query in [
        "pneumono ultramicroscopicsilico",
        "pneumono ultramicroscopicsilicovolcanoconiosis",
    ] {
        let response = post_search(&app, name, json!({"query":query}), None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["nbHits"], 1, "{query}: {body}");
        assert_eq!(hit_ids(&body), vec!["long".to_owned()], "{query}");
    }
    state.manager.graceful_shutdown().await;
}

async fn joined_boundary_search(query: &str, titles: &[&str], custom: Option<Value>) -> Value {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    let name = "joined-boundary";
    state.manager.create_tenant(name).unwrap();
    let mut settings = flapjack::index::settings::IndexSettings {
        searchable_attributes: Some(vec!["title".into()]),
        ..Default::default()
    };
    if let Some(custom) = custom {
        settings.custom_normalization = Some(serde_json::from_value(custom).unwrap());
    }
    save_index_settings(&state, name, &settings);
    let docs = titles
        .iter()
        .enumerate()
        .map(|(i, title)| {
            Document::from_json(&json!({"objectID":format!("r{i}"),"title":title})).unwrap()
        })
        .collect();
    state.manager.add_documents_sync(name, docs).await.unwrap();
    let app = search_router(state);
    let response = post_search(
        &app,
        name,
        json!({
            "query":query, "queryType":"prefixNone", "attributesToHighlight":[]
        }),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    body_json(response).await
}

#[tokio::test]
async fn joined_boundary_punctuation_keeps_ordinary_typos_before_the_join() {
    let result =
        joined_boundary_search("red-green blue tooth", &["red grean bluetooth"], None).await;
    assert_eq!(result["nbHits"], 1);
    assert_eq!(hit_ids(&result), vec!["r0"]);
}

#[tokio::test]
async fn joined_boundary_punctuation_never_makes_the_actual_join_fuzzy() {
    let result = joined_boundary_search("foo-bar baz", &["foo barbazx"], None).await;
    assert_eq!(
        result["nbHits"], 0,
        "the generated barbaz must not match barbazx"
    );
}

#[tokio::test]
async fn joined_boundary_cjk_prefix_keeps_only_the_exact_join() {
    let result = joined_boundary_search(
        "中文 blue tooth",
        &["中文 bluetooth", "中文 bluetoothx"],
        None,
    )
    .await;
    assert_eq!(result["nbHits"], 1);
    assert_eq!(hit_ids(&result), vec!["r0"]);
}

#[tokio::test]
async fn joined_boundary_custom_normalization_runs_once() {
    let result = joined_boundary_search(
        "x blue tooth",
        &["x bluetooth"],
        Some(json!({"default":{"x":"red","r":"z"}})),
    )
    .await;
    assert_eq!(result["nbHits"], 1);
    assert_eq!(hit_ids(&result), vec!["r0"]);
}

#[tokio::test]
async fn joined_boundary_custom_expansion_keeps_ordinary_typos() {
    let result = joined_boundary_search(
        "@ blue tooth",
        &["red grean bluetooth"],
        Some(json!({"default":{"@":"red-green"}})),
    )
    .await;
    assert_eq!(result["nbHits"], 1);
    assert_eq!(hit_ids(&result), vec!["r0"]);
}

#[tokio::test]
async fn joined_boundary_all_word_concat_keeps_each_actual_join_exact() {
    let result = joined_boundary_search(
        "red-blue tooth-green hat",
        &["red bluetooth greenhat", "red bluetooth greanhat"],
        None,
    )
    .await;
    assert_eq!(result["nbHits"], 1);
    assert_eq!(hit_ids(&result), vec!["r0"]);
}

#[tokio::test]
async fn joined_boundary_non_join_must_not_reintroduce_an_excluded_record() {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    let name = "joined-exclusion";
    state.manager.create_tenant(name).unwrap();
    save_index_settings(
        &state,
        name,
        &flapjack::index::settings::IndexSettings {
            searchable_attributes: Some(vec!["title".into()]),
            ..Default::default()
        },
    );
    let docs = ["anchor word1", "anchor word2"]
        .iter()
        .enumerate()
        .map(|(i, title)| {
            Document::from_json(&json!({"objectID":format!("r{i}"),"title":title})).unwrap()
        })
        .collect();
    state.manager.add_documents_sync(name, docs).await.unwrap();
    let app = search_router(state);
    for (features, expected) in [(None, "r1"), (Some(json!(["exactPhrase"])), "r0")] {
        let mut request = json!({"query":"anchor -word1", "queryType":"prefixNone",
            "typoTolerance":false, "advancedSyntax":true});
        if let Some(features) = features {
            request["advancedSyntaxFeatures"] = features;
        }
        let response = post_search(&app, name, request, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let response = body_json(response).await;
        assert_eq!(response["nbHits"], 1);
        assert_eq!(hit_ids(&response), vec![expected]);
    }
}

/// Complete writes before asking the real search handler about split matches.
async fn split_phrase_result(
    query: &str,
    records: Vec<Value>,
    params: Value,
    english: bool,
) -> Value {
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    let name = "split-phrase";
    state.manager.create_tenant(name).unwrap();
    let settings = flapjack::index::settings::IndexSettings {
        searchable_attributes: Some(vec!["title".into(), "description".into()]),
        index_languages: if english { vec!["en".into()] } else { vec![] },
        ..Default::default()
    };
    save_index_settings(&state, name, &settings);
    state
        .manager
        .add_documents_sync(
            name,
            records
                .iter()
                .map(|body| Document::from_json(body).unwrap())
                .collect(),
        )
        .await
        .unwrap();
    let app = search_router(state);
    let mut body = json!({"query":query,"hitsPerPage":100,"attributesToHighlight":[]});
    for (key, value) in params.as_object().unwrap() {
        body[key] = value.clone();
    }
    let response = post_search(&app, name, body, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    body_json(response).await
}

fn assert_split_ids(result: &Value, expected: &[&str]) {
    let mut ids = hit_ids(result);
    ids.sort();
    let mut expected: Vec<String> = expected.iter().map(|id| id.to_string()).collect();
    expected.sort();
    assert_eq!(result["nbHits"], expected.len(), "{result}");
    assert_eq!(ids, expected, "{result}");
}

#[tokio::test]
async fn split_phrase_requires_adjacent_ordered_words_in_one_attribute() {
    let result = split_phrase_result(
        "cedar artisan",
        vec![
            json!({"objectID":"original","title":"cedar artisan"}),
            json!({"objectID":"phrase","title":"cedar art isan"}),
            json!({"objectID":"far","title":"cedar art distant isan"}),
            json!({"objectID":"reverse","title":"cedar isan art"}),
            json!({"objectID":"attributes","title":"cedar art","description":"isan"}),
            // Existing searchable arrays are flattened; value gaps are flapjack-nxdv.
            json!({"objectID":"array","title":["cedar art","isan"]}),
            json!({"objectID":"other-prefix","title":"cedarville art isan"}),
        ],
        json!({}),
        false,
    )
    .await;
    assert_split_ids(&result, &["original", "phrase", "array"]);
}

#[tokio::test]
async fn split_phrase_preserves_bluetooth_recall_without_reversed_matches() {
    let result = split_phrase_result(
        "bluetooth",
        vec![
            json!({"objectID":"phrase","title":"blue tooth"}),
            json!({"objectID":"reverse","title":"tooth then blue"}),
            json!({"objectID":"separate","title":"blue","description":"tooth"}),
        ],
        json!({}),
        false,
    )
    .await;
    assert_split_ids(&result, &["phrase"]);
}

#[tokio::test]
async fn split_phrase_halves_never_use_typo_or_last_word_prefix_expansion() {
    let result = split_phrase_result(
        "cedar artisan",
        vec![
            json!({"objectID":"phrase","title":"cedar art isan"}),
            json!({"objectID":"typo-left","title":"cedar arx isan"}),
            json!({"objectID":"typo-right","title":"cedar art isam"}),
            json!({"objectID":"prefix","title":"cedar art isanal"}),
        ],
        json!({"queryType":"prefixAll"}),
        false,
    )
    .await;
    assert_split_ids(&result, &["phrase"]);
}

#[tokio::test]
async fn split_phrase_is_independent_of_advanced_syntax_switch() {
    let mut answers = Vec::new();
    for enabled in [false, true] {
        answers.push(
            split_phrase_result(
                "cedar artisan",
                vec![
                    json!({"objectID":"phrase","title":"cedar art isan"}),
                    json!({"objectID":"far","title":"cedar art distant isan"}),
                ],
                json!({"advancedSyntax":enabled}),
                false,
            )
            .await,
        );
    }
    for answer in answers {
        assert_split_ids(&answer, &["phrase"]);
    }
}

#[tokio::test]
async fn split_phrase_keeps_other_word_typos_and_advanced_exclusions() {
    let result = split_phrase_result(
        "ceder artisan -blocked",
        vec![
            json!({"objectID":"phrase","title":"cedar art isan"}),
            json!({"objectID":"blocked","title":"cedar art isan blocked"}),
            json!({"objectID":"far","title":"cedar art distant isan"}),
        ],
        json!({"advancedSyntax":true}),
        false,
    )
    .await;
    assert_split_ids(&result, &["phrase"]);
}

#[tokio::test]
async fn split_phrase_halves_are_one_optional_unit() {
    let result = split_phrase_result(
        "cedar artisan",
        vec![
            json!({"objectID":"ordinary","title":"cedar"}),
            json!({"objectID":"pair","title":"art isan"}),
            json!({"objectID":"left-only","title":"art"}),
            json!({"objectID":"right-only","title":"isan"}),
        ],
        json!({"similarQuery":"cedar artisan"}),
        false,
    )
    .await;
    assert_split_ids(&result, &["ordinary", "pair"]);
}

#[tokio::test]
async fn split_phrase_natural_query_controls_drop_only_separated_halves() {
    for (query, left, right) in [
        ("cedar artisan", "art", "isan"),
        ("zinc artisan", "art", "isan"),
        ("driftwood artisan", "drift", "wood"),
    ] {
        let title = if query.starts_with("driftwood") {
            format!("{left} {right} artisan")
        } else {
            format!(
                "{} {left} {right}",
                query.split_whitespace().next().unwrap()
            )
        };
        let far = title.replace(
            &format!("{left} {right}"),
            &format!("{left} distant {right}"),
        );
        let result = split_phrase_result(
            query,
            vec![
                json!({"objectID":"original","title":query}),
                json!({"objectID":"phrase","title":title}),
                json!({"objectID":"far","title":far}),
            ],
            json!({}),
            false,
        )
        .await;
        assert_split_ids(&result, &["original", "phrase"]);
    }
}

#[tokio::test]
async fn split_phrase_uses_adjacent_index_tokens_when_stemming_is_configured() {
    let result = split_phrase_result(
        "playground",
        vec![
            json!({"objectID":"phrase","title":"play ground"}),
            json!({"objectID":"stem","title":"playing ground"}),
            json!({"objectID":"separated","title":"playing distant ground"}),
        ],
        json!({"queryType":"prefixNone"}),
        true,
    )
    .await;
    assert_split_ids(&result, &["phrase", "stem"]);
}

#[tokio::test]
async fn split_phrase_keeps_a_following_ordinary_word_as_a_prefix() {
    let result = split_phrase_result(
        "artisan cedar",
        vec![
            json!({"objectID":"phrase","title":"art isan cedarville"}),
            json!({"objectID":"typo","title":"art isam cedar"}),
        ],
        json!({}),
        false,
    )
    .await;
    assert_split_ids(&result, &["phrase"]);
}

#[tokio::test]
async fn split_phrase_keeps_exclusions_when_no_other_positive_word_remains() {
    let result = split_phrase_result(
        "artisan -blocked",
        vec![
            json!({"objectID":"phrase","title":"art isan"}),
            json!({"objectID":"blocked","title":"art isan blocked"}),
            json!({"objectID":"far","title":"art distant isan"}),
        ],
        json!({"advancedSyntax":true}),
        false,
    )
    .await;
    assert_split_ids(&result, &["phrase"]);
}

#[tokio::test]
async fn split_phrase_preserves_plural_expansion_on_an_ordinary_short_word() {
    let result = split_phrase_result(
        "tv artisan",
        vec![
            json!({"objectID":"plain","title":"tv art isan"}),
            json!({"objectID":"plural","title":"tvs art isan"}),
            json!({"objectID":"far","title":"tvs art distant isan"}),
        ],
        json!({"ignorePlurals":true,"queryLanguages":["en"],"queryType":"prefixNone"}),
        false,
    )
    .await;
    assert_split_ids(&result, &["plain", "plural"]);
}

#[tokio::test]
async fn split_phrase_preserves_plural_forms_inside_the_pair() {
    for (query, singular, plural) in [
        ("hotdogs", "hot dog", "hot dogs"),
        ("catsscan", "cat scan", "cats scan"),
    ] {
        let records = vec![
            json!({"objectID":"singular", "title":singular}),
            json!({"objectID":"plural", "title":plural}),
            json!({"objectID":"far", "title":singular.replace(' ', " distant ")}),
            json!({"objectID":"reverse", "title":singular.split_whitespace().rev().collect::<Vec<_>>().join(" ")}),
        ];
        let result = split_phrase_result(
            query,
            records.clone(),
            json!({"ignorePlurals":true,"queryLanguages":["en"],"queryType":"prefixNone"}),
            false,
        )
        .await;
        assert_split_ids(&result, &["singular", "plural"]);
        let result = split_phrase_result(
            query,
            records,
            json!({"ignorePlurals":false,"queryLanguages":["en"],"queryType":"prefixNone"}),
            false,
        )
        .await;
        assert_split_ids(&result, &["plural"]);
    }
}

fn short_split_executions() -> f64 {
    flapjack::query::executor::gather_query_phase_metric_families()
        .iter()
        .filter(|family| family.get_name() == "flapjack_search_second_run_total")
        .flat_map(|family| family.get_metric())
        .filter(|metric| {
            [("path", "short"), ("reason", "complete")]
                .iter()
                .all(|(name, value)| {
                    metric
                        .get_label()
                        .iter()
                        .any(|label| label.get_name() == *name && label.get_value() == *value)
                })
        })
        .map(|metric| metric.get_counter().get_value())
        .sum()
}

#[tokio::test]
async fn split_phrase_short_second_run_keeps_request_and_signed_key_filters() {
    let tmp = TempDir::new().unwrap();
    let state = crate::test_helpers::TestStateBuilder::new(&tmp)
        .with_analytics()
        .build_shared();
    let name = "split-filter-restrictions";
    state.manager.create_tenant(name).unwrap();
    save_index_settings(
        &state,
        name,
        &flapjack::index::settings::IndexSettings {
            searchable_attributes: Some(vec!["title".into()]),
            attributes_for_faceting: vec!["filterOnly(tenant)".into(), "filterOnly(region)".into()],
            ..Default::default()
        },
    );
    let mut docs = Vec::new();
    for (prefix, tenant, region) in [
        ("allowed", "red", "us"),
        ("tenant", "blue", "us"),
        ("region", "red", "eu"),
    ] {
        for (kind, title) in [
            ("original", "cedar artisan"),
            ("phrase", "cedar art isan"),
            ("far", "cedar art distant isan"),
        ] {
            docs.push(Document::from_json(&json!({"objectID":format!("{prefix}-{kind}"),"title":title,"tenant":tenant,"region":region})).unwrap());
        }
    }
    state.manager.add_documents_sync(name, docs).await.unwrap();
    let store = Arc::new(crate::auth::KeyStore::load_or_create(
        tmp.path(),
        "split-filter-ephemeral-admin",
    ));
    let template = store
        .list_all()
        .into_iter()
        .find(|key| key.description == "Default Search API Key")
        .unwrap();
    let plain = template.hmac_key.clone().unwrap();
    let signed =
        crate::auth::generate_secured_api_key(&plain, "filters=tenant%3Ared&validUntil=9999999999");
    let app = crate::test_helpers::build_test_router_for_state(
        Arc::clone(&state),
        &tmp,
        Some(store),
        tmp.path(),
    );
    for (key, filter) in [(&plain, "tenant:red AND region:us"), (&signed, "region:us")] {
        let before = short_split_executions();
        let response=app.clone().oneshot(Request::builder().method(Method::POST)
            .uri(format!("/1/indexes/{name}/query"))
            .header("content-type","application/json")
            .header("x-algolia-application-id","split-test")
            .header("x-algolia-api-key",key)
            .body(Body::from(json!({"query":"cedar artisan","filters":filter,"queryType":"prefixNone","attributesToHighlight":[]}).to_string())).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_split_ids(&body, &["allowed-original", "allowed-phrase"]);
        assert!(
            short_split_executions() >= before + 1.0,
            "the filtered request must execute the short complete second run"
        );
    }
    state.manager.graceful_shutdown().await;
}
