use super::*;

const OWNER_APP: &str = "meili-compat-owner";
const OWNER_KEY: &str = "meili-compat-owner-key";
const TARGET: &str = "meili_compat_products";

fn compat_source(
    settings: serde_json::Value,
) -> MeilisearchSourceReader<ScriptedMeilisearchSource> {
    let documents = [
        json!({"movie_id":"a", "title":"automobile"}),
        json!({"movie_id":"b", "title":"car"}),
        json!({"movie_id":"c", "title":"cartography"}),
    ];
    let pages = documents
        .chunks(2)
        .map(|page| page.to_vec())
        .collect::<Vec<_>>();
    MeilisearchSourceReader::from_source(
        "source_products",
        ScriptedMeilisearchSource::with_passes(
            meilisearch_observation("source_products", "movie_id", 3),
            settings,
            vec![pages.clone(), pages],
        ),
    )
}

async fn import_fixture(
    settings: serde_json::Value,
) -> (TempDir, Arc<AppState>, Uuid, serde_json::Value) {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let factory = TestMigrationSourceReaderFactory::new(move |provider| {
        assert_eq!(provider, AsyncMigrationSourceProvider::Meilisearch);
        Ok(Box::new(compat_source(settings.clone())))
    });
    let app = migration_job_route_for_provider_with_test_source_factory(
        "meilisearch",
        Arc::clone(&state),
        Some(factory),
    );
    let submit = send_submit_request(
        &app,
        OWNER_APP,
        OWNER_KEY,
        meilisearch_submit_payload(TARGET),
    )
    .await;
    assert_eq!(submit.status(), StatusCode::ACCEPTED);
    let job = job_uuid_from_submit_response(submit).await;
    let terminal = wait_for_route_terminal(&app, job, OWNER_APP, OWNER_KEY).await;
    state.migration_runner.drain_active_imports().await;
    (tmp, state, job, terminal)
}

fn ids(state: &AppState, query: &str, query_type: &str) -> Vec<String> {
    let result = state
        .manager
        .search_with_options(
            TARGET,
            query,
            &flapjack::index::SearchOptions {
                query_type: Some(query_type),
                typo_tolerance: Some(false),
                limit: 10,
                ..Default::default()
            },
        )
        .unwrap();
    let mut ids = result
        .documents
        .into_iter()
        .map(|hit| hit.document.id)
        .collect::<Vec<_>>();
    ids.sort();
    ids
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn meilisearch_compat_current_word_position_default_imports() {
    let captured: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../tests/fixtures/meilisearch158-settings.json"
    )))
    .unwrap();
    for settings in [json!({"wordPosition":{"enabled":true}}), captured] {
        let (_tmp, state, _job, terminal) = import_fixture(settings).await;
        assert_eq!(terminal["disposition"], "succeeded", "{terminal}");
        assert_eq!(terminal["settingsApplied"], true);
        assert_eq!(terminal["objectsImported"]["imported"], 3);
        for id in ["a", "b", "c"] {
            assert!(state.manager.get_document(TARGET, id).unwrap().is_some());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn meilisearch_compat_directional_and_reciprocal_searches() {
    for reciprocal in [false, true] {
        let synonyms = if reciprocal {
            json!({"automobile":["car"],"car":["automobile"]})
        } else {
            json!({"automobile":["car"]})
        };
        let (_tmp, state, _job, terminal) =
            import_fixture(json!({"searchableAttributes":["title"],"synonyms":synonyms})).await;
        assert_eq!(terminal["disposition"], "succeeded", "{terminal}");
        assert_eq!(
            ids(&state, "car", "prefixLast"),
            if reciprocal {
                vec!["a", "b", "c"]
            } else {
                vec!["b", "c"]
            }
        );
        // Isolate direction from the separately qualified synonym-prefix behavior.
        assert_eq!(ids(&state, "automobile", "prefixNone"), vec!["a", "b"]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn meilisearch_compat_failed_status_keeps_safe_diagnostics_after_reopen() {
    // Valid custom Meilisearch ordering that the translator already rejects as
    // unrepresentable. It is independent of the new wordPosition setting.
    let (_tmp, state, job, terminal) = import_fixture(json!({
        "rankingRules":["words","wordPosition","typo","attributeRank","exactness"],
        "stopWords":["source-credential-canary", "https://source-private.example/not-a-diagnostic"]
    }))
    .await;
    assert_eq!(terminal["disposition"], "failed");
    assert_eq!(terminal["errors"][0]["code"], "MalformedSettingsPayload");
    assert_eq!(terminal["errors"][0]["resource"], "Settings");
    assert_eq!(terminal["errors"][0]["jsonPath"], "$.rankingRules[1]");
    assert_import_outcome_fields_absent(&terminal);
    let reopened = import::spool_for_manager(&state.manager).unwrap();
    let record = reopened.read_migration_phase(job).unwrap();
    let persisted = serde_json::to_string(&record).unwrap();
    // A late generic failure cannot overwrite the first terminal diagnostics.
    assert_eq!(reopened.fail_migration(job).unwrap(), record);
    let mut legacy = serde_json::to_value(&record).unwrap();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("failure_diagnostics");
    let legacy: MigrationPhaseRecord = serde_json::from_value(legacy).unwrap();
    let legacy_status = serde_json::to_value(AsyncMigrationStatusResponse::from(legacy)).unwrap();
    assert!(legacy_status.get("errors").is_none());
    let readback = serde_json::to_value(AsyncMigrationStatusResponse::from(record)).unwrap();
    assert_eq!(readback["errors"], terminal["errors"]);
    for canary in [
        "source-credential-canary",
        "source-private.example",
        "meili-http-secret-not-used",
    ] {
        assert!(!persisted.contains(canary));
        assert!(!terminal.to_string().contains(canary));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn meilisearch_compat_source_refusal_keeps_first_terminal_diagnostic() {
    use super::super::meilisearch_client::MeilisearchErrorKind;
    for (kind, code) in [
        (MeilisearchErrorKind::Timeout, "MigrationSource.Timeout"),
        (MeilisearchErrorKind::Transport, "MigrationSource.Transport"),
        (MeilisearchErrorKind::Upstream, "MigrationSource.Upstream"),
        (MeilisearchErrorKind::Schema, "MigrationSource.Schema"),
    ] {
        let tmp = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&tmp).build_shared();
        let factory = TestMigrationSourceReaderFactory::new(move |_| {
            let source = ScriptedMeilisearchSource::with_passes(
                meilisearch_observation("source_products", "movie_id", 0),
                json!({}),
                vec![vec![], vec![]],
            )
            .with_access_error(
                super::super::meilisearch_client::MeilisearchClientError::new(
                    kind,
                    "source-credential-canary",
                ),
            );
            Ok(Box::new(MeilisearchSourceReader::from_source(
                "source_products",
                source,
            )))
        });
        let app = migration_job_route_for_provider_with_test_source_factory(
            "meilisearch",
            Arc::clone(&state),
            Some(factory),
        );
        let submit = send_submit_request(
            &app,
            OWNER_APP,
            OWNER_KEY,
            meilisearch_submit_payload(TARGET),
        )
        .await;
        assert_eq!(submit.status(), StatusCode::ACCEPTED);
        let job = job_uuid_from_submit_response(submit).await;
        let terminal = wait_for_route_terminal(&app, job, OWNER_APP, OWNER_KEY).await;
        state.migration_runner.drain_active_imports().await;
        assert_eq!(terminal["disposition"], "failed");
        assert_eq!(terminal["errors"][0]["code"], code);
        assert_eq!(terminal["errors"][0]["resource"], "Source");
        let reopened = import::spool_for_manager(&state.manager).unwrap();
        let record = reopened.read_migration_phase(job).unwrap();
        assert_eq!(record.failure_diagnostics[0].code, code);
        assert_eq!(reopened.fail_migration(job).unwrap(), record);
        for text in [
            serde_json::to_string(&terminal).unwrap(),
            serde_json::to_string(&record).unwrap(),
        ] {
            assert!(!text.contains("source-credential-canary"));
        }
    }
}
