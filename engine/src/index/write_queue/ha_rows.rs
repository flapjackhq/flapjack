//! Deterministic HA record preparation and ordered application. No provider I/O.
use super::*;
use crate::error::Result;
use crate::index::{oplog::OpLogEntry, settings::IndexSettings, Index, ManagedIndexWriter};
use crate::FlapjackError;
#[cfg(feature = "vector-search")]
use std::collections::HashMap;
use std::path::Path;

pub(crate) struct PreparedRow {
    pub(crate) payload: serde_json::Value,
    document: Option<tantivy::TantivyDocument>,
    #[cfg(feature = "vector-search")]
    vectors: Option<HashMap<String, Vec<f32>>>,
}

/// Canonicalize a final effect under exactly the settings used for application.
/// Partial updates use the shared pure merger before reaching this final-row seam.
pub(crate) fn prepare_row(
    index: &Index,
    settings: Option<&IndexSettings>,
    op_type: &str,
    payload: &serde_json::Value,
) -> Result<PreparedRow> {
    let mut payload = payload.clone();
    let mut document = None;
    #[cfg(feature = "vector-search")]
    let mut vectors = None;
    match op_type {
        "upsert" => {
            let body = payload
                .get("body")
                .ok_or_else(|| FlapjackError::InvalidDocument("HA upsert has no body".into()))?;
            let mut doc = Document::from_json(body)?;
            if payload
                .get("objectID")
                .is_some_and(|id| id.as_str() != Some(&doc.id))
            {
                return Err(FlapjackError::InvalidDocument(
                    "HA row objectID differs from body".into(),
                ));
            }
            index
                .memory_budget()
                .validate_document_size(serde_json::to_vec(body)?.len())?;
            #[cfg(feature = "vector-search")]
            {
                let configs = parse_embedder_configs(settings, "HA row");
                vectors = process_doc_vectors(&mut doc, body, &configs)
                    .map_err(|failure| FlapjackError::InvalidDocument(failure.message))?;
            }
            #[cfg(not(feature = "vector-search"))]
            doc.fields.remove("_vectors");
            document = Some(index.converter().to_tantivy(&doc, settings)?);
            // Keep validated JSON numbers in their original representation.
            // f32 -> JSON would expand e.g. 0.1 and make a size-admitted row
            // fail identical validation when APPLY re-derives it.
            let mut body = body.clone();
            body.as_object_mut().unwrap().remove("_vectors");
            #[cfg(feature = "vector-search")]
            if let Some(vectors) = &vectors {
                let clean = payload["body"]["_vectors"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(name, _)| vectors.contains_key(*name))
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect();
                body["_vectors"] = serde_json::Value::Object(clean);
            }
            payload["objectID"] = serde_json::Value::String(doc.id);
            payload["body"] = body;
        }
        "delete" => {
            if payload
                .get("objectID")
                .and_then(serde_json::Value::as_str)
                .is_none()
            {
                return Err(FlapjackError::InvalidDocument(
                    "HA delete has no objectID".into(),
                ));
            }
        }
        _ => {
            return Err(FlapjackError::InvalidDocument(format!(
                "not a final record effect: {op_type}"
            )))
        }
    }
    Ok(PreparedRow {
        payload,
        document,
        #[cfg(feature = "vector-search")]
        vectors,
    })
}

pub(crate) struct ApplyRowsContext<'a> {
    pub(crate) manager: &'a crate::IndexManager,
    pub(crate) index: &'a Arc<Index>,
    pub(crate) writer: &'a mut ManagedIndexWriter,
    pub(crate) tenant: &'a str,
    pub(crate) path: &'a Path,
    pub(crate) settings: Option<&'a IndexSettings>,
}

#[cfg(feature = "vector-search")]
fn load_vectors(path: &Path) -> Result<Option<crate::vector::index::VectorIndex>> {
    let folder = path.join(PERSISTED_VECTORS_DIR);
    if !folder.exists() {
        return Ok(None);
    }
    crate::vector::index::VectorIndex::load(&folder, usearch::ffi::MetricKind::Cos)
        .map(Some)
        .map_err(vector_error)
}

#[cfg(feature = "vector-search")]
fn vector_error(error: crate::vector::VectorError) -> FlapjackError {
    FlapjackError::Tantivy(format!("HA row vector application failed: {error}"))
}

/// Apply final rows in sequence order; certify only after native and vector
/// durability. Recovery supplies its checked watermark hook while holding its
/// recovery permit. The live worker is deliberately unchanged in this slice.
pub(crate) fn apply_rows(
    context: ApplyRowsContext<'_>,
    rows: &[OpLogEntry],
    publish_watermark: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let id_field = context.index.inner().schema().get_field("_id")?;
    #[cfg(feature = "vector-search")]
    let mut vectors = if rows.iter().any(|r| {
        matches!(
            r.op_type.as_str(),
            "clear" | "clear_index" | "replace_commit"
        )
    }) {
        // A reset supersedes the stored vector baseline; do not require a
        // discarded old file to be readable before reconstructing replacement.
        None
    } else {
        load_vectors(context.path)?
    };
    for row in rows {
        match row.op_type.as_str() {
            "upsert" | "delete" => {
                let prepared =
                    prepare_row(context.index, context.settings, &row.op_type, &row.payload)?;
                let id = prepared.payload["objectID"].as_str().unwrap();
                context
                    .writer
                    .delete_term(tantivy::Term::from_field_text(id_field, id));
                if let Some(document) = prepared.document {
                    finalization::write_valid_documents(
                        context.writer,
                        &[(id.into(), prepared.payload["body"].clone(), document)],
                    )?;
                }
                #[cfg(feature = "vector-search")]
                {
                    if row.op_type == "delete" {
                        if let Some(index) = vectors.as_mut() {
                            if index.get(id).map_err(vector_error)?.is_some() {
                                index.remove(id).map_err(vector_error)?;
                            }
                        }
                    }
                    for vector in prepared
                        .vectors
                        .into_iter()
                        .flat_map(|names| names.into_values())
                    {
                        if vectors.is_none() {
                            vectors = Some(
                                crate::vector::index::VectorIndex::new(
                                    vector.len(),
                                    usearch::ffi::MetricKind::Cos,
                                )
                                .map_err(vector_error)?,
                            );
                        }
                        vectors
                            .as_mut()
                            .unwrap()
                            .add(id, &vector)
                            .map_err(vector_error)?;
                    }
                }
            }
            "clear" | "clear_index" => {
                context.writer.delete_all_documents()?;
                #[cfg(feature = "vector-search")]
                {
                    vectors = None;
                }
            }
            "replace_stage_vectors" => {
                crate::index::ha_log::metadata::Plan::prepare(
                    context.path,
                    &row.op_type,
                    &row.payload,
                )?
                .apply_entry(context.manager, context.tenant, row.seq)?;
            }
            "replace_commit" => {
                ha_replace::apply(
                    context.manager,
                    context.index,
                    context.writer,
                    context.settings,
                    context.tenant,
                    &serde_json::from_value(row.payload.clone())?,
                    row.seq,
                )?;
                #[cfg(feature = "vector-search")]
                {
                    vectors = load_vectors(context.path)?;
                }
            }
            other => {
                return Err(FlapjackError::InvalidDocument(format!(
                    "not a document recovery row: {other}"
                )))
            }
        }
    }
    let lock = context.manager.ha_record_snapshot_lock(context.tenant);
    let _publication = lock
        .write()
        .map_err(|_| FlapjackError::Io("HA record snapshot lock poisoned".into()))?;
    finalization::commit_writer_with_panic_guard(context.writer, context.tenant, rows.len(), 0, 0)?;
    #[cfg(feature = "vector-search")]
    ha_replace::persist_vectors(
        context.path,
        vectors.as_ref(),
        &parse_embedder_configs(context.settings, context.tenant),
    )?;
    publish_watermark()?;
    context.index.reader().reload()?;
    #[cfg(feature = "vector-search")]
    match vectors {
        Some(vectors) => context.manager.set_vector_index(context.tenant, vectors),
        None => context.manager.clear_ha_record_vectors(context.tenant)?,
    }
    #[cfg(not(feature = "vector-search"))]
    if rows.iter().any(|r| {
        matches!(
            r.op_type.as_str(),
            "clear" | "clear_index" | "replace_commit"
        )
    }) {
        context.manager.clear_ha_record_vectors(context.tenant)?;
    }
    context.index.invalidate_searchable_paths_cache();
    context.manager.invalidate_facet_cache(context.tenant);
    Ok(())
}

#[cfg(test)]
#[path = "ha_rows_tests.rs"]
mod tests;
