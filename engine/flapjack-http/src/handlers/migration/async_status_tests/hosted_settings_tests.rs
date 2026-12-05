use super::*;

fn policy_source(settings: serde_json::Value) -> ScriptedSourceReader {
    let mut reader = ScriptedSourceReader::new("LOCALMIGRATIONTEST", "source_products");
    let record = AlgoliaIndexRecord {
        name: "source_products".into(),
        entries: 2,
        updated_at: "2026-07-16T00:00:00Z".into(),
        pending_task: false,
    };
    reader.push_quiescent(record.clone());
    let documents = vec![vec![
        json!({"objectID":"doc-1","title":"Quartz adapter","mode":"ordinary record value"}),
        json!({"objectID":"doc-2","title":"Velvet compass"}),
    ]];
    reader.push_pass(settings.clone(), documents.clone(), vec![], vec![]);
    reader.push_pass(settings, documents, vec![], vec![]);
    reader.push_quiescent(record);
    reader
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_source_import_rejects_native_settings_before_create_or_replace() {
    let mut admitted = Vec::new();
    for (field, value) in [
        ("embedders", json!({})),
        ("mode", json!("neuralSearch")),
        ("semanticSearch", json!({"eventSources":["click"]})),
    ] {
        for profile in [ApiProfile::Full, ApiProfile::PaidBetaV5] {
            for overwrite in [false, true] {
                let tmp = TempDir::new().unwrap();
                let state = TestStateBuilder::new(&tmp).build_shared();
                if overwrite {
                    state.manager.create_tenant("policy_target").unwrap();
                    state
                        .manager
                        .add_documents_sync(
                            "policy_target",
                            vec![flapjack::types::Document::from_json(
                                &json!({"objectID":"old","title":"last good"}),
                            )
                            .unwrap()],
                        )
                        .await
                        .unwrap();
                }
                let mut settings = json!({"searchableAttributes":["title"]});
                settings[field] = value.clone();
                let app = migration_job_route_for_profile(
                    "algolia",
                    Arc::clone(&state),
                    Some(TestMigrationSourceReaderFactory::new(move |_| {
                        Ok(Box::new(policy_source(settings.clone())))
                    })),
                    profile,
                );
                let mut payload = algolia_submit_payload("policy_target");
                payload["overwrite"] = json!(overwrite);
                let response =
                    send_submit_request(&app, "policy-owner", "local-policy-key", payload).await;
                assert_eq!(response.status(), StatusCode::ACCEPTED);
                let job = job_uuid_from_submit_response(response).await;
                let terminal =
                    wait_for_route_terminal(&app, job, "policy-owner", "local-policy-key").await;
                if profile == ApiProfile::Full {
                    assert_eq!(
                        terminal["disposition"], "succeeded",
                        "native {field}: {terminal}"
                    );
                    for id in ["doc-1", "doc-2"] {
                        assert_eq!(
                            state
                                .manager
                                .get_document("policy_target", id)
                                .unwrap()
                                .unwrap()
                                .id,
                            id
                        );
                    }
                } else if terminal["disposition"] != "failed" {
                    admitted.push(format!(
                        "{field}, overwrite={overwrite}: {}",
                        terminal["disposition"]
                    ));
                } else {
                    assert_eq!(
                        terminal["errors"][0]["code"], "UnsupportedSourceField",
                        "{terminal}"
                    );
                    if overwrite {
                        assert_eq!(
                            state
                                .manager
                                .get_document("policy_target", "old")
                                .unwrap()
                                .unwrap()
                                .id,
                            "old"
                        );
                        assert!(state
                            .manager
                            .get_document("policy_target", "doc-1")
                            .unwrap()
                            .is_none());
                    } else {
                        assert!(
                            !tmp.path().join("policy_target").exists(),
                            "a rejected import must not publish its target"
                        );
                    }
                }
                state.manager.graceful_shutdown().await;
            }
        }
    }
    assert!(
        admitted.is_empty(),
        "hosted imports published disallowed settings: {admitted:?}"
    );
}

#[tokio::test]
async fn hosted_source_import_preview_reports_the_same_settings_rejections() {
    for field in ["embedders", "mode", "semanticSearch"] {
        let value = match field {
            "embedders" => json!({}),
            "mode" => json!("neuralSearch"),
            _ => json!({"eventSources":["click"]}),
        };
        let mut settings = json!({"searchableAttributes":["title"]});
        settings[field] = value;
        let payload = serde_json::from_value(algolia_submit_payload("preview_target")).unwrap();
        let Json(preview) = preview_source_migration_with_test_reader(
            AsyncMigrationSourceProvider::Algolia,
            payload,
            move |_: &MigrateFromAlgoliaRequest| Ok(policy_source(settings)),
            ApiProfile::PaidBetaV5,
        )
        .await
        .unwrap();
        assert_eq!(preview.report.summary.hard_rejections, 1);
        assert!(preview.report.entries.iter().any(|entry| entry.code
            == translation::ReportCode::UnsupportedSourceField
            && entry.json_path == format!("$.{field}")));
    }
}

fn interrupted_policy_source(settings: serde_json::Value) -> ScriptedSourceReader {
    let mut reader = ScriptedSourceReader::new("LOCALMIGRATIONTEST", "source_products");
    reader.push_quiescent(AlgoliaIndexRecord {
        name: "source_products".into(),
        entries: 2,
        updated_at: "2026-07-16T00:00:00Z".into(),
        pending_task: false,
    });
    let docs = vec![
        json!({"objectID":"doc-1","title":"Quartz adapter","mode":"ordinary record value"}),
        json!({"objectID":"doc-2","title":"Velvet compass"}),
    ];
    reader.push_pass(settings.clone(), vec![docs.clone()], vec![], vec![]);
    reader.push_document_pass_failing_after_page(
        settings,
        vec![vec![docs[0].clone()], vec![docs[1].clone()]],
        1,
        algolia_client::AlgoliaClientError::new(
            algolia_client::AlgoliaErrorKind::Transport,
            "synthetic interruption after a committed page",
        ),
    );
    reader
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_source_import_resume_checks_retained_settings_with_fresh_credentials() {
    let tmp = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&tmp).build_shared();
    let settings = json!({"searchableAttributes":["title"],"mode":"neuralSearch"});
    let initial_settings = settings.clone();
    let original = migration_job_route_for_profile(
        "algolia",
        Arc::clone(&state),
        Some(TestMigrationSourceReaderFactory::new(move |_| {
            Ok(Box::new(interrupted_policy_source(
                initial_settings.clone(),
            )))
        })),
        ApiProfile::Full,
    );
    let response = send_submit_request(
        &original,
        "resume-policy-owner",
        "resume-policy-key",
        algolia_submit_payload("policy_resume_target"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let job = job_uuid_from_submit_response(response).await;
    let spool = import::spool_for_manager(&state.manager).unwrap();
    tokio::time::timeout(ASYNC_STATUS_TERMINAL_TIMEOUT, async {
        loop {
            if !spool.job_dir(job).join("manifest.json").is_file() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                continue;
            }
            let manifest: serde_json::Value =
                serde_json::from_str(&spool.manifest_json(job).unwrap()).unwrap();
            if manifest["lifecycle"] == "Interrupted" {
                break;
            }
            assert!(spool
                .read_migration_phase(job)
                .unwrap()
                .terminal_at
                .is_none());
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("source must interrupt after retaining its captured settings");
    assert_eq!(
        spool.completed_document_ids(job).unwrap(),
        vec!["doc-1".to_string()]
    );
    let hosted = migration_job_route_for_profile(
        "algolia",
        Arc::clone(&state),
        Some(TestMigrationSourceReaderFactory::new(move |_| {
            Ok(Box::new(policy_source(settings.clone())))
        })),
        ApiProfile::PaidBetaV5,
    );
    let mut payload = algolia_submit_payload("policy_resume_target");
    payload["apiKey"] = json!("fresh-local-source-key");
    let response = send_resume_request_with_body(
        &hosted,
        job,
        "resume-policy-owner",
        "resume-policy-key",
        payload,
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let terminal =
        wait_for_route_terminal(&hosted, job, "resume-policy-owner", "resume-policy-key").await;
    assert_eq!(terminal["disposition"], "failed", "{terminal}");
    assert_eq!(terminal["errors"][0]["code"], "UnsupportedSourceField");
    assert_eq!(terminal["errors"][0]["jsonPath"], "$.mode");
    assert_import_outcome_fields_absent(&terminal);
    assert!(!tmp.path().join("policy_resume_target").exists());
    state.manager.graceful_shutdown().await;
}
