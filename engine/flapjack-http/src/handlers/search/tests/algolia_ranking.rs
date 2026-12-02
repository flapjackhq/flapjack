use super::*;

fn reference() -> Value {
    serde_json::from_str(include_str!("algolia_ranking_reference.json")).unwrap()
}

fn corpus() -> Vec<Document> {
    (0..4001)
        .map(|i| {
            let mut row = json!({
                "objectID":format!("r{i:04}"),
                "title":if i<31 {"anchorage"} else {"anchor"},
                "description":if i%3==0 {"cobalt nebula"} else {"quiet"},
                "bucket":if i%2==0 {"even"} else {"odd"},
                "boost":if (31..51).contains(&i) {"yes"} else {"no"},
                "kind":"priced", "tie":i
            });
            let n = if i < 31 { i } else { 4032 - i };
            row["price"] = if i % 2 == 0 {
                json!(n)
            } else {
                json!(n as f64 + 0.25)
            };
            if (2000..2012).contains(&i) {
                row["price"] = json!(1000);
            }
            if [3701, 3900].contains(&i) {
                row.as_object_mut().unwrap().remove("price");
                row["kind"] = json!("missing");
            }
            if [3800, 4000].contains(&i) {
                row["price"] = Value::Null;
                row["kind"] = json!("missing");
            }
            Document::from_json(&row).unwrap()
        })
        .collect()
}

fn seed(
    state: &Arc<AppState>,
    name: &str,
    settings: &flapjack::index::settings::IndexSettings,
    documents: &[Document],
) {
    state.manager.create_tenant(name).unwrap();
    save_index_settings(state, name, settings);
    let index = state.manager.get_or_load(name).unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    // Both price extremes are after the former preliminary window, in one segment.
    for i in (300..4001).chain(0..300) {
        writer
            .add_document(
                index
                    .converter()
                    .to_tantivy(&documents[i], Some(settings))
                    .unwrap(),
            )
            .unwrap();
    }
    writer.commit().unwrap();
    index.reader().reload().unwrap();
}

async fn assert_phase(label: &str, virtual_replica: bool) {
    let reference = reference();
    let source_label = if label == "standard_multiple_fields" {
        "two"
    } else {
        label
    };
    let mut phase = reference["phases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["label"] == source_label)
        .unwrap()
        .clone();
    if label == "standard_multiple_fields" {
        // With no query or optional boosts, all textual criteria tie. Moving
        // these two custom keys to ranking modifiers must preserve the oracle.
        phase["settings"]["ranking"] = json!([
            "asc(price)",
            "desc(tie)",
            "typo",
            "geo",
            "words",
            "filters",
            "proximity",
            "attribute",
            "exact",
            "custom"
        ]);
        phase["settings"]["customRanking"] = json!([]);
        phase["cases"]
            .as_array_mut()
            .unwrap()
            .retain(|c| c["searchParams"]["query"] == "");
    }
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    let mut settings: flapjack::index::settings::IndexSettings =
        serde_json::from_value(phase["settings"].clone()).unwrap();
    let standard = label.starts_with("standard_") || label == "after_exact";
    let documents = corpus();
    let physical = if standard {
        "ranking-standard"
    } else {
        "ranking-reference"
    };
    if standard {
        let parent = reference["phases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["label"] == "two")
            .unwrap();
        let mut parent_settings: flapjack::index::settings::IndexSettings =
            serde_json::from_value(parent["settings"].clone()).unwrap();
        parent_settings.replicas = Some(vec![physical.into()]);
        seed(&state, "ranking-reference", &parent_settings, &documents);
        settings.primary = Some("ranking-reference".into());
    }
    if virtual_replica {
        settings.replicas = Some(vec!["virtual(ranking-virtual)".into()]);
    }
    seed(&state, physical, &settings, &documents);
    let target = if virtual_replica {
        settings.primary = Some("ranking-reference".into());
        settings.replicas = None;
        save_index_settings(&state, "ranking-virtual", &settings);
        "ranking-virtual"
    } else {
        physical
    };
    let app = search_router(state);
    for case in phase["cases"].as_array().unwrap() {
        let response = post_search(&app, target, case["searchParams"].clone(), None).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{label}/{}",
            case["label"]
        );
        let body = body_json(response).await;
        let ids: Vec<String> = serde_json::from_value(case["ids"].clone()).unwrap();
        assert_eq!(
            body["nbHits"], case["total"],
            "{label}/{} count",
            case["label"]
        );
        assert_eq!(
            hit_ids(&body),
            ids,
            "{label}/{} exact Algolia order",
            case["label"]
        );
        if let Some(facets) = case.get("facets") {
            assert_eq!(&body["facets"], facets, "{label}/{} facets", case["label"]);
        }
    }
}

#[tokio::test]
async fn algolia_global_ranking_one_ascending() {
    assert_phase("one_asc", false).await;
}
#[tokio::test]
async fn algolia_global_ranking_one_descending() {
    assert_phase("one_desc", false).await;
}
#[tokio::test]
async fn algolia_global_ranking_two_attributes() {
    assert_phase("two", false).await;
}
#[tokio::test]
async fn algolia_global_ranking_two_attributes_reversed() {
    assert_phase("two_desc", false).await;
}
#[tokio::test]
async fn algolia_global_ranking_virtual_read_path() {
    assert_phase("two", true).await;
}

#[tokio::test]
async fn algolia_replica_modifiers_ascending() {
    assert_phase("standard_asc", false).await;
}
#[tokio::test]
async fn algolia_replica_modifiers_descending() {
    assert_phase("standard_desc", false).await;
}
#[tokio::test]
async fn algolia_replica_modifiers_after_exact() {
    assert_phase("after_exact", false).await;
}
#[tokio::test]
async fn algolia_replica_modifiers_without_custom_ranking() {
    assert_phase("standard_nocustom", false).await;
}

#[tokio::test]
async fn algolia_replica_modifiers_multiple_fields() {
    assert_phase("standard_multiple_fields", false).await;
}

async fn assert_geo_builtin_reference(label: &str, density_policy: bool) {
    let reference: Value =
        serde_json::from_str(include_str!("algolia_geo_builtin_reference.json")).unwrap();
    let phase = reference["phases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["label"] == label)
        .unwrap();
    let tmp = TempDir::new().unwrap();
    let state = make_basic_search_state(&tmp);
    let settings = serde_json::from_value(phase["settings"].clone()).unwrap();
    let name = "geo-builtin-reference";
    state.manager.create_tenant(name).unwrap();
    save_index_settings(&state, name, &settings);
    let documents = (0..2401).map(|i| {
        let row = if label.starts_with("geo") {
            json!({"objectID":format!("g{i:04}"), "title":if label == "geo_typo" && i>=1200 {"anchro"} else {"anchor"}, "bucket":if i%2==0 {"even"} else {"odd"},
                "_geoloc":{"lat":if i<1200 {20.0+i as f64*0.001} else {(2401-i) as f64*0.001},"lng":0}})
        } else {
            json!({"objectID":format!("b{i:04}"),"title":if i<2200 {"quiet".to_string()} else {format!("anchor {}", "padding ".repeat(100))},
                "description":if i<2200 {"anchor"} else {"quiet"},"bucket":if i%2==0 {"even"} else {"odd"}})
        };
        Document::from_json(&row).unwrap()
    }).collect();
    state
        .manager
        .add_documents_sync(name, documents)
        .await
        .unwrap();
    let app = search_router(state);
    for case in phase["cases"].as_array().unwrap() {
        let automatic = matches!(case["label"].as_str(), Some("automatic" | "minimum_radius"));
        if automatic != density_policy {
            continue;
        }
        // Automatic-radius parity is tracked separately at flapjack-uxjg.
        // Preserve the existing density policy, evaluated over all matches.
        let total = if density_policy {
            json!(if case["label"] == "minimum_radius" {
                1201
            } else {
                1000
            })
        } else {
            case["total"].clone()
        };
        let response = post_search(&app, name, case["searchParams"].clone(), None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["nbHits"], total, "{label}/{} count", case["label"]);
        let expected: Vec<String> = serde_json::from_value(case["ids"].clone()).unwrap();
        assert_eq!(hit_ids(&body), expected, "{label}/{} order", case["label"]);
        if density_policy {
            let (even, odd, radius) = if case["label"] == "minimum_radius" {
                (601, 600, "150000")
            } else {
                (500, 500, "111194")
            };
            assert_eq!(body["facets"], json!({"bucket":{"even":even,"odd":odd}}));
            assert_eq!(body["automaticRadius"], radius);
        } else if let Some(facets) = case.get("facets") {
            assert_eq!(&body["facets"], facets, "{label}/{} facets", case["label"]);
        }
    }
}

#[tokio::test]
async fn algolia_global_ranking_geo_before_retention() {
    assert_geo_builtin_reference("geo", false).await;
}
#[tokio::test]
async fn algolia_global_ranking_builtin_before_retention() {
    assert_geo_builtin_reference("builtin", false).await;
}

#[tokio::test]
async fn geo_density_policy_counts_and_facets_all_matches() {
    assert_geo_builtin_reference("geo", true).await;
}

#[tokio::test]
async fn algolia_global_ranking_geo_preserves_typo_priority() {
    assert_geo_builtin_reference("geo_typo", false).await;
}

#[tokio::test]
async fn algolia_builtin_controls_keep_exact_formula_order() {
    let reference: Value =
        serde_json::from_str(include_str!("algolia_builtin_controls.json")).unwrap();
    for phase in reference["phases"].as_array().unwrap() {
        let tmp = TempDir::new().unwrap();
        let state = make_basic_search_state(&tmp);
        let name = "builtin-control";
        state.manager.create_tenant(name).unwrap();
        let settings = serde_json::from_value(phase["settings"].clone()).unwrap();
        save_index_settings(&state, name, &settings);
        state
            .manager
            .add_documents_sync(
                name,
                phase["documents"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|d| Document::from_json(d).unwrap())
                    .collect(),
            )
            .await
            .unwrap();
        let app = search_router(state);
        for case in phase["cases"].as_array().unwrap() {
            let response = post_search(&app, name, case["searchParams"].clone(), None).await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = body_json(response).await;
            assert_eq!(body["nbHits"], case["total"]);
            assert_eq!(
                json!(hit_ids(&body)),
                case["ids"],
                "{}/{}",
                phase["label"],
                case["label"]
            );
        }
    }
}
