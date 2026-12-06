use super::*;
use serde_json::{json, Value};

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
