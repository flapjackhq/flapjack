//! One native replacement effect shared by the live worker and local recovery.
use super::*;
use crate::index::ha_log::replace_commit::Commit;

pub(crate) struct RecordedCommit<'a> {
    pub(crate) commit: &'a Commit,
    pub(crate) sequence: u64,
    pub(crate) context: Option<&'a crate::index::ha_log::HaIndexContext>,
}

pub(crate) fn apply(
    manager: &crate::IndexManager,
    index: &Arc<crate::index::Index>,
    writer: &mut crate::index::ManagedIndexWriter,
    settings: Option<&crate::index::settings::IndexSettings>,
    tenant: &str,
    recorded: RecordedCommit<'_>,
) -> crate::error::Result<()> {
    let RecordedCommit {
        commit,
        sequence,
        context,
    } = recorded;
    let path = manager.base_path.join(tenant);
    #[cfg(feature = "vector-search")]
    let mut replacement_vectors: Option<crate::vector::index::VectorIndex> = None;
    // delete_all rewinds the native operation counter. Preserve any preceding
    // recovery writes first, just as the live queue flushes pending documents.
    writer.commit()?;
    writer.delete_all_documents()?;
    let id_field = index.inner().schema().get_field("_id")?;
    #[cfg(feature = "vector-search")]
    let embedders = parse_embedder_configs(settings, tenant);
    #[cfg(not(feature = "vector-search"))]
    let _ = tenant;
    for part in 0..commit.parts {
        let staged = commit.read_part(&path, part)?;
        for (record, resolved) in staged.records.into_iter().zip(staged.vectors) {
            let document = Document::from_json(&record)?;
            let mut prepared = PreparedWriteOperation::new(String::new(), String::new());
            prepare_document_write(
                &mut WritePreparationContext {
                    index,
                    settings,
                    writer,
                    id_field,
                    #[cfg(feature = "vector-search")]
                    embedder_configs: &embedders,
                },
                &mut prepared,
                document,
                // Validate and convert before staging any delete. A rejected
                // later duplicate must not erase its earlier accepted record.
                DocumentWriteMode::Add,
            );
            for (id, _, native) in prepared.valid_docs {
                #[cfg(feature = "vector-search")]
                update_vectors(&mut replacement_vectors, &id, resolved.as_ref())?;
                #[cfg(not(feature = "vector-search"))]
                if resolved.is_some() {
                    return Err(crate::FlapjackError::InvalidQuery(
                        "replacement needs vector-search support".into(),
                    ));
                }
                writer.delete_term(tantivy::Term::from_field_text(id_field, &id));
                writer.add_document(native)?;
            }
            // Ordinary preparation supplies the identical rejection and duplicate
            // semantics; the durable staged row already owns resolved vectors.
        }
    }
    #[cfg(any(test, feature = "fault-injection"))]
    crate::index::ha_log::replace_commit::checkpoint(sequence, "before_commit")?;
    #[cfg(any(test, feature = "fault-injection"))]
    crate::index::ha_log::replace_commit::checkpoint(sequence, "before_publication")?;
    ha_publication::publish(manager, tenant, context, || {
        #[cfg(feature = "vector-search")]
        persist_vectors(&path, replacement_vectors.as_ref(), &embedders)?;
        writer.commit()?;
        let unbuilt = index.reload()?;
        #[cfg(any(test, feature = "fault-injection"))]
        crate::index::ha_log::replace_commit::checkpoint(sequence, "after_reader_before_vectors")?;
        #[cfg(feature = "vector-search")]
        match replacement_vectors {
            Some(vectors) => manager.set_vector_index(tenant, vectors),
            None => manager.clear_ha_record_vectors(tenant)?,
        }
        #[cfg(not(feature = "vector-search"))]
        manager.clear_ha_record_vectors(tenant)?;
        Ok(unbuilt)
    })?
    // A replacement rewrites every record: build on another thread, after
    // the HA record snapshot lock that searches take.
    .spawn();
    #[cfg(any(test, feature = "fault-injection"))]
    crate::index::ha_log::replace_commit::checkpoint(sequence, "after_commit")?;
    commit.write_marker(&path, sequence)?;
    // Live, follower and recovery effects all end here: note the applied row
    // for its job. The job reads `committed` only once the log holds the row
    // (`IndexManager::decide_replace_jobs`); the note never fails the commit.
    manager
        .ha_replace_jobs()
        .record_applied(tenant, &commit.id, sequence);
    Ok(())
}

/// Resolve only live, newly admitted stages. Position keys keep duplicate
/// objectIDs independent, and retries compare the original records first.
#[cfg(feature = "vector-search")]
pub(super) async fn resolve_vectors(
    index: &crate::index::Index,
    settings: Option<&crate::index::settings::IndexSettings>,
    tenant: &str,
    stage: &mut crate::index::ha_log::replace_stage::Stage,
) -> crate::error::Result<()> {
    if let Some(settings) = settings {
        crate::index::ha_log::validate_user_provided_embedders(settings)?;
    }
    let configs = parse_embedder_configs(settings, tenant);
    for (position, record) in stage.records.iter().enumerate() {
        let mut document = Document::from_json(record)?;
        let Ok(vectors) = process_doc_vectors(&mut document, record, &configs) else {
            continue;
        };
        if index
            .memory_budget()
            .validate_document_size(serde_json::to_vec(record)?.len())
            .is_err()
            || index.converter().to_tantivy(&document, settings).is_err()
        {
            continue;
        }
        stage.vectors[position] = vectors.map(|names| names.into_iter().collect());
    }
    stage.validate()
}

#[cfg(feature = "vector-search")]
fn update_vectors(
    vectors: &mut Option<crate::vector::index::VectorIndex>,
    id: &str,
    resolved: Option<&std::collections::BTreeMap<String, Vec<f32>>>,
) -> crate::error::Result<()> {
    if let Some(index) = vectors.as_mut() {
        // A valid later duplicate with no vector removes the earlier vector.
        if index.get(id).map_err(vector_error)?.is_some() {
            index.remove(id).map_err(vector_error)?;
        }
    }
    for vector in resolved.into_iter().flat_map(|names| names.values()) {
        if vectors.is_none() {
            *vectors = Some(
                crate::vector::index::VectorIndex::new(vector.len(), usearch::ffi::MetricKind::Cos)
                    .map_err(vector_error)?,
            );
        }
        vectors
            .as_mut()
            .unwrap()
            .add(id, vector)
            .map_err(vector_error)?;
    }
    Ok(())
}

#[cfg(feature = "vector-search")]
fn vector_error(error: crate::vector::VectorError) -> crate::FlapjackError {
    crate::FlapjackError::Tantivy(format!("HA replacement vector effect failed: {error}"))
}

/// Strict persistence precedes the row watermark. A failed save cannot certify
/// a replacement; its retained parts allow recovery to reconstruct the set.
#[cfg(feature = "vector-search")]
pub(crate) fn persist_vectors(
    path: &std::path::Path,
    vectors: Option<&crate::vector::index::VectorIndex>,
    configs: &[(String, crate::vector::config::EmbedderConfig)],
) -> crate::error::Result<()> {
    let folder = path.join(PERSISTED_VECTORS_DIR);
    if let Some(vectors) = vectors {
        vectors.save(&folder).map_err(vector_error)?;
        std::fs::File::open(folder.join("index.usearch"))?.sync_all()?;
        crate::vector::config::EmbedderFingerprint::from_configs(configs, vectors.dimensions())
            .save(&folder)?;
        crate::index::utils::sync_directory(&folder)?;
        crate::index::utils::sync_directory(path)?;
    } else {
        match std::fs::remove_dir_all(&folder) {
            Ok(()) => crate::index::utils::sync_directory(path)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

#[cfg(all(test, feature = "vector-search"))]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn replacement_vector_persistence_failure_cannot_publish_commit_marker() {
        let temp = tempfile::tempdir().unwrap();
        let manager = crate::IndexManager::new(temp.path());
        manager.create_tenant("docs").unwrap();
        let index = manager.get_or_load("docs").unwrap();
        let path = temp.path().join("docs");
        let settings = crate::index::settings::IndexSettings {
            embedders: Some(std::collections::HashMap::from([(
                "default".into(),
                json!({"source":"userProvided","dimensions":3}),
            )])),
            ..Default::default()
        };
        let mut writer = index.writer().unwrap();
        let old = Document::from_json(&json!({"objectID":"old","title":"old"})).unwrap();
        writer
            .add_document(index.converter().to_tantivy(&old, Some(&settings)).unwrap())
            .unwrap();
        writer.commit().unwrap();
        index.reload().unwrap().build();
        let mut vectors =
            crate::vector::index::VectorIndex::new(3, usearch::ffi::MetricKind::Cos).unwrap();
        vectors.add("old", &[0., 1., 0.]).unwrap();
        manager.set_vector_index("docs", vectors);
        std::fs::write(path.join(PERSISTED_VECTORS_DIR), b"refuse vector directory").unwrap();
        let stage = crate::index::ha_log::replace_stage::Stage {
            id: "persist".into(),
            part: 0,
            records: vec![
                json!({"objectID":"new","title":"new","_vectors":{"default":[1.,0.,0.]}}),
            ],
            vectors: vec![Some(std::collections::BTreeMap::from([(
                "default".into(),
                vec![1., 0., 0.],
            )]))],
        };
        stage.apply_at(&path, 1).unwrap();
        assert!(apply(
            &manager,
            &index,
            &mut writer,
            Some(&settings),
            "docs",
            RecordedCommit {
                commit: &Commit {
                    id: "persist".into(),
                    parts: 1
                },
                sequence: 2,
                context: None,
            }
        )
        .is_err());
        writer.rollback().unwrap();
        assert!(crate::index::ha_log::replace_commit::marker(&path)
            .unwrap()
            .is_none());
        assert!(path.join("replace/persist/0").is_file());
        assert!(manager.get_document("docs", "old").unwrap().is_some());
        assert!(manager.get_document("docs", "new").unwrap().is_none());
        assert!(manager
            .get_vector_index("docs")
            .unwrap()
            .read()
            .unwrap()
            .get("old")
            .unwrap()
            .is_some());
    }

    /// A replace job copies records read back from a local index; each copy
    /// must hold exactly the attributes its source record was written with.
    #[tokio::test]
    async fn replacement_copies_records_without_inventing_attributes() {
        let temp = tempfile::tempdir().unwrap();
        let manager = crate::IndexManager::new(temp.path());
        let records = [
            json!({"objectID":"plain","v":1}),
            json!({"objectID":"mongo","_id":"m","v":2}),
            json!({"objectID":"same","_id":"same"}),
        ];
        let written: Vec<Document> = records
            .iter()
            .map(|record| Document::from_json(record).unwrap())
            .collect();
        manager.create_tenant("source").unwrap();
        manager
            .add_documents_sync("source", written.clone())
            .await
            .unwrap();
        let mut copied = Vec::new();
        crate::index::ha_log::replace_stage::read_local_records(
            &manager.get_or_load("source").unwrap(),
            |record| {
                copied.push(record);
                true
            },
        )
        .unwrap();
        manager.create_tenant("docs").unwrap();
        let index = manager.get_or_load("docs").unwrap();
        let stage = crate::index::ha_log::replace_stage::Stage {
            id: "copy".into(),
            part: 0,
            vectors: vec![None; copied.len()],
            records: copied,
        };
        stage.apply_at(&temp.path().join("docs"), 1).unwrap();
        let mut writer = index.writer().unwrap();
        let commit = Commit {
            id: "copy".into(),
            parts: 1,
        };
        let recorded = RecordedCommit {
            commit: &commit,
            sequence: 2,
            context: None,
        };
        apply(&manager, &index, &mut writer, None, "docs", recorded).unwrap();
        for source in written {
            let mut copy = manager.get_document("docs", &source.id).unwrap().unwrap();
            copy.fields.remove("objectID"); // the stored filter copy
            assert_eq!(copy.fields, source.fields, "copy of `{}`", source.id);
        }
    }

    #[tokio::test]
    async fn replacement_vectors_follow_accepted_duplicate_order() {
        for (last, title, expected) in [
            (
                json!({"objectID":"same","title":"invalid","_vectors":{"default":[1.]}}),
                "first",
                Some(vec![1., 0., 0.]),
            ),
            (
                json!({"objectID":"same","title":"without"}),
                "without",
                None,
            ),
            (
                json!({"objectID":"same","title":"last","_vectors":{"default":[0.,1.,0.]}}),
                "last",
                Some(vec![0., 1., 0.]),
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let manager = crate::IndexManager::new(temp.path());
            manager.create_tenant("docs").unwrap();
            let index = manager.get_or_load("docs").unwrap();
            let settings = crate::index::settings::IndexSettings {
                embedders: Some(std::collections::HashMap::from([(
                    "default".into(),
                    json!({"source":"userProvided","dimensions":3}),
                )])),
                ..Default::default()
            };
            let mut stage = crate::index::ha_log::replace_stage::Stage {
                id: "duplicates".into(),
                part: 0,
                records: vec![
                    json!({"objectID":"same","title":"first","_vectors":{"default":[1.,0.,0.]}}),
                    last,
                ],
                vectors: vec![None; 2],
            };
            resolve_vectors(&index, Some(&settings), "docs", &mut stage)
                .await
                .unwrap();
            stage.apply_at(&temp.path().join("docs"), 1).unwrap();
            let mut writer = index.writer().unwrap();
            apply(
                &manager,
                &index,
                &mut writer,
                Some(&settings),
                "docs",
                RecordedCommit {
                    commit: &Commit {
                        id: "duplicates".into(),
                        parts: 1,
                    },
                    sequence: 2,
                    context: None,
                },
            )
            .unwrap();
            assert_eq!(
                manager
                    .get_document("docs", "same")
                    .unwrap()
                    .unwrap()
                    .to_json()["title"],
                title
            );
            let actual = manager
                .get_vector_index("docs")
                .and_then(|index| index.read().unwrap().get("same").unwrap());
            assert_eq!(actual, expected);
        }
    }

    /// A replacement builds the replaced records' static rank arrays on its
    /// own thread after it publishes.
    #[tokio::test]
    async fn replacement_builds_static_rank_arrays() {
        let temp = tempfile::tempdir().unwrap();
        let manager = crate::IndexManager::new(temp.path());
        manager.create_tenant("docs").unwrap();
        let settings = crate::index::settings::IndexSettings {
            custom_ranking: Some(vec!["desc(pop)".into()]),
            ..Default::default()
        };
        settings
            .save(temp.path().join("docs").join("settings.json"))
            .unwrap();
        let index = manager.get_or_load("docs").unwrap();
        let stage = crate::index::ha_log::replace_stage::Stage {
            id: "ranks".into(),
            part: 0,
            records: (0..3)
                .map(|i| json!({"objectID": format!("r{i}"), "pop": i}))
                .collect(),
            vectors: vec![None; 3],
        };
        stage.apply_at(&temp.path().join("docs"), 1).unwrap();
        let mut writer = index.writer().unwrap();
        apply(
            &manager,
            &index,
            &mut writer,
            Some(&settings),
            "docs",
            RecordedCommit {
                commit: &Commit {
                    id: "ranks".into(),
                    parts: 1,
                },
                sequence: 2,
                context: None,
            },
        )
        .unwrap();
        drop(writer);
        assert_eq!(index.reader().searcher().num_docs(), 3);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !index
            .ranking_columns
            .ready_for_test(&["pop"], index.reader())
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the replaced records never got rank arrays"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}
