//! One native replacement effect shared by the live worker and local recovery.
use super::*;
use crate::index::ha_log::replace_commit::Commit;

pub(crate) fn apply(
    manager: &crate::IndexManager,
    index: &Arc<crate::index::Index>,
    writer: &mut crate::index::ManagedIndexWriter,
    settings: Option<&crate::index::settings::IndexSettings>,
    tenant: &str,
    commit: &Commit,
    sequence: u64,
) -> crate::error::Result<()> {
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
    let snapshot_lock = manager.ha_record_snapshot_lock(tenant);
    let publication = snapshot_lock
        .write()
        .map_err(|_| crate::FlapjackError::Io("HA record snapshot lock poisoned".into()))?;
    #[cfg(feature = "vector-search")]
    persist_vectors(&path, replacement_vectors.as_ref(), &embedders)?;
    writer.commit()?;
    index.reader().reload()?;
    #[cfg(any(test, feature = "fault-injection"))]
    crate::index::ha_log::replace_commit::checkpoint(sequence, "after_reader_before_vectors")?;
    #[cfg(feature = "vector-search")]
    match replacement_vectors {
        Some(vectors) => manager.set_vector_index(tenant, vectors),
        None => manager.clear_ha_record_vectors(tenant)?,
    }
    #[cfg(not(feature = "vector-search"))]
    manager.clear_ha_record_vectors(tenant)?;
    index.invalidate_searchable_paths_cache();
    drop(publication);
    #[cfg(any(test, feature = "fault-injection"))]
    crate::index::ha_log::replace_commit::checkpoint(sequence, "after_commit")?;
    commit.write_marker(&path, sequence)?;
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
    let configs = parse_embedder_configs(settings, tenant);
    let mut accepted = vec![false; stage.records.len()];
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
        accepted[position] = true;
        stage.vectors[position] = vectors.map(|names| names.into_iter().collect());
    }
    for (name, config) in &configs {
        if config.source == crate::vector::config::EmbedderSource::UserProvided {
            continue;
        }
        let template = config.document_template();
        let needed = stage
            .records
            .iter()
            .enumerate()
            .filter(|(position, _)| {
                accepted[*position]
                    && !stage.vectors[*position]
                        .as_ref()
                        .is_some_and(|v| v.contains_key(name))
            })
            .map(|(position, record)| (position.to_string(), template.render(record)))
            .collect::<Vec<_>>();
        let failed = || {
            crate::FlapjackError::InvalidQuery(format!(
                "{}{name}",
                crate::index::ha_log::replace_stage::EMBEDDING_UNAVAILABLE
            ))
        };
        let generated = super::vectors::generate_embedder_vectors(tenant, name, config, &needed)
            .await
            .ok_or_else(failed)?;
        if generated.len() != needed.len() {
            return Err(failed());
        }
        for ((position, _), (key, vector)) in needed.iter().zip(generated) {
            if *position != key
                || vector.is_empty()
                || vector.iter().any(|f| !f.is_finite())
                || config
                    .dimensions
                    .is_some_and(|dimension| vector.len() != dimension)
            {
                return Err(failed());
            }
            let position: usize = position.parse().map_err(|_| failed())?;
            stage.vectors[position]
                .get_or_insert_with(Default::default)
                .insert(name.clone(), vector);
        }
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
        index.reader().reload().unwrap();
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
            &Commit {
                id: "persist".into(),
                parts: 1
            },
            2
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
                &Commit {
                    id: "duplicates".into(),
                    parts: 1,
                },
                2,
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
}
