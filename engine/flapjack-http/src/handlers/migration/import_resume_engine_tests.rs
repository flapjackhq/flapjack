//! Count engine writes, rather than deduplicated final rows or source reads.
use super::*;

#[derive(Default)]
struct Writes {
    documents: Mutex<HashMap<String, usize>>,
    tasks: AtomicUsize,
}

impl Writes {
    fn hooks(self: &Arc<Self>) -> ImportTestHooks {
        let before = Arc::clone(self);
        let after = Arc::clone(self);
        ImportTestHooks::default()
            .with_before_document_batch_write(move |documents| {
                let mut seen = before.documents.lock().unwrap();
                for document in documents {
                    *seen.entry(document.id.clone()).or_default() += 1;
                }
                Ok(())
            })
            .with_after_document_batch_write(move |_| {
                after.tasks.fetch_add(1, Ordering::SeqCst);
            })
    }

    fn assert_empty(&self) {
        assert!(self.documents.lock().unwrap().is_empty());
        assert_eq!(self.tasks.load(Ordering::SeqCst), 0);
    }
}

async fn interrupted(state: &Arc<crate::handlers::AppState>, writes: &Arc<Writes>) -> uuid::Uuid {
    let job = state
        .migration_runner
        .submit_algolia_import_with_test_hooks_for_owner(
            valid_request(),
            Some(resume_owner_identity_for_admin_key()),
            |_| Ok(interrupted_resume_source_reader_script()),
            writes.hooks(),
        )
        .await
        .unwrap()
        .0;
    wait_for_resume_interruption(state, job).await;
    wait_for_active_count(state, 0).await;
    writes.assert_empty();
    assert!(!state.manager.base_path.join(TARGET_INDEX).exists());
    job
}

fn resumed_reader(changed_revision: bool) -> ScriptedSourceReader {
    let documents = resume_expected_target_ids()
        .into_iter()
        .map(|id| resume_document(&id))
        .collect();
    let mut reader = hermetic_source_reader_with_settings_and_pages(
        json!({"searchableAttributes":["title"],"attributesForFaceting":["category"]}),
        vec![documents],
    );
    for record in &mut reader.quiescent_records {
        record.updated_at = if changed_revision {
            "2026-07-31T00:00:00Z"
        } else {
            "2026-07-30T00:00:00Z"
        }
        .into();
    }
    reader
}

fn payload() -> serde_json::Value {
    json!({"appId":SOURCE_APP_ID,"apiKey":"fresh-local-resume-key","sourceIndex":SOURCE_INDEX})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn import_resume_engine_checkpoint_and_revision_refusals_write_nothing() {
    for changed_revision in [false, true] {
        let root = TempDir::new().unwrap();
        let state = TestStateBuilder::new(&root).with_analytics().build_shared();
        let writes = Arc::new(Writes::default());
        let job = interrupted(&state, &writes).await;
        let spool = SpoolStore::new(&state.manager.base_path, SpoolLimits::default()).unwrap();
        let reached = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let signal = Arc::clone(&reached);
        let gate = Arc::clone(&release);
        let factory = TestMigrationSourceReaderFactory::new(move |_| {
            Ok(Box::new(BlockingSourceReader::new(
                resumed_reader(changed_revision),
                Arc::clone(&signal),
                Arc::clone(&gate),
            )))
        })
        .with_import_test_hooks(writes.hooks());
        let app = privacy_scrub_test_router(
            &root,
            Arc::clone(&state),
            Arc::new(KeyStore::load_or_create(root.path(), "admin-key")),
        )
        .layer(Extension(factory));
        let call =
            tokio::spawn(
                async move { post_resume_request(&app, "admin-key", job, payload()).await },
            );
        tokio::time::timeout(Duration::from_secs(5), reached.notified())
            .await
            .unwrap();
        if !changed_revision {
            // The HTTP path has captured the old checkpoint. Rotate its durable
            // owner before the real claim, without changing any source record.
            let path = spool.job_dir(job).join("manifest.json");
            let mut manifest: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            manifest["checkpoint_handle"] = json!(uuid::Uuid::new_v4().simple().to_string());
            fs::write(path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
        }
        let before = directory_snapshot(&state.manager.base_path.join(SPOOL_ROOT));
        release.notify_waiters();
        let response = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .unwrap()
            .unwrap();
        let status = response.status();
        let body = body_json(response).await;
        writes.assert_empty();
        assert!(!state.manager.base_path.join(TARGET_INDEX).exists());
        assert_eq!(state.migration_runner.active_count_for_test(), 0);
        assert_eq!(
            directory_snapshot(&state.manager.base_path.join(SPOOL_ROOT)),
            before
        );
        state.manager.graceful_shutdown().await;
        assert_eq!(
            status,
            if changed_revision {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::NOT_FOUND
            }
        );
        assert_eq!(
            body["message"],
            json!(if changed_revision {
                "migration spool error: SourceIdentityMismatch"
            } else {
                "migration spool error: CheckpointHandleNotFound"
            })
        );
        assert!(
            body.get("code").is_none(),
            "these native refusals have no application code"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn import_resume_engine_competing_prevalidated_claims_write_every_document_once() {
    let root = TempDir::new().unwrap();
    let state = TestStateBuilder::new(&root).with_analytics().build_shared();
    let writes = Arc::new(Writes::default());
    let job = interrupted(&state, &writes).await;
    let reached = [Arc::new(Notify::new()), Arc::new(Notify::new())];
    let signals = reached.clone();
    let release = Arc::new(Notify::new());
    let gate = Arc::clone(&release);
    let builds = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&builds);
    let factory = TestMigrationSourceReaderFactory::new(move |_| {
        let position = count.fetch_add(1, Ordering::SeqCst);
        assert!(position < 2, "no implicit extra resume delivery");
        Ok(Box::new(BlockingSourceReader::new(
            resumed_reader(false),
            Arc::clone(&signals[position]),
            Arc::clone(&gate),
        )))
    })
    .with_import_test_hooks(writes.hooks());
    let app = privacy_scrub_test_router(
        &root,
        Arc::clone(&state),
        Arc::new(KeyStore::load_or_create(root.path(), "admin-key")),
    )
    .layer(Extension(factory));
    let first_app = app.clone();
    let first =
        tokio::spawn(
            async move { post_resume_request(&first_app, "admin-key", job, payload()).await },
        );
    let second =
        tokio::spawn(async move { post_resume_request(&app, "admin-key", job, payload()).await });
    for signal in reached {
        tokio::time::timeout(Duration::from_secs(5), signal.notified())
            .await
            .unwrap();
    }
    // Both real HTTP calls resolved the same interrupted job/checkpoint before
    // either claim. This exercises the manifest race, not only an active loser.
    release.notify_waiters();
    let first = tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .unwrap()
        .unwrap();
    let mut answers = Vec::new();
    for response in [first, second] {
        answers.push((response.status(), body_json(response).await));
    }
    assert_eq!(
        answers
            .iter()
            .filter(|(status, _)| *status == StatusCode::ACCEPTED)
            .count(),
        1
    );
    wait_for_terminal_phase(&state, job, MigrationDisposition::Succeeded).await;
    wait_for_active_count(&state, 0).await;
    let expected = resume_expected_target_ids();
    let seen = writes.documents.lock().unwrap().clone();
    assert_eq!(seen.keys().cloned().collect::<HashSet<_>>(), expected);
    assert!(
        seen.values().all(|count| *count == 1),
        "native write counts: {seen:?}"
    );
    assert!(writes.tasks.load(Ordering::SeqCst) > 0);
    assert_eq!(
        state
            .manager
            .get_or_load(TARGET_INDEX)
            .unwrap()
            .reader()
            .searcher()
            .num_docs(),
        6
    );
    for id in expected {
        assert!(state
            .manager
            .get_document(TARGET_INDEX, &id)
            .unwrap()
            .is_some());
    }
    state.manager.graceful_shutdown().await;
    // Compare the exact loser wire answer only AFTER recording successful
    // completion and physical write counts, so an error cannot hide a replay.
    let loser = answers
        .into_iter()
        .find(|(status, _)| *status != StatusCode::ACCEPTED)
        .unwrap();
    assert_eq!(loser.0, StatusCode::CONFLICT, "loser body: {:?}", loser.1);
    assert_eq!(loser.1["code"], json!("migration_resume_claim_conflict"));
}
