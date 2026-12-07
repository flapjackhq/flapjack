//! Partial updates resolved on the index's write thread.
//!
//! A patch's base is the newest state of its record: an earlier write to it
//! in the same operation, else one staged earlier in the same queue batch,
//! else the record the reader serves, as read before admission when that is
//! still current, else read here. Every earlier batch was committed and
//! the reader reloaded before this batch stages, so no write the thread has
//! accepted is missed. All patches of an operation are merged and their
//! records checked before any of the operation is staged: an operation whose
//! merged record fails a check applies nothing and changes no base.
use super::{DocFailure, PreparedWriteOperation, WriteAction, WriteOp, WritePreparationContext};
use crate::error::Result;
use crate::index::partial_update::{merge_patches, RecordPatches};
use crate::index::record_size::{max_record_bytes, record_size_message};
use crate::index::Index;
use crate::types::{Document, FieldValue};
use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use std::sync::{Arc, Weak};
use tantivy::index::SegmentId;
use tantivy::schema::Field;
use tantivy::{DocAddress, DocId, DocSet, Searcher, SegmentReader, Term, TERMINATED};

/// Decoded bases one batch may hold at once: a number to tune.
const PREFETCH_CAP_BYTES: usize = 64 << 20;

/// A patch's base read before admission, off the write thread, with what
/// tells the write thread whether it is still the record's newest state.
#[derive(Debug)]
pub(crate) struct ReadBase {
    /// The loaded index read. A copy, move or restore onto the tenant loads
    /// another `Index` whose segment ids can match these with other deletes.
    index: Weak<Index>,
    record: Option<Document>,
    /// Where the record was stored; `None` when it was absent.
    at: Option<(SegmentId, DocId)>,
    /// The segments the read saw.
    segments: Arc<HashSet<SegmentId>>,
}

/// Read each patched record's base before admission (blocking reads).
pub(crate) fn read_patch_bases(index: &Arc<Index>, records: &[RecordPatches]) -> Result<()> {
    let searcher = index.reader().searcher();
    let id_field = id_field(index)?;
    let segments = searcher.segment_readers().iter().map(|s| s.segment_id());
    let segments = Arc::new(segments.collect::<HashSet<_>>());
    for record in records {
        let id = &record.object_id;
        let at = live_address(&searcher, id_field, id)?;
        let read = ReadBase {
            index: Arc::downgrade(index),
            record: at.map(|at| decode(index, &searcher, at, id)).transpose()?,
            at: at.map(|at| {
                (
                    searcher.segment_reader(at.segment_ord).segment_id(),
                    at.doc_id,
                )
            }),
            segments: Arc::clone(&segments),
        };
        *record
            .read
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(read);
    }
    Ok(())
}

impl ReadBase {
    /// Still the record's newest committed state: read from this very
    /// `Index`, live where it was read (no committed write replaced or deleted
    /// it), and no segment new since the read holds the id. Reads the delete
    /// bitsets and new segments only.
    fn current(&self, index: &Index, searcher: &Searcher, id: &str) -> Result<bool> {
        if !std::ptr::eq(self.index.as_ptr(), index) {
            return Ok(false);
        }
        let id_field = id_field(index)?;
        let term = Term::from_field_text(id_field, id);
        let mut live = self.at.is_none();
        for segment in searcher.segment_readers() {
            match self.at {
                Some((at, doc)) if at == segment.segment_id() => live = !segment.is_deleted(doc),
                _ if self.segments.contains(&segment.segment_id()) => {}
                _ if live_doc(segment, id_field, &term)?.is_some() => return Ok(false),
                _ => {}
            }
        }
        Ok(live)
    }
}

#[cfg(test)]
pub(super) static BASE_LOOKUPS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Read one record as the reader serves it (`IndexManager::get_document`).
pub(crate) fn read_record(index: &Index, object_id: &str) -> Result<Option<Document>> {
    let searcher = index.reader().searcher();
    match live_address(&searcher, id_field(index)?, object_id)? {
        Some(address) => Ok(Some(decode(index, &searcher, address, object_id)?)),
        None => Ok(None),
    }
}

fn id_field(index: &Index) -> Result<Field> {
    (index.inner().schema().get_field("_id"))
        .map_err(|_| crate::FlapjackError::FieldNotFound("_id".to_string()))
}

fn decode(index: &Index, searcher: &Searcher, at: DocAddress, id: &str) -> Result<Document> {
    let schema = index.inner().schema();
    (index.converter()).from_tantivy(searcher.doc(at)?, &schema, id.to_string())
}

/// Find a record with one term lookup per segment, without scoring.
fn live_address(searcher: &Searcher, id_field: Field, id: &str) -> Result<Option<DocAddress>> {
    let term = tantivy::Term::from_field_text(id_field, id);
    for (segment_ord, segment) in searcher.segment_readers().iter().enumerate() {
        if let Some(doc) = live_doc(segment, id_field, &term)? {
            return Ok(Some(DocAddress::new(segment_ord as u32, doc)));
        }
    }
    Ok(None)
}

/// The live document of one segment that holds `term`.
fn live_doc(segment: &SegmentReader, id_field: Field, term: &Term) -> Result<Option<DocId>> {
    let basic = tantivy::schema::IndexRecordOption::Basic;
    let Some(mut postings) = segment
        .inverted_index(id_field)?
        .read_postings(term, basic)?
    else {
        return Ok(None);
    };
    let mut doc = postings.doc();
    while doc != TERMINATED && segment.is_deleted(doc) {
        doc = postings.advance();
    }
    Ok((doc != TERMINATED).then_some(doc))
}

/// The bytes a decoded record holds: a slot per key and value, plus text
/// (the searcher hides the stored length, and decoded numbers grow most).
fn held_bytes(fields: &HashMap<String, FieldValue>) -> usize {
    fn value(field: &FieldValue) -> usize {
        size_of::<FieldValue>()
            + match field {
                FieldValue::Object(fields) => held_bytes(fields),
                FieldValue::Array(items) => items.iter().map(value).sum(),
                FieldValue::Text(text) | FieldValue::Facet(text) => text.len(),
                _ => 0,
            }
    }
    (fields.iter())
        .map(|(key, field)| size_of::<String>() + key.len() + value(field))
        .sum()
}

/// Bases for the patches of one queue batch: reader records read ahead
/// (`published`, up to `cap` decoded bytes plus one record), and the state
/// an earlier operation of the batch left (`staged`, `None` for a delete,
/// consulted first). All die with the batch.
#[derive(Default)]
pub(super) struct PatchBases {
    remaining: HashMap<String, usize>,
    /// Patched ids the reader holds, in batch order of their first patch,
    /// with each record's address; `found[next..]` are not read yet.
    found: Vec<(String, DocAddress)>,
    next: usize,
    searcher: Option<Searcher>,
    published: HashMap<String, (Option<Document>, usize)>,
    held: usize,
    cap: usize,
    /// Records decoded and their bytes, for the average size.
    decoded: (usize, usize),
    staged: HashMap<String, Option<Document>>,
}

impl PatchBases {
    pub(super) fn for_ops(index: &Index, ops: &[WriteOp]) -> Result<Self> {
        let mut bases = Self {
            cap: PREFETCH_CAP_BYTES,
            ..Self::default()
        };
        let mut order = Vec::new();
        let mut reads = HashMap::new();
        for action in ops.iter().flat_map(|op| &op.actions) {
            if let WriteAction::PartialUpdate(record) = action {
                let count = bases.remaining.entry(record.object_id.clone()).or_default();
                *count += 1;
                if *count == 1 {
                    order.push(record.object_id.clone());
                }
                let mut read = record
                    .read
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(read) = read.take() {
                    reads.entry(record.object_id.clone()).or_insert(read);
                }
            }
        }
        if order.is_empty() {
            return Ok(bases);
        }
        let searcher = index.reader().searcher();
        let id_field = id_field(index)?;
        for object_id in order {
            // A base read before admission that is still current is used
            // as is; it was held since the request, so the cap leaves it out.
            if let Some(read) = reads.remove(&object_id) {
                if read.current(index, &searcher, &object_id)? {
                    bases.published.insert(object_id, (read.record, 0));
                    continue;
                }
            }
            #[cfg(test)]
            BASE_LOOKUPS.lock().unwrap().push(object_id.clone());
            match live_address(&searcher, id_field, &object_id)? {
                Some(address) => bases.found.push((object_id, address)),
                None => drop(bases.published.insert(object_id, (None, 0))),
            }
        }
        bases.searcher = Some(searcher);
        Ok(bases)
    }

    /// Read `object_id`'s record, then the next unread ids in batch order,
    /// as many as the room under the cap holds at the average size read so
    /// far, in (segment, doc) order so records in one doc-store block share
    /// its decompression. False when `object_id` is not unread.
    fn read_ahead(&mut self, index: &Index, object_id: &str) -> Result<bool> {
        let unread = &self.found[self.next..];
        let Some(at) = unread.iter().position(|(id, _)| id == object_id) else {
            return Ok(false);
        };
        self.found.swap(self.next, self.next + at);
        self.read_next(index)?;
        let average = (self.decoded.1 / self.decoded.0.max(1)).max(1);
        let end = (self.next + self.cap.saturating_sub(self.held) / average).min(self.found.len());
        self.found[self.next..end].sort_unstable_by_key(|(_, a)| (a.segment_ord, a.doc_id));
        while self.next < end && self.held < self.cap {
            self.read_next(index)?;
        }
        Ok(true)
    }

    /// Read the next unread record, unless no patch still reads it from the
    /// reader (none remains, or an earlier write of the batch is staged).
    fn read_next(&mut self, index: &Index) -> Result<()> {
        let address = self.found[self.next].1;
        let object_id = std::mem::take(&mut self.found[self.next].0);
        self.next += 1;
        if self.remaining.get(&object_id).is_some_and(|n| *n > 0)
            && !self.staged.contains_key(&object_id)
        {
            let searcher = self.searcher.as_ref().expect("set when an id is found");
            let record = decode(index, searcher, address, &object_id)?;
            let bytes = held_bytes(&record.fields);
            self.held += bytes;
            self.decoded = (self.decoded.0 + 1, self.decoded.1 + bytes);
            self.published.insert(object_id, (Some(record), bytes));
        }
        Ok(())
    }

    fn take_published(&mut self, object_id: &str) -> Option<Option<Document>> {
        let (record, bytes) = self.published.remove(object_id)?;
        self.held -= bytes;
        Some(record)
    }

    fn base(&mut self, index: &Index, object_id: &str) -> Result<Option<Document>> {
        let published = self.take_published(object_id);
        if let Some(staged) = self.staged.get(object_id) {
            return Ok(staged.clone());
        }
        match published {
            Some(published) => Ok(published),
            None if self.read_ahead(index, object_id)? => {
                Ok(self.take_published(object_id).flatten())
            }
            // Taken by an earlier patch that left nothing staged (ignored or
            // refused): the reader still serves the same record.
            None => {
                #[cfg(test)]
                BASE_LOOKUPS.lock().unwrap().push(object_id.to_string());
                read_record(index, object_id)
            }
        }
    }

    /// The record an action writes, and whether it deletes it, when a patch
    /// of that record is still to be resolved in this batch.
    pub(super) fn target(&self, action: &WriteAction) -> Option<(String, bool)> {
        if self.remaining.is_empty() {
            return None;
        }
        let (object_id, deletes) = match action {
            WriteAction::Delete(id) | WriteAction::DeleteNoLwwUpdate(id) => (id, true),
            WriteAction::DeleteWithOrigin { object_id, .. } => (object_id, true),
            WriteAction::Add(doc)
            | WriteAction::Upsert(doc)
            | WriteAction::UpsertNoLwwUpdate(doc)
            | WriteAction::UpsertWithOrigin { doc, .. } => (&doc.id, false),
            _ => return None,
        };
        (self.remaining.get(object_id).copied().unwrap_or(0) > 0)
            .then(|| (object_id.clone(), deletes))
    }

    /// Record what one staged action left for `target`. A record rejected
    /// while staging changed nothing, so its earlier state stays the base.
    pub(super) fn observe(
        &mut self,
        context: &WritePreparationContext<'_>,
        target: Option<(String, bool)>,
        prepared: &PreparedWriteOperation,
        staged_before: usize,
    ) -> Result<()> {
        let Some((object_id, deletes)) = target else {
            return Ok(());
        };
        let state = if deletes {
            None
        } else {
            if prepared.valid_docs.len() == staged_before {
                return Ok(());
            }
            // Decode the staged Tantivy record as a reader would, so a base
            // from this map equals the one a later batch would read.
            let (_, _, staged) = prepared.valid_docs.last().expect("a record was staged");
            Some(context.index.converter().from_tantivy(
                staged.clone(),
                &context.index.inner().schema(),
                object_id.clone(),
            )?)
        };
        self.staged.insert(object_id, state);
        Ok(())
    }

    /// One patch of `object_id` resolved; its read-ahead base is dropped
    /// when none remains.
    fn resolved_one(&mut self, object_id: &str) {
        if let Some(count) = self.remaining.get_mut(object_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.take_published(object_id);
            }
        }
    }
}

/// Where an earlier action of the operation left a patched record.
enum InOperation {
    Deleted,
    /// Written by the action at this index of the resolved list.
    Written(usize),
}

/// Replace each partial update with the upsert of its merged record, or
/// drop it when its record is absent and creation is off. Actions apply in
/// order: a patch after a save or delete of its record in this operation
/// merges onto that state, and its upsert replaces the earlier upsert, so the
/// operation writes the record once. Returns `None`, with the refusal
/// recorded on `prepared`, when a merged record fails a check: the operation
/// then stages nothing.
pub(super) fn resolve(
    context: &WritePreparationContext<'_>,
    bases: &mut PatchBases,
    actions: Vec<WriteAction>,
    prepared: &mut PreparedWriteOperation,
) -> Result<Option<Vec<WriteAction>>> {
    if !actions
        .iter()
        .any(|a| matches!(a, WriteAction::PartialUpdate(_)))
    {
        return Ok(Some(actions));
    }
    let mut resolved: Vec<Option<WriteAction>> = Vec::with_capacity(actions.len());
    let mut in_operation = HashMap::<String, InOperation>::new();
    let mut merged = Vec::new();
    let mut unwritten = 0;
    for action in actions {
        let WriteAction::PartialUpdate(record) = action else {
            if let Some((object_id, deletes)) = bases.target(&action) {
                // A later write supersedes an earlier upsert of the record.
                if let Some(InOperation::Written(at)) = in_operation.get(&object_id) {
                    resolved[*at] = None;
                    unwritten += 1;
                }
                let state = if deletes {
                    InOperation::Deleted
                } else {
                    InOperation::Written(resolved.len())
                };
                in_operation.insert(object_id, state);
            }
            resolved.push(Some(action));
            continue;
        };
        let earlier = in_operation.get(&record.object_id);
        let base = match earlier {
            Some(InOperation::Deleted) => None,
            Some(InOperation::Written(at)) => match &resolved[*at] {
                Some(
                    WriteAction::Add(doc)
                    | WriteAction::Upsert(doc)
                    | WriteAction::UpsertNoLwwUpdate(doc)
                    | WriteAction::UpsertWithOrigin { doc, .. },
                ) => Some(doc.clone()),
                _ => None,
            },
            None => bases.base(context.index, &record.object_id)?,
        };
        bases.resolved_one(&record.object_id);
        let position = record.patches.last().and_then(|patch| patch.position);
        let document = match merge_patches(base, &record.object_id, &record.patches) {
            Ok(Some(document)) => document,
            Ok(None) => {
                unwritten += 1;
                continue;
            }
            Err(error) => {
                prepared.rejected.push(DocFailure {
                    doc_id: record.object_id,
                    error: "invalid_record".to_string(),
                    message: error.to_string(),
                });
                return Ok(None);
            }
        };
        if let Err(failure) = check_merged_record(context, &document, position) {
            prepared.rejected.push(failure);
            return Ok(None);
        }
        if let Some(InOperation::Written(at)) = earlier {
            resolved[*at] = None;
            unwritten += 1;
        }
        in_operation.insert(record.object_id, InOperation::Written(resolved.len()));
        merged.push((record.merged, resolved.len()));
        resolved.push(Some(WriteAction::Upsert(document)));
    }
    prepared.unwritten_actions = unwritten;
    // Hand back each merged record that is still written (a later write of
    // the same operation may have superseded it).
    for (slot, at) in merged {
        if let Some(WriteAction::Upsert(document)) = &resolved[at] {
            slot.set(document.clone());
        }
    }
    Ok(Some(resolved.into_iter().flatten().collect()))
}

/// The checks on a merged record, before any of its operation is staged: the
/// record-size limit on its content, the core's document budget, and the
/// configured embedders' vectors. Conversion is checked when the record is
/// staged, so a record that fails it is rejected alone, as a save is.
fn check_merged_record(
    context: &WritePreparationContext<'_>,
    document: &Document,
    position: Option<usize>,
) -> std::result::Result<(), DocFailure> {
    let refuse = |error: &str, message: String| DocFailure {
        doc_id: document.id.clone(),
        error: error.to_string(),
        message,
    };
    let mut content = document.to_json();
    let fields = content.as_object_mut().expect("a document is an object");
    // The name is not content; a record's own `_id` attribute is (`to_json`
    // then names it by objectID). The whole record is the content plus the
    // removed `"key":value` member and its comma.
    let key = if document.fields.contains_key("_id") {
        "objectID"
    } else {
        "_id"
    };
    let id = fields.remove(key).expect("to_json writes the name");
    let id_bytes = key.len() + 3 + serde_json::to_vec(&id).map_or(0, |bytes| bytes.len());
    let commas = usize::from(!fields.is_empty());
    let named = position.map(|_| document.id.as_str());
    let size = serde_json::to_vec(&content).map_or(usize::MAX, |bytes| bytes.len());
    let limit = max_record_bytes();
    if size > limit {
        return Err(refuse(
            "record_too_big",
            record_size_message(size, limit, position, named),
        ));
    }
    if let Err(crate::FlapjackError::DocumentTooLarge { size, max }) = context
        .index
        .memory_budget()
        .validate_document_size(size.saturating_add(id_bytes + commas))
    {
        return Err(refuse(
            "document_too_large",
            record_size_message(size, max, position, named),
        ));
    }
    #[cfg(feature = "vector-search")]
    if document.fields.contains_key("_vectors") {
        super::process_doc_vectors(&mut document.clone(), &content, context.embedder_configs)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "patches_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
#[path = "patches_bench.rs"]
mod bench;
