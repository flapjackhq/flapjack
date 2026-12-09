use super::*;
use serde_json::{json, Value};

#[tokio::test]
async fn ha_no_effect_task_row_preserves_records_and_advances_its_boundary() {
    let root = tempfile::tempdir().unwrap();
    let manager = crate::IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    manager
        .add_documents_durable(
            "docs",
            vec![Document::from_json(&json!({"objectID":"kept","value":"unchanged"})).unwrap()],
        )
        .await
        .unwrap();
    let index = manager.get_or_load("docs").unwrap();
    manager
        .drain_target_write_queue(&"docs".to_owned())
        .await
        .unwrap();
    let mut writer = index.writer().unwrap();
    let row = OpLogEntry {
        seq: 2,
        timestamp_ms: 1,
        node_id: "writer".into(),
        tenant_id: "docs".into(),
        op_type: "task_complete".into(),
        payload: json!({"_flapjack_ha_task":{"number":701,"ordinal":0,"total":1,"eligible":true}}),
    };
    let mut advanced = false;
    apply_rows(
        ApplyRowsContext {
            manager: &manager,
            index: &index,
            writer: &mut writer,
            tenant: "docs",
            path: &root.path().join("docs"),
            settings: None,
            ha_context: None,
        },
        &[row],
        || {
            advanced = true;
            Ok(())
        },
    )
    .unwrap();
    assert!(advanced, "the no-effect row still owns an APPLY boundary");
    assert_eq!(index.reader().searcher().num_docs(), 1);
    assert_eq!(
        manager
            .get_document("docs", "kept")
            .unwrap()
            .unwrap()
            .to_json()["value"],
        "unchanged"
    );
    drop(writer);
    manager.graceful_shutdown().await;
}

/// Every live record of every segment holds the one-word stamp.
fn assert_stamped(index: &Index, writer: &str) {
    index.reload().unwrap().build();
    let exact = index.inner().schema().get_field("_json_exact").unwrap();
    for reader in index.reader().searcher().segment_readers() {
        assert!(
            crate::index::tag_terms::segment_is_stamped(reader, exact).unwrap(),
            "{writer}: a segment of {} records is unstamped",
            reader.num_docs()
        );
    }
}

/// The HA full-index replacement (`ha_replace::apply`) writes every record
/// through the stamping converter, over records an older engine wrote.
#[tokio::test]
async fn ha_replace_stamps_every_replacement_record() {
    let root = tempfile::tempdir().unwrap();
    let manager = crate::IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    let index = manager.get_or_load("docs").unwrap();
    let stage = crate::index::ha_log::replace_stage::Stage {
        id: "stamp".into(),
        part: 0,
        records: vec![
            json!({"objectID":"r1","title":"lamp"}),
            json!({"objectID":"r2","title":"red lamp"}),
        ],
        vectors: vec![None, None],
    };
    let rows: Vec<OpLogEntry> = [
        (
            "replace_stage_vectors",
            serde_json::to_value(stage).unwrap(),
        ),
        ("replace_commit", json!({"id":"stamp","parts":1})),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (kind, payload))| OpLogEntry {
        seq: i as u64 + 1,
        timestamp_ms: 1,
        node_id: "replace".into(),
        tenant_id: "docs".into(),
        op_type: kind.into(),
        payload,
    })
    .collect();
    let mut writer = index.writer().unwrap();
    apply_rows(
        ApplyRowsContext {
            manager: &manager,
            index: &index,
            writer: &mut writer,
            tenant: "docs",
            path: &root.path().join("docs"),
            settings: None,
            ha_context: None,
        },
        &rows,
        || Ok(()),
    )
    .unwrap();
    drop(writer);
    assert_stamped(&index, "HA replace");
    assert_eq!(index.reader().searcher().num_docs(), 2);
    manager.graceful_shutdown().await;
}

async fn accepted_rows_apply(bodies: Vec<Value>) -> usize {
    let root = tempfile::tempdir().unwrap();
    let manager = crate::IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    let index = manager.get_or_load("docs").unwrap();
    let settings = IndexSettings {
        embedders: Some(std::collections::HashMap::from([(
            "default".into(),
            json!({"source":"userProvided","dimensions":3}),
        )])),
        ..Default::default()
    };
    let mut rows = Vec::new();
    for body in bodies {
        let id = body
            .get("_id")
            .or_else(|| body.get("objectID"))
            .cloned()
            .unwrap_or(Value::Null);
        let input = json!({"objectID":id,"body":body});
        if let Ok(prepared) = prepare_row(&index, Some(&settings), "upsert", &input) {
            // Re-derivation consumes only canonical JSON, never the prepared
            // Tantivy document; the actual application must also accept it.
            let again = prepare_row(&index, Some(&settings), "upsert", &prepared.payload).unwrap();
            assert_eq!(prepared.payload, again.payload);
            rows.push(OpLogEntry {
                seq: rows.len() as u64 + 1,
                timestamp_ms: 1,
                node_id: "property".into(),
                tenant_id: "docs".into(),
                op_type: "upsert".into(),
                payload: prepared.payload,
            });
        }
    }
    let mut writer = index.writer().unwrap();
    let mut certified = false;
    apply_rows(
        ApplyRowsContext {
            manager: &manager,
            index: &index,
            writer: &mut writer,
            tenant: "docs",
            path: &root.path().join("docs"),
            settings: Some(&settings),
            ha_context: None,
        },
        &rows,
        || {
            certified = true;
            Ok(())
        },
    )
    .unwrap();
    assert!(certified);
    drop(writer);
    assert_stamped(&index, "HA follower row apply");
    for row in &rows {
        let id = row.payload["objectID"].as_str().unwrap();
        let stored = manager.get_document("docs", id).unwrap().unwrap();
        assert!(!stored.fields.contains_key("_vectors"));
        #[cfg(feature = "vector-search")]
        if row.payload["body"].get("_vectors").is_some() {
            assert!(manager
                .get_vector_index("docs")
                .unwrap()
                .read()
                .unwrap()
                .get(id)
                .unwrap()
                .is_some());
        }
    }
    manager.graceful_shutdown().await;
    rows.len()
}

#[tokio::test]
async fn ha_rows_prepare_apply_corpus_invariant() {
    let mut corpus = vec![
        json!({"objectID":"plain","title":"hello"}),
        json!({"objectID":"nested","nested":{"child":[1,null,true,{"x":"y"}]}}),
        json!({"objectID":"unsigned","n":u64::MAX,"null":null}),
        json!({"objectID":"vector","_vectors":{"default":[1.,0.,0.],"unknown":[0.,1.,0.]}}),
        json!({"objectID":"bad-vector","_vectors":{"default":[1.]}}),
    ];
    let base = Document::from_json(&json!({"objectID":"partial","n":2,"tags":["a"]})).unwrap();
    let patch = json!({"n":{"_operation":"Increment","value":3},"tags":{"_operation":"AddUnique","value":["b"]}});
    let merged = crate::index::partial_update::merge_partial_update(
        Some(base),
        "partial",
        patch.as_object().unwrap(),
        false,
    )
    .unwrap()
    .unwrap();
    assert_eq!(merged.to_json()["n"], 5);
    corpus.push(merged.to_json());
    assert!(crate::index::partial_update::merge_partial_update(
        None,
        "missing",
        patch.as_object().unwrap(),
        false
    )
    .unwrap()
    .is_none());
    assert_eq!(
        accepted_rows_apply(corpus).await,
        if cfg!(feature = "vector-search") {
            5
        } else {
            6
        }
    );
}

#[tokio::test]
async fn ha_rows_prepare_apply_seeded_property_invariant() {
    use rand::{Rng, SeedableRng};
    let mut rng = rand::rngs::StdRng::seed_from_u64(0x5a17_ce02);
    let bodies = (0..192).map(|i| {
        let mut body = json!({"objectID":format!("random-{i}"),"title":format!("value {}",rng.gen::<u64>()),
            "n":rng.gen::<i64>(),"bool":rng.gen::<bool>(),"nested":{"array":[rng.gen::<u32>(),null,"text"]}});
        if i%3==0 { body["_vectors"]=json!({"default":[rng.gen::<f32>(),1.,0.],"unknown":[1.,0.,0.]}); }
        if i%11==0 { body["_vectors"]=json!({"default":[1.]}); }
        body
    }).collect();
    let accepted = accepted_rows_apply(bodies).await;
    assert_eq!(
        accepted,
        if cfg!(feature = "vector-search") {
            174
        } else {
            192
        }
    );
}

#[tokio::test]
async fn ha_rows_ordered_effects_keep_last_document_and_vector() {
    let root = tempfile::tempdir().unwrap();
    let manager = crate::IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    let index = manager.get_or_load("docs").unwrap();
    let settings = IndexSettings {
        embedders: Some(std::collections::HashMap::from([(
            "default".into(),
            json!({"source":"userProvided","dimensions":3}),
        )])),
        ..Default::default()
    };
    let operations = [
        (
            "upsert",
            json!({"objectID":"gone","body":{"objectID":"gone","title":"old","_vectors":{"default":[0.,0.,1.]}}}),
        ),
        ("delete", json!({"objectID":"gone"})),
        ("delete", json!({"objectID":"kept"})),
        (
            "upsert",
            json!({"objectID":"kept","body":{"objectID":"kept","title":"first","_vectors":{"default":[0.,1.,0.]}}}),
        ),
        (
            "upsert",
            json!({"objectID":"kept","body":{"objectID":"kept","title":"last","_vectors":{"default":[1.,0.,0.]}}}),
        ),
    ];
    let rows = operations
        .into_iter()
        .enumerate()
        .map(|(i, (kind, payload))| OpLogEntry {
            seq: i as u64 + 1,
            timestamp_ms: 1,
            node_id: "order".into(),
            tenant_id: "docs".into(),
            op_type: kind.into(),
            payload,
        })
        .collect::<Vec<_>>();
    let mut writer = index.writer().unwrap();
    apply_rows(
        ApplyRowsContext {
            manager: &manager,
            index: &index,
            writer: &mut writer,
            tenant: "docs",
            path: &root.path().join("docs"),
            settings: Some(&settings),
            ha_context: None,
        },
        &rows,
        || Ok(()),
    )
    .unwrap();
    drop(writer);
    assert!(manager.get_document("docs", "gone").unwrap().is_none());
    assert_eq!(
        manager
            .get_document("docs", "kept")
            .unwrap()
            .unwrap()
            .to_json()["title"],
        "last"
    );
    assert_eq!(index.reader().searcher().num_docs(), 1);
    #[cfg(feature = "vector-search")]
    assert_eq!(
        manager
            .get_vector_index("docs")
            .unwrap()
            .read()
            .unwrap()
            .get("kept")
            .unwrap(),
        Some(vec![1., 0., 0.])
    );
    #[cfg(feature = "vector-search")]
    {
        let disk = crate::vector::index::VectorIndex::load(
            &root.path().join("docs/vectors"),
            usearch::ffi::MetricKind::Cos,
        )
        .unwrap();
        assert!(disk.get("gone").unwrap().is_none());
        assert_eq!(disk.get("kept").unwrap(), Some(vec![1., 0., 0.]));
        assert!(manager
            .get_vector_index("docs")
            .unwrap()
            .read()
            .unwrap()
            .get("gone")
            .unwrap()
            .is_none());
    }
    manager.graceful_shutdown().await;
}

#[cfg(feature = "vector-search")]
#[tokio::test]
async fn ha_rows_near_limit_nonexact_vectors_remain_repreparable_and_apply() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("docs");
    std::fs::create_dir(&path).unwrap();
    let budget = Arc::new(crate::index::memory::MemoryBudget::new(
        crate::index::memory::MemoryBudgetConfig {
            max_doc_mb: 1,
            ..Default::default()
        },
    ));
    let index = Arc::new(
        Index::create_with_budget(
            &path,
            crate::index::schema::Schema::builder().build(),
            budget,
        )
        .unwrap(),
    );
    let manager = crate::IndexManager::new(root.path());
    let settings = IndexSettings {
        embedders: Some(std::collections::HashMap::from([(
            "default".into(),
            json!({"source":"userProvided","dimensions":3}),
        )])),
        ..Default::default()
    };
    let mut body = json!({"_id":"near-limit","padding":"","_vectors":{"default":[0.1,0.2,0.3]}});
    let overhead = serde_json::to_vec(&body).unwrap().len();
    body["padding"] = Value::String("x".repeat(1024 * 1024 - overhead));
    assert_eq!(serde_json::to_vec(&body).unwrap().len(), 1024 * 1024);
    let prepared = prepare_row(
        &index,
        Some(&settings),
        "upsert",
        &json!({"objectID":"near-limit","body":body}),
    )
    .unwrap();
    let again = prepare_row(&index, Some(&settings), "upsert", &prepared.payload)
        .expect("a size-admitted row must remain valid after deterministic re-derivation");
    assert_eq!(again.payload, prepared.payload);
    let row = OpLogEntry {
        seq: 1,
        timestamp_ms: 1,
        node_id: "limit".into(),
        tenant_id: "docs".into(),
        op_type: "upsert".into(),
        payload: prepared.payload,
    };
    let mut writer = index.writer().unwrap();
    apply_rows(
        ApplyRowsContext {
            manager: &manager,
            index: &index,
            writer: &mut writer,
            tenant: "docs",
            path: &path,
            settings: Some(&settings),
            ha_context: None,
        },
        &[row],
        || Ok(()),
    )
    .unwrap();
    drop(writer);
    assert_eq!(index.reader().searcher().num_docs(), 1);
    assert_eq!(
        manager
            .get_vector_index("docs")
            .unwrap()
            .read()
            .unwrap()
            .get("near-limit")
            .unwrap(),
        Some(vec![0.1, 0.2, 0.3])
    );
    manager.graceful_shutdown().await;
}

#[cfg(feature = "vector-search")]
async fn warm_plain_group_with_nonregular_vector_files(overwrite: bool) {
    let root = tempfile::tempdir().unwrap();
    let manager = crate::IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    let index = manager.get_or_load("docs").unwrap();
    manager.drain_all_write_queues().await.unwrap();
    let path = root.path().join("docs");
    let settings = IndexSettings {
        embedders: Some(std::collections::HashMap::from([(
            "default".into(),
            json!({"source":"userProvided","dimensions":3}),
        )])),
        ..Default::default()
    };
    settings.save(path.join("settings.json")).unwrap();
    let row = |seq, id: &str, body| OpLogEntry {
        seq,
        timestamp_ms: 1,
        node_id: "vector-no-io".into(),
        tenant_id: "docs".into(),
        op_type: "upsert".into(),
        payload: json!({"objectID":id,"body":body}),
    };
    let mut writer = index.writer().unwrap();
    apply_rows(
        ApplyRowsContext {
            manager: &manager,
            index: &index,
            writer: &mut writer,
            tenant: "docs",
            path: &path,
            settings: Some(&settings),
            ha_context: None,
        },
        &[row(
            1,
            "seed",
            json!({"objectID":"seed","marker":"before","_vectors":{"default":[1.,0.,0.]}}),
        )],
        || Ok(()),
    )
    .unwrap();
    let cache = manager.get_vector_index("docs").unwrap();
    let directory = path.join("vectors");
    let backup = root.path().join("saved-vectors");
    std::fs::create_dir(&backup).unwrap();
    let files = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (entry.file_name(), std::fs::read(entry.path()).unwrap())
        })
        .collect::<Vec<_>>();
    assert!(!files.is_empty());
    // A directory in place of each regular file refuses reads even for root.
    // Restore every file before any assertion or restart, including on failure.
    for (name, _) in &files {
        std::fs::rename(directory.join(name), backup.join(name)).unwrap();
        std::fs::create_dir(directory.join(name)).unwrap();
    }
    let id = if overwrite { "seed" } else { "unrelated" };
    let mut certified = false;
    let result = apply_rows(
        ApplyRowsContext {
            manager: &manager,
            index: &index,
            writer: &mut writer,
            tenant: "docs",
            path: &path,
            settings: Some(&settings),
            ha_context: None,
        },
        &[row(2, id, json!({"objectID":id,"marker":"after"}))],
        || {
            certified = true;
            Ok(())
        },
    );
    for (name, _) in &files {
        std::fs::remove_dir(directory.join(name)).unwrap();
        std::fs::rename(backup.join(name), directory.join(name)).unwrap();
    }
    drop(writer);
    let cache_unchanged = Arc::ptr_eq(&cache, &manager.get_vector_index("docs").unwrap());
    manager.graceful_shutdown().await;
    assert!(
        result.is_ok(),
        "plain group opened a vector file: {result:?}"
    );
    assert!(certified && cache_unchanged);
    for (name, bytes) in &files {
        assert_eq!(&std::fs::read(directory.join(name)).unwrap(), bytes);
    }
    assert_eq!(
        cache.read().unwrap().get("seed").unwrap(),
        Some(vec![1., 0., 0.])
    );
    drop(manager);
    let reopened = crate::IndexManager::new(root.path());
    assert_eq!(
        reopened
            .get_document("docs", id)
            .unwrap()
            .unwrap()
            .to_json()["marker"],
        "after"
    );
    assert_eq!(
        reopened
            .get_vector_index("docs")
            .unwrap()
            .read()
            .unwrap()
            .get("seed")
            .unwrap(),
        Some(vec![1., 0., 0.])
    );
    reopened.graceful_shutdown().await;
}

#[cfg(feature = "vector-search")]
#[tokio::test]
async fn ha_rows_plain_unrelated_upsert_never_reads_nonregular_vector_files() {
    warm_plain_group_with_nonregular_vector_files(false).await;
}

#[cfg(feature = "vector-search")]
#[tokio::test]
async fn ha_rows_plain_reupsert_keeps_prior_vector_without_reading_files() {
    warm_plain_group_with_nonregular_vector_files(true).await;
}

#[cfg(feature = "vector-search")]
#[tokio::test]
async fn ha_rows_cold_plain_group_initializes_existing_vector_folder_once() {
    let root = tempfile::tempdir().unwrap();
    let manager = crate::IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    let index = manager.get_or_load("docs").unwrap();
    manager.drain_all_write_queues().await.unwrap();
    let path = root.path().join("docs");
    let mut baseline =
        crate::vector::index::VectorIndex::new(3, usearch::ffi::MetricKind::Cos).unwrap();
    baseline.add("stored", &[1., 0., 0.]).unwrap();
    baseline.save(&path.join("vectors")).unwrap();
    assert!(manager.get_vector_index("docs").is_none());
    let before = std::fs::read(path.join("vectors/index.usearch")).unwrap();
    let row = OpLogEntry {
        seq: 1,
        timestamp_ms: 1,
        node_id: "cold-plain".into(),
        tenant_id: "docs".into(),
        op_type: "upsert".into(),
        payload: json!({"objectID":"plain","body":{"objectID":"plain","marker":"new"}}),
    };
    let mut writer = index.writer().unwrap();
    apply_rows(
        ApplyRowsContext {
            manager: &manager,
            index: &index,
            writer: &mut writer,
            tenant: "docs",
            path: &path,
            settings: None,
            ha_context: None,
        },
        &[row],
        || Ok(()),
    )
    .unwrap();
    drop(writer);
    let loaded = manager.get_vector_index("docs").unwrap();
    assert_eq!(
        loaded.read().unwrap().get("stored").unwrap(),
        Some(vec![1., 0., 0.])
    );
    assert_eq!(
        std::fs::read(path.join("vectors/index.usearch")).unwrap(),
        before
    );
    assert_eq!(
        manager
            .get_document("docs", "plain")
            .unwrap()
            .unwrap()
            .to_json()["marker"],
        "new"
    );
    manager.graceful_shutdown().await;
}

/// An applied batch's new segment gets its static rank arrays before the
/// apply returns, as an ordinary commit's does.
#[tokio::test]
async fn applied_rows_build_static_rank_arrays() {
    let root = tempfile::tempdir().unwrap();
    let manager = crate::IndexManager::new(root.path());
    manager.create_tenant("docs").unwrap();
    let settings = IndexSettings {
        custom_ranking: Some(vec!["desc(pop)".into()]),
        ..Default::default()
    };
    settings
        .save(root.path().join("docs").join("settings.json"))
        .unwrap();
    let index = manager.get_or_load("docs").unwrap();
    let rows = (0..3)
        .map(|i| OpLogEntry {
            seq: i + 1,
            timestamp_ms: 1,
            node_id: "ranks".into(),
            tenant_id: "docs".into(),
            op_type: "upsert".into(),
            payload: json!({"objectID": format!("r{i}"), "body": {"objectID": format!("r{i}"), "pop": i}}),
        })
        .collect::<Vec<_>>();
    let mut writer = index.writer().unwrap();
    apply_rows(
        ApplyRowsContext {
            manager: &manager,
            index: &index,
            writer: &mut writer,
            tenant: "docs",
            path: &root.path().join("docs"),
            settings: Some(&settings),
            ha_context: None,
        },
        &rows,
        || Ok(()),
    )
    .unwrap();
    drop(writer);
    assert_eq!(index.reader().searcher().num_docs(), 3);
    assert!(
        index
            .ranking_columns
            .ready_for_test(&["pop"], index.reader()),
        "the applied rows' segment has no rank arrays"
    );
}

#[tokio::test]
async fn no_effect_rows_do_no_native_commit_reload_or_facet_invalidation() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let root = tempfile::tempdir().unwrap();
    let manager = crate::IndexManager::new(root.path());
    let tenant = "no_effect_rows_native_counts";
    manager.create_tenant(tenant).unwrap();
    let index = manager.get_or_load(tenant).unwrap();
    manager.drain_all_write_queues().await.unwrap();
    let key = crate::index::FacetCacheKey::new(tenant, "fixture", "", vec![]);
    manager.facet_cache.insert(
        key.clone(),
        Arc::new((
            Instant::now(),
            0,
            Default::default(),
            Default::default(),
            true,
            1024,
            true, // Exact cached counts.
        )),
    );
    let commits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&commits);
    let _hook = finalization::set_before_tantivy_commit_hook_for_test(
        tenant,
        Arc::new(move |_| {
            counted.fetch_add(1, Ordering::Relaxed);
        }),
    );
    let reloads = index.reload_count_for_test.load(Ordering::Relaxed);
    let mut writer = index.writer().unwrap();
    let mut boundaries = 0;
    for seq in 1..=8 {
        let row = OpLogEntry {
            seq,
            timestamp_ms: 1,
            node_id: "writer".into(),
            tenant_id: tenant.into(),
            op_type: "task_complete".into(),
            payload: json!({"_flapjack_ha_task":{"number":700+seq,"ordinal":0,"total":1,"eligible":true}}),
        };
        apply_rows(
            ApplyRowsContext {
                manager: &manager,
                index: &index,
                writer: &mut writer,
                tenant,
                path: &root.path().join(tenant),
                settings: None,
                ha_context: None,
            },
            &[row],
            || {
                boundaries += 1;
                Ok(())
            },
        )
        .unwrap();
    }
    drop(writer);
    manager.graceful_shutdown().await;
    assert_eq!(boundaries, 8);
    assert_eq!(
        commits.load(Ordering::Relaxed),
        0,
        "marker-only APPLY committed native state"
    );
    assert_eq!(
        index.reload_count_for_test.load(Ordering::Relaxed),
        reloads,
        "marker-only APPLY reloaded readers"
    );
    assert!(
        manager.facet_cache.contains_key(&key),
        "marker-only APPLY invalidated facets"
    );
}

#[tokio::test]
async fn follower_no_effect_rows_stay_inside_the_surrounding_document_group() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let root = tempfile::tempdir().unwrap();
    let manager = crate::IndexManager::new(root.path());
    let tenant = "no_effect_follower_counts";
    manager.create_tenant(tenant).unwrap();
    let index = manager.get_or_load(tenant).unwrap();
    let commits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&commits);
    let _hook = finalization::set_before_tantivy_commit_hook_for_test(
        tenant,
        Arc::new(move |_| {
            counted.fetch_add(1, Ordering::Relaxed);
        }),
    );
    let reloads = index.reload_count_for_test.load(Ordering::Relaxed);
    let rows = (1..=10)
        .map(|seq| {
            let mut payload = if seq == 1 || seq == 10 {
                json!({"objectID":seq.to_string(),"body":{"objectID":seq.to_string()}})
            } else {
                json!({})
            };
            crate::index::ha_log::task_numbers::TaskFrame {
                number: 700 + seq as i64,
                ordinal: 0,
                total: 1,
                eligible: true,
            }
            .insert(&mut payload)
            .unwrap();
            OpLogEntry {
                seq,
                timestamp_ms: 1,
                node_id: "source".into(),
                tenant_id: tenant.into(),
                op_type: if seq == 1 || seq == 10 {
                    "upsert"
                } else {
                    "task_complete"
                }
                .into(),
                payload,
            }
        })
        .collect::<Vec<_>>();
    manager.replay_ha_entries(tenant, &rows).await.unwrap();
    manager.graceful_shutdown().await;
    assert_eq!(
        commits.load(Ordering::Relaxed),
        1,
        "markers split one replay group into native commits"
    );
    assert_eq!(
        index.reload_count_for_test.load(Ordering::Relaxed) - reloads,
        1
    );
    assert_eq!(index.reader().searcher().num_docs(), 2);
}

async fn assert_follower_clear_tail(save_after_clear: bool, delete_only: bool) {
    let root = tempfile::tempdir().unwrap();
    let manager = crate::IndexManager::new(root.path());
    manager.create_tenant("clear-follower").unwrap();
    let index = manager.get_or_load("clear-follower").unwrap();
    let mut writer = index.writer().unwrap();
    let mut operations = vec![
        (
            "upsert",
            json!({"objectID":"must-be-gone","body":{"objectID":"must-be-gone","title":"old"}}),
        ),
        ("clear_index", json!({"index_name":"clear-follower"})),
    ];
    if delete_only {
        operations.splice(
            0..1,
            [
                ("delete", json!({"objectID":"a"})),
                ("delete", json!({"objectID":"b"})),
                ("delete", json!({"objectID":"must-be-gone"})),
            ],
        );
    }
    if save_after_clear {
        operations.push(("upsert", json!({"objectID":"must-be-gone","body":{"objectID":"must-be-gone","title":"after-clear"}})));
    }
    let rows: Vec<OpLogEntry> = operations
        .into_iter()
        .enumerate()
        .map(|(i, (op, payload))| OpLogEntry {
            seq: i as u64 + 1,
            timestamp_ms: i as u64 + 1,
            node_id: "source".into(),
            tenant_id: "clear-follower".into(),
            op_type: op.into(),
            payload,
        })
        .collect();
    apply_rows(
        ApplyRowsContext {
            manager: &manager,
            index: &index,
            writer: &mut writer,
            tenant: "clear-follower",
            path: &root.path().join("clear-follower"),
            settings: None,
            ha_context: None,
        },
        &rows,
        || Ok(()),
    )
    .unwrap();
    assert_eq!(
        index.reader().searcher().num_docs(),
        u64::from(save_after_clear),
        "follower clear must preserve the ordered suffix; delete_only={delete_only}"
    );
    let doc = manager
        .get_document("clear-follower", "must-be-gone")
        .unwrap();
    if save_after_clear {
        assert_eq!(doc.unwrap().to_json()["title"], "after-clear");
    } else {
        assert!(doc.is_none());
    }
}

#[tokio::test]
async fn follower_apply_clear_discards_uncommitted_tail_adds() {
    assert_follower_clear_tail(false, false).await;
}

#[tokio::test]
async fn follower_apply_clear_then_same_id_save_has_one_record() {
    assert_follower_clear_tail(true, false).await;
}

#[tokio::test]
async fn follower_apply_delete_only_clear_keeps_later_save() {
    assert_follower_clear_tail(true, true).await;
}
