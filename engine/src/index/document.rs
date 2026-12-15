//! Convert documents between JSON, internal `Document`, and Tantivy representations, handling field splitting for search vs. filter indexes and geo-location extraction.
#[cfg(test)]
#[path = "document/geo_projection_tests.rs"]
mod geo_projection_tests;
#[cfg(test)]
#[path = "document/geo_write_tests.rs"]
mod geo_write_tests;

use crate::error::{FlapjackError, Result};
use crate::index::facet_translation::{extract_facet_paths, is_hierarchical_facet};
use crate::index::schema::{Schema, GEO_CELLS_FIELD, GEO_POINTS_FIELD};
use crate::index::settings::IndexSettings;
use crate::index::tag_terms;
#[cfg(feature = "decompound")]
use crate::query::decompound::decompound_for_lang;
use crate::text_normalization::{is_camel_case_attr_path, split_camel_case_words};
use crate::types::{Document, DocumentId, FieldValue};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use tantivy::schema::{Field, OwnedValue};
use tantivy::TantivyDocument;

/// Object IDs whose conversion panics, armed by tests.
#[cfg(any(test, feature = "fault-injection"))]
static PANIC_ON_CONVERSION: once_cell::sync::Lazy<dashmap::DashSet<String>> =
    once_cell::sync::Lazy::new(dashmap::DashSet::new);

/// Disarms a conversion panic when dropped.
#[cfg(any(test, feature = "fault-injection"))]
pub struct ConversionPanicGuard {
    object_id: String,
}

#[cfg(any(test, feature = "fault-injection"))]
impl Drop for ConversionPanicGuard {
    fn drop(&mut self) {
        PANIC_ON_CONVERSION.remove(&self.object_id);
    }
}

/// Make every conversion of the record `object_id` panic until the guard drops.
///
/// The arming is process-wide (every index, every node in the process), so a
/// test must use an objectID no other test uses. It stands in for a record
/// that cannot be converted, so tests do not depend on one specific bug.
#[cfg(any(test, feature = "fault-injection"))]
pub fn panic_on_conversion_for_test(object_id: &str) -> ConversionPanicGuard {
    assert!(
        PANIC_ON_CONVERSION.insert(object_id.to_string()),
        "a conversion panic is already armed for record {object_id}"
    );
    ConversionPanicGuard {
        object_id: object_id.to_string(),
    }
}

/// Convert raw JSON into a `TantivyDocument` using explicit field handles.
///
/// Extracts `_id` or `objectID` as the document identifier, splits remaining fields into search and filter JSON objects, copies the search object into the exact-match field, and indexes string and hierarchical facet values.
///
/// # Arguments
///
/// * `json` - A JSON object containing the document. Must have an `_id` or `objectID` string field.
/// * `id_field` .. `facets_field` - Pre-resolved Tantivy field handles.
/// * `geo_fields` - Optional packed-point and cell-posting fields, in that order.
///
/// # Errors
///
/// Returns `FlapjackError::InvalidDocument` if the input is not a JSON object, or `FlapjackError::MissingField` if neither `_id` nor `objectID` is present.
pub fn json_to_tantivy_doc(
    json: &Value,
    id_field: Field,
    json_search_field: Field,
    json_filter_field: Field,
    json_exact_field: Field,
    facets_field: Field,
    geo_fields: Option<(Field, Field)>,
) -> Result<TantivyDocument> {
    let mut tantivy_doc = TantivyDocument::new();

    let obj = json
        .as_object()
        .ok_or_else(|| FlapjackError::InvalidDocument("Expected JSON object".to_string()))?;

    let (id, id_is_internal) = crate::types::Document::json_identity(obj)?;

    tantivy_doc.add_text(id_field, &id);
    if let Some(geoloc) = obj.get("_geoloc") {
        add_geo_points(&mut tantivy_doc, geo_fields, geoloc);
    }

    let mut json_fields = Map::new();
    for (key, val) in obj {
        if key == "objectID" || (id_is_internal && key == "_id") {
            continue;
        }
        json_fields.insert(key.clone(), val.clone());
    }

    let json_value = Value::Object(json_fields.clone());
    let (search_json, mut filter_json) = split_by_type(&json_value);
    if let Value::Object(ref mut filter_map) = filter_json {
        filter_map.insert("objectID".to_string(), Value::String(id.to_string()));
    }

    tantivy_doc.add_object(json_search_field, json_to_btree(&search_json)?);
    tantivy_doc.add_object(json_filter_field, json_to_btree(&filter_json)?);
    tantivy_doc.add_object(json_exact_field, json_to_btree(&search_json)?);
    add_tag_object(&mut tantivy_doc, json_exact_field, &search_json, true);

    for (field_name, value) in &json_fields {
        let paths = if is_hierarchical_facet(value) {
            extract_facet_paths(field_name, value)?
        } else if let Value::String(s) = value {
            vec![format!("/{}/{}", field_name, s)]
        } else {
            vec![]
        };

        for path in paths {
            tantivy_doc.add_facet(facets_field, tantivy::schema::Facet::from(&path));
        }
    }

    Ok(tantivy_doc)
}

pub struct DocumentConverter {
    id_field: Field,
    json_search_field: Field,
    json_filter_field: Field,
    json_exact_field: Field,
    facets_field: Field,
    geo_lat_field: Option<Field>,
    geo_lng_field: Option<Field>,
    geo_fields: Option<(Field, Field)>,
    #[cfg(test)]
    decoded_documents: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    ranked_dictionary_values: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    rank_memo_clears: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    rank_batches: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    largest_rank_batch: std::sync::atomic::AtomicUsize,
}

impl DocumentConverter {
    /// Read geo eligibility without rebuilding unrelated stored fields.
    /// Keep the full converter's envelope validation and value semantics.
    pub(crate) fn geolocs_from_tantivy(&self, stored: &TantivyDocument) -> Result<Vec<(f64, f64)>> {
        use tantivy::schema::Value as _;
        stored
            .get_first(self.id_field)
            .and_then(|value| value.as_str())
            .ok_or_else(|| FlapjackError::MissingField("_id".into()))?;
        let value = stored
            .get_first(self.json_filter_field)
            .ok_or_else(|| FlapjackError::MissingField("_json_filter".into()))?;
        let fields = value
            .as_object()
            .ok_or_else(|| FlapjackError::InvalidDocument("Expected object".into()))?;
        // Like owned_value_to_fields, the last convertible duplicate wins.
        let geoloc = fields
            .filter(|(name, _)| *name == "_geoloc")
            .filter_map(|(_, value)| owned_to_field_value(&OwnedValue::from(value)))
            .last();
        Ok(crate::query::geo::extract_all_geolocs(geoloc.as_ref()))
    }

    #[cfg(test)]
    pub(crate) fn decoded_document_count(&self) -> usize {
        self.decoded_documents
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Searchable whole values whose text ranks were computed for a query.
    #[cfg(test)]
    pub(crate) fn ranked_dictionary_value_count(&self) -> usize {
        self.ranked_dictionary_values
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn note_ranked_dictionary_values(&self, _count: usize) {
        #[cfg(test)]
        self.ranked_dictionary_values
            .fetch_add(_count, std::sync::atomic::Ordering::Relaxed);
    }

    /// Times a query's value-rank memo reached its byte bound and was emptied.
    #[cfg(test)]
    pub(crate) fn rank_memo_clear_count(&self) -> usize {
        self.rank_memo_clears
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn note_rank_memo_cleared(&self) {
        #[cfg(test)]
        self.rank_memo_clears
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Batches of matching records ranked, and the largest batch held.
    #[cfg(test)]
    pub(crate) fn rank_batch_counts(&self) -> (usize, usize) {
        (
            self.rank_batches.load(std::sync::atomic::Ordering::Relaxed),
            self.largest_rank_batch
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    #[inline]
    pub(crate) fn note_rank_batch(&self, _len: usize) {
        #[cfg(test)]
        {
            self.rank_batches
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.largest_rank_batch
                .fetch_max(_len, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Create a converter by resolving the required Tantivy field handles from the schema.
    ///
    /// Geo-location fields (`_geo_lat`, `_geo_lng`) are optional; all other fields must be present.
    ///
    /// # Errors
    ///
    /// Returns `FlapjackError::FieldNotFound` if any required field (`_id`, `_json_search`, `_json_filter`, `_json_exact`, `_facets`) is missing from `tantivy_schema`.
    pub fn new(_schema: &Schema, tantivy_schema: &tantivy::schema::Schema) -> Result<Self> {
        let id_field = tantivy_schema
            .get_field("_id")
            .map_err(|_| FlapjackError::FieldNotFound("_id".to_string()))?;
        let json_search_field = tantivy_schema
            .get_field("_json_search")
            .map_err(|_| FlapjackError::FieldNotFound("_json_search".to_string()))?;
        let json_filter_field = tantivy_schema
            .get_field("_json_filter")
            .map_err(|_| FlapjackError::FieldNotFound("_json_filter".to_string()))?;
        let json_exact_field = tantivy_schema
            .get_field("_json_exact")
            .map_err(|_| FlapjackError::FieldNotFound("_json_exact".to_string()))?;
        let facets_field = tantivy_schema
            .get_field("_facets")
            .map_err(|_| FlapjackError::FieldNotFound("_facets".to_string()))?;
        let geo_lat_field = tantivy_schema.get_field("_geo_lat").ok();
        let geo_lng_field = tantivy_schema.get_field("_geo_lng").ok();
        let geo_fields = tantivy_schema
            .get_field(GEO_POINTS_FIELD)
            .ok()
            .zip(tantivy_schema.get_field(GEO_CELLS_FIELD).ok());

        Ok(DocumentConverter {
            id_field,
            json_search_field,
            json_filter_field,
            json_exact_field,
            facets_field,
            geo_lat_field,
            geo_lng_field,
            geo_fields,
            #[cfg(test)]
            decoded_documents: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            ranked_dictionary_values: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            rank_memo_clears: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            rank_batches: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            largest_rank_batch: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Convert an internal `Document` into a `TantivyDocument` ready for indexing.
    ///
    /// Extracts `_geoloc` into dedicated latitude/longitude fields, applies camel-case splitting and decompound expansion to the search copy, splits fields into search and filter JSON objects, injects `objectID` into the filter object, and indexes facet paths for all fields in the settings' facet set.
    ///
    /// # Arguments
    ///
    /// * `doc` - The source document.
    /// * `settings` - Optional index settings controlling text transformations and facet configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if JSON-to-BTreeMap conversion fails, and
    /// `FlapjackError::InvalidDocument` naming the record if conversion panics.
    pub fn to_tantivy(
        &self,
        doc: &Document,
        settings: Option<&IndexSettings>,
    ) -> Result<TantivyDocument> {
        // Every caller runs on an index's single write thread: live writes,
        // replay at load, HA numbering and apply, facet rebuild. A panic on one
        // customer record must reject that record, not end the thread. The
        // conversion only reads its inputs and builds a fresh document, so
        // nothing is left half-changed after the unwind.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.convert_to_tantivy(doc, settings, true)
        }))
        .unwrap_or_else(|payload| {
            let reason = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied())
                .unwrap_or("non-text panic payload");
            tracing::error!(
                object_id = %doc.id,
                reason,
                "record rejected: its conversion for indexing panicked"
            );
            Err(FlapjackError::InvalidDocument(format!(
                "Record {} could not be indexed",
                doc.id
            )))
        })
    }

    /// The document as an engine without the stamp and markers wrote it.
    #[cfg(test)]
    pub(crate) fn to_tantivy_unstamped(
        &self,
        doc: &Document,
        settings: Option<&IndexSettings>,
    ) -> Result<TantivyDocument> {
        self.convert_to_tantivy(doc, settings, false)
    }

    fn convert_to_tantivy(
        &self,
        doc: &Document,
        settings: Option<&IndexSettings>,
        tags: bool,
    ) -> Result<TantivyDocument> {
        #[cfg(any(test, feature = "fault-injection"))]
        if PANIC_ON_CONVERSION.contains(&doc.id) {
            panic!("injected conversion panic for record {}", doc.id);
        }
        let mut tantivy_doc = TantivyDocument::new();

        tantivy_doc.add_text(self.id_field, &doc.id);

        let mut json_fields = fields_to_json(&doc.fields);

        if let Value::Object(ref mut map) = json_fields {
            // A write never has a top-level `objectID` field (`Document::from_json`
            // strips it), but a stored record read back by `from_tantivy` carries
            // the injected copy. Rewrites (facet rebuild, HA recovery, partial
            // updates, replica population) index such records again, so drop it
            // here: the id must never become searchable text or a facet. The
            // filter copy is re-injected from `doc.id` below.
            map.remove("objectID");
            if let Some(geoloc) = map.remove("_geoloc") {
                add_geo_points(&mut tantivy_doc, self.geo_fields, &geoloc);
                if let Some((lat, lng)) = extract_geoloc(&geoloc) {
                    if let Some(f) = self.geo_lat_field {
                        tantivy_doc.add_f64(f, lat);
                    }
                    if let Some(f) = self.geo_lng_field {
                        tantivy_doc.add_f64(f, lng);
                    }
                }
                if let Value::Object(ref mut filter_map) = json_fields {
                    filter_map.insert("_geoloc".to_string(), geoloc.clone());
                }
            }
        }

        let mut search_json = json_fields.clone();
        if let Some(settings) = settings {
            apply_camel_case_splitting(&mut search_json, "", &settings.camel_case_attributes);

            #[cfg(feature = "decompound")]
            if let Some(decompounded_attributes) = &settings.decompounded_attributes {
                if !decompounded_attributes.is_empty() {
                    apply_decompound_expansion(&mut search_json, "", decompounded_attributes);
                }
            }
        }

        let (search_json, _) = split_by_type(&search_json);
        let (_, mut filter_json) = split_by_type(&json_fields);
        if let Value::Object(ref mut filter_map) = filter_json {
            filter_map.insert("objectID".to_string(), Value::String(doc.id.clone()));
        }

        tantivy_doc.add_object(self.json_search_field, json_to_btree(&search_json)?);
        tantivy_doc.add_object(self.json_filter_field, json_to_btree(&filter_json)?);
        tantivy_doc.add_object(self.json_exact_field, json_to_btree(&search_json)?);
        if tags {
            let scan = settings.is_none_or(|settings| !changes_word_splitting(settings));
            add_tag_object(&mut tantivy_doc, self.json_exact_field, &search_json, scan);
        }

        let facet_fields: std::collections::HashSet<String> = settings
            .map(|s| s.stored_facet_attributes())
            .unwrap_or_default();

        for (field_name, value) in json_fields.as_object().unwrap() {
            if !facet_fields.contains(field_name) {
                continue;
            }

            let paths = if is_hierarchical_facet(value) {
                extract_facet_paths(field_name, value)?
            } else if let Value::String(s) = value {
                vec![crate::index::facet_translation::facet_value_path(
                    field_name, s,
                )]
            } else if let Value::Number(n) = value {
                vec![format!("/{}/{}", field_name, n)]
            } else if let Value::Bool(b) = value {
                vec![format!("/{}/{}", field_name, b)]
            } else if let Value::Array(arr) = value {
                arr.iter()
                    .filter_map(|item| match item {
                        Value::String(s) => Some(
                            crate::index::facet_translation::facet_value_path(field_name, s),
                        ),
                        Value::Number(n) => Some(format!("/{}/{}", field_name, n)),
                        Value::Bool(b) => Some(format!("/{}/{}", field_name, b)),
                        _ => None,
                    })
                    .collect()
            } else {
                vec![]
            };

            for path in &paths {
                tantivy_doc.add_facet(self.facets_field, tantivy::schema::Facet::from(path));
            }
        }

        Ok(tantivy_doc)
    }

    /// Reconstruct an internal `Document` from a `TantivyDocument`.
    ///
    /// Reads the document ID from the `_id` field and rebuilds the field map from the `_json_filter` object, including the `objectID` that `to_tantivy` injects there (ranking, optional filters and distinct read it by name). The `_ignored_doc_id` parameter is unused.
    ///
    /// # Errors
    ///
    /// Returns an error if the `_id` or `_json_filter` fields are missing or malformed.
    pub fn from_tantivy(
        &self,
        tantivy_doc: TantivyDocument,
        _tantivy_schema: &tantivy::schema::Schema,
        _ignored_doc_id: DocumentId,
    ) -> Result<Document> {
        #[cfg(test)]
        self.decoded_documents
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let doc_id = tantivy_doc
            .get_first(self.id_field)
            .and_then(|v| {
                let owned: tantivy::schema::OwnedValue = v.into();
                match owned {
                    tantivy::schema::OwnedValue::Str(s) => Some(s),
                    _ => None,
                }
            })
            .ok_or_else(|| FlapjackError::MissingField("_id".to_string()))?;

        let json_value = tantivy_doc
            .get_first(self.json_filter_field)
            .ok_or_else(|| FlapjackError::MissingField("_json_filter".to_string()))?;

        let owned: OwnedValue = json_value.into();
        let fields = owned_value_to_fields(&owned)?;

        Ok(Document { id: doc_id, fields })
    }
}

/// Adds the stamp and the one-word markers to `_json_exact` as one object of
/// their own (see `tag_terms`). `search_json` is the text exactly as the
/// search fields index it, after camelCase and decompound changes.
/// `scan`: rule out leaves of two or more words with
/// `CjkAwareTokenizer::has_two_tokens` before tokenizing them.
fn add_tag_object(
    doc: &mut TantivyDocument,
    json_exact_field: Field,
    search_json: &Value,
    scan: bool,
) {
    let mut leaves = BTreeMap::new();
    collect_one_word_leaves(search_json, &mut Vec::new(), &mut leaves, scan);
    let mut alone = OwnedLeafTree::default();
    for (path, count) in leaves {
        if let LeafWords::One(token) = count {
            alone.insert(path, OwnedValue::I64(tag_terms::marker_hash(&token)));
        }
    }
    let mut tags = BTreeMap::new();
    tags.insert(
        tag_terms::STAMP_KEY.to_string(),
        OwnedValue::I64(tag_terms::TAG_FORMAT),
    );
    if !alone.is_empty() {
        tags.insert(tag_terms::ALONE_KEY.to_string(), alone.into_owned());
    }
    doc.add_object(json_exact_field, tags);
}

/// Words of one leaf path, counted across every value at that path (array
/// elements share their path, as in the index); counting stops at two.
#[derive(Debug)]
enum LeafWords {
    None,
    One(String),
    Many,
}

thread_local! {
    /// The index's default `simple` chain (`Index::register_tokenizers`). Any
    /// other tokenisation keeps today's path (R6, R18), so it is never read.
    static SIMPLE: std::cell::RefCell<tantivy::tokenizer::TextAnalyzer> = std::cell::RefCell::new(
        tantivy::tokenizer::TextAnalyzer::builder(crate::tokenizer::CjkAwareTokenizer::new())
            .filter(tantivy::tokenizer::LowerCaser)
            .build(),
    );
}

/// Settings that change how the index splits or normalizes text. With any of
/// them the marker leaves are found by the tokenizer alone, as before the scan.
fn changes_word_splitting(settings: &IndexSettings) -> bool {
    !settings.separators_to_index.is_empty()
        || !settings.keep_diacritics_on_characters.is_empty()
        || settings
            .custom_normalization
            .as_ref()
            .is_some_and(|rules| !rules.is_empty())
        || !settings.camel_case_attributes.is_empty()
        || settings
            .decompounded_attributes
            .as_ref()
            .is_some_and(|attributes| !attributes.is_empty())
        || !crate::index::Index::needs_cjk_tokenizer(&settings.index_languages)
}

fn collect_one_word_leaves(
    value: &Value,
    path: &mut Vec<String>,
    leaves: &mut BTreeMap<Vec<String>, LeafWords>,
    scan: bool,
) {
    match value {
        Value::String(text) if !path.is_empty() => {
            // The path is cloned once, when its leaf is first seen.
            if !leaves.contains_key(path.as_slice()) {
                leaves.insert(path.clone(), LeafWords::None);
            }
            let words = leaves
                .get_mut(path.as_slice())
                .expect("the leaf was just inserted");
            if matches!(words, LeafWords::Many) {
                return;
            }
            // `token_stream` builds every token of the text up front, so a
            // long text costs its whole tokenization even though one word
            // decides; the scan stops at the second word.
            if scan && crate::tokenizer::CjkAwareTokenizer::new().has_two_tokens(text) {
                *words = LeafWords::Many;
                return;
            }
            SIMPLE.with(|simple| {
                let mut simple = simple.borrow_mut();
                let mut stream = simple.token_stream(text);
                while stream.advance() {
                    let token = stream.token().text.clone();
                    *words = match std::mem::replace(words, LeafWords::Many) {
                        LeafWords::None => LeafWords::One(token),
                        _ => LeafWords::Many,
                    };
                    if matches!(words, LeafWords::Many) {
                        break;
                    }
                }
            });
        }
        Value::Array(items) => {
            for item in items {
                collect_one_word_leaves(item, path, leaves, scan);
            }
        }
        Value::Object(map) => {
            for (key, child) in map {
                path.push(key.clone());
                collect_one_word_leaves(child, path, leaves, scan);
                path.pop();
            }
        }
        _ => {}
    }
}

/// Nested objects mirroring leaf paths. A path that is both a leaf and a
/// parent (a mixed array) keeps both: an array of the value and the object,
/// which the JSON field flattens onto the same paths.
#[derive(Default)]
struct OwnedLeafTree {
    value: Option<OwnedValue>,
    children: BTreeMap<String, OwnedLeafTree>,
}

impl OwnedLeafTree {
    fn is_empty(&self) -> bool {
        self.value.is_none() && self.children.is_empty()
    }

    /// Takes the path's names: they move into the tree, uncopied.
    fn insert(&mut self, path: Vec<String>, value: OwnedValue) {
        let mut node = self;
        for name in path {
            node = node.children.entry(name).or_default();
        }
        node.value = Some(value);
    }

    fn into_owned(self) -> OwnedValue {
        let object = (!self.children.is_empty()).then(|| {
            OwnedValue::Object(
                self.children
                    .into_iter()
                    .map(|(key, child)| (key, child.into_owned()))
                    .collect(),
            )
        });
        match (self.value, object) {
            (Some(value), Some(object)) => OwnedValue::Array(vec![value, object]),
            (Some(value), None) => value,
            (None, Some(object)) => object,
            (None, None) => OwnedValue::Null,
        }
    }
}

/// Split camelCase tokens in-place within string fields that match the configured attribute paths.
///
/// Recurses into objects and arrays. Only transforms `Value::String` nodes whose accumulated dot-separated path appears in `camel_case_attributes`.
fn apply_camel_case_splitting(value: &mut Value, path: &str, camel_case_attributes: &[String]) {
    if camel_case_attributes.is_empty() {
        return;
    }
    match value {
        Value::String(text) if is_camel_case_attr_path(path, camel_case_attributes) => {
            *text = split_camel_case_words(text);
        }
        Value::Object(map) => {
            for (field_name, child) in map.iter_mut() {
                let child_path = if path.is_empty() {
                    field_name.clone()
                } else {
                    format!("{}.{}", path, field_name)
                };
                apply_camel_case_splitting(child, &child_path, camel_case_attributes);
            }
        }
        Value::Array(items) => {
            for item in items {
                apply_camel_case_splitting(item, path, camel_case_attributes);
            }
        }
        _ => {}
    }
}

/// Expand compound words in-place by appending decompounded tokens to matching string fields.
///
/// Recurses into objects and arrays. For each string field whose attribute path matches an entry in `decompounded_attributes`, every whitespace-delimited token is decompounded for each configured language and the resulting parts are appended to the original text separated by spaces.
#[cfg(feature = "decompound")]
fn apply_decompound_expansion(
    value: &mut Value,
    path: &str,
    decompounded_attributes: &std::collections::HashMap<String, Vec<String>>,
) {
    if decompounded_attributes.is_empty() {
        return;
    }

    match value {
        Value::String(text) => {
            let languages = is_decompound_attr_path(path, decompounded_attributes);
            if languages.is_empty() {
                return;
            }

            let mut extras = Vec::<String>::new();
            for token in text.split_whitespace() {
                let lower = token.to_lowercase();
                let stripped: String = lower
                    .chars()
                    .skip_while(|c| !c.is_alphanumeric())
                    .collect::<String>()
                    .trim_end_matches(|c: char| !c.is_alphanumeric())
                    .to_string();
                if stripped.is_empty() {
                    continue;
                }
                for lang in &languages {
                    if let Some(parts) = decompound_for_lang(&stripped, lang) {
                        for part in parts {
                            if !extras.iter().any(|p| p == &part) {
                                extras.push(part);
                            }
                        }
                    }
                }
            }

            if !extras.is_empty() {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&extras.join(" "));
            }
        }
        Value::Object(map) => {
            for (field_name, child) in map.iter_mut() {
                let child_path = if path.is_empty() {
                    field_name.clone()
                } else {
                    format!("{}.{}", path, field_name)
                };
                apply_decompound_expansion(child, &child_path, decompounded_attributes);
            }
        }
        Value::Array(items) => {
            for item in items {
                apply_decompound_expansion(item, path, decompounded_attributes);
            }
        }
        _ => {}
    }
}

/// Return the list of language codes for which a given attribute path should be decompounded.
///
/// Matches exact paths and dot-prefixed children (e.g., path `"desc.body"` matches attribute `"desc"`).
#[cfg(feature = "decompound")]
fn is_decompound_attr_path(
    path: &str,
    decompounded_attributes: &std::collections::HashMap<String, Vec<String>>,
) -> Vec<String> {
    decompounded_attributes
        .iter()
        .filter_map(|(lang, attributes)| {
            if attributes.iter().any(|attr| {
                path == attr
                    || path
                        .strip_prefix(attr.as_str())
                        .is_some_and(|suffix| suffix.starts_with('.'))
            }) {
                Some(lang.clone())
            } else {
                None
            }
        })
        .collect()
}

/// Convert a Tantivy `OwnedValue::Object` into a flat field map.
///
/// Nulls, empty containers, and array positions are preserved.
///
/// # Returns
///
/// A `HashMap<String, FieldValue>` of the object's entries.
///
/// # Errors
///
/// Returns `FlapjackError::InvalidDocument` if `value` is not an `OwnedValue::Object`.
fn owned_value_to_fields(
    value: &OwnedValue,
) -> Result<std::collections::HashMap<String, FieldValue>> {
    match value {
        OwnedValue::Object(pairs) => {
            let mut fields = std::collections::HashMap::new();
            for (key, val) in pairs {
                if let Some(fv) = owned_to_field_value(val) {
                    fields.insert(key.clone(), fv);
                }
            }
            Ok(fields)
        }
        _ => Err(FlapjackError::InvalidDocument(
            "Expected object".to_string(),
        )),
    }
}

/// Convert a single Tantivy `OwnedValue` into a `FieldValue`.
///
/// Returns `None` for unrecognized variants. Nulls and empty containers are
/// customer content. `U64` values are cast to `i64`.
fn owned_to_field_value(value: &OwnedValue) -> Option<FieldValue> {
    match value {
        OwnedValue::Null => Some(FieldValue::Null),
        OwnedValue::Str(s) => Some(FieldValue::Text(s.clone())),
        OwnedValue::I64(i) => Some(FieldValue::Integer(*i)),
        OwnedValue::U64(u) => Some(FieldValue::Integer(*u as i64)),
        OwnedValue::F64(f) => Some(FieldValue::Float(*f)),
        OwnedValue::Bool(b) => Some(FieldValue::Bool(*b)),
        OwnedValue::Array(arr) => {
            let items: Vec<FieldValue> = arr.iter().filter_map(owned_to_field_value).collect();
            Some(FieldValue::Array(items))
        }
        OwnedValue::Object(pairs) => {
            let mut map = std::collections::HashMap::new();
            for (k, v) in pairs {
                if let Some(fv) = owned_to_field_value(v) {
                    map.insert(k.clone(), fv);
                }
            }
            Some(FieldValue::Object(map))
        }
        _ => None,
    }
}

fn fields_to_json(fields: &std::collections::HashMap<String, FieldValue>) -> Value {
    let mut map = Map::new();
    for (key, value) in fields {
        let json_value = crate::types::field_value_to_json_value(value);
        map.insert(key.clone(), json_value);
    }
    Value::Object(map)
}

fn json_to_btree(value: &Value) -> Result<BTreeMap<String, OwnedValue>> {
    match value {
        Value::Object(map) => {
            let mut btree = BTreeMap::new();
            for (k, v) in map {
                btree.insert(k.clone(), json_value_to_owned(v)?);
            }
            Ok(btree)
        }
        _ => Err(FlapjackError::InvalidDocument(
            "Expected JSON object".to_string(),
        )),
    }
}

/// Convert a `serde_json::Value` into a Tantivy `OwnedValue`.
///
/// Numbers are stored as `I64` when they fit, falling back to `U64`, then `F64`.
///
/// # Errors
///
/// Returns `FlapjackError::InvalidDocument` if a JSON number cannot be represented in any numeric type.
fn json_value_to_owned(value: &Value) -> Result<OwnedValue> {
    match value {
        Value::Null => Ok(OwnedValue::Null),
        Value::Bool(b) => Ok(OwnedValue::Bool(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(OwnedValue::I64(i))
            } else if let Some(u) = n.as_u64() {
                Ok(OwnedValue::U64(u))
            } else if let Some(f) = n.as_f64() {
                Ok(OwnedValue::F64(f))
            } else {
                Err(FlapjackError::InvalidDocument("Invalid number".to_string()))
            }
        }
        Value::String(s) => Ok(OwnedValue::Str(s.clone())),
        Value::Array(arr) => {
            let owned_arr: Result<Vec<OwnedValue>> = arr.iter().map(json_value_to_owned).collect();
            Ok(OwnedValue::Array(owned_arr?))
        }
        Value::Object(map) => {
            let mut pairs = Vec::new();
            for (k, v) in map {
                pairs.push((k.clone(), json_value_to_owned(v)?));
            }
            Ok(OwnedValue::Object(pairs))
        }
    }
}

/// Write every valid point without changing the stored JSON or legacy geo fields.
fn add_geo_points(doc: &mut TantivyDocument, fields: Option<(Field, Field)>, value: &Value) {
    let Some((points_field, cells_field)) = fields else {
        return;
    };
    let points = value
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(value));
    for point in points {
        let coordinate = |name: &str| {
            let value = point.get(name)?;
            value.as_f64()
        };
        let (Some(lat), Some(lng)) = (coordinate("lat"), coordinate("lng")) else {
            continue;
        };
        if !crate::query::geo::coordinates_in_range(lat, lng) {
            continue;
        }
        // Signed floor quantization, biased to unsigned so increasing coordinates
        // have increasing codes. Clamp the inclusive north/east endpoint.
        let encode = |number: f64, span: f64| {
            let signed = (number / (span / 4_294_967_296.0))
                .floor()
                .clamp(i32::MIN as f64, i32::MAX as f64) as i64;
            (signed + (1_i64 << 31)) as u32
        };
        let lat = encode(lat, 180.0);
        let lng = encode(lng, 360.0);
        doc.add_u64(points_field, ((lat as u64) << 32) | lng as u64);

        // Leading 1 identifies the level; each pair appends the next lat/lng
        // bits. Emit levels 0, 2, ... 16 in one pass over the encoded point.
        let mut cell = 1;
        doc.add_u64(cells_field, cell);
        for level in 1..=16 {
            let shift = 32 - level;
            cell = (cell << 2) | ((((lat >> shift) & 1) as u64) << 1) | ((lng >> shift) & 1) as u64;
            if level % 2 == 0 {
                doc.add_u64(cells_field, cell);
            }
        }
    }
}

/// Extract a latitude/longitude pair from a `_geoloc` JSON value.
///
/// Accepts an object with `lat` and `lng` numeric fields, or an array whose first element is such an object. Returns `None` if the value is missing, malformed, or outside the valid coordinate range (lat \[-90, 90\], lng \[-180, 180\]).
fn extract_geoloc(value: &Value) -> Option<(f64, f64)> {
    match value {
        Value::Object(map) => {
            let lat = map.get("lat").and_then(|v| v.as_f64())?;
            let lng = map.get("lng").and_then(|v| v.as_f64())?;
            if (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lng) {
                Some((lat, lng))
            } else {
                None
            }
        }
        Value::Array(arr) => {
            if let Some(first) = arr.first() {
                extract_geoloc(first)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Partition a JSON value into a search component and a filter component.
///
/// Strings appear in both. Numbers, booleans and nulls appear only in the stored
/// filter component. Arrays of strings are joined with spaces for search while
/// the original array is kept for filtering. Objects are recursed into.
fn split_by_type(value: &Value) -> (Value, Value) {
    match value {
        Value::Object(map) => {
            let mut search = Map::new();
            let mut filter = Map::new();
            for (k, v) in map {
                let (s, f) = split_by_type(v);
                if !s.is_null() {
                    search.insert(k.clone(), s);
                }
                filter.insert(k.clone(), f);
            }
            (Value::Object(search), Value::Object(filter))
        }
        Value::Array(arr) => {
            let strings: Vec<String> = arr
                .iter()
                .filter_map(|item| item.as_str().map(|s| s.to_string()))
                .collect();
            let search_val = if strings.is_empty() {
                Value::Null
            } else {
                Value::String(strings.join(" "))
            };
            (search_val, value.clone())
        }
        Value::String(_) => (value.clone(), value.clone()),
        Value::Number(_) | Value::Bool(_) => (Value::Null, value.clone()),
        Value::Null => (Value::Null, Value::Null),
    }
}

#[cfg(test)]
#[path = "document_tag_tests.rs"]
mod tag_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;
    use tantivy::schema::OwnedValue;

    #[test]
    fn json_nulls_survive_document_and_stored_field_roundtrip() {
        let value = json!({"_id":"nulls","nil":null,"nested":{"nil":null},"values":["a",null,"b"],"only":[null,null]});
        let document = Document::from_json(&value).unwrap();
        assert_eq!(
            document.to_json(),
            value,
            "JSON admission must preserve nulls"
        );
        let serialized = serde_json::to_vec(&document).unwrap();
        let restored: Document = serde_json::from_slice(&serialized).unwrap();
        assert_eq!(
            restored.to_json(),
            value,
            "document payloads must preserve nulls"
        );
        // Storage keeps the identity in its own field, not in the record JSON.
        let mut attributes = value.clone();
        attributes.as_object_mut().unwrap().remove("_id");
        let (_, stored) = split_by_type(&attributes);
        assert_eq!(stored, attributes, "stored filter JSON must preserve nulls");
        let owned = json_value_to_owned(&stored).unwrap();
        let decoded = Document {
            id: "nulls".into(),
            fields: owned_value_to_fields(&owned).unwrap(),
        };
        assert_eq!(
            decoded.to_json(),
            value,
            "stored decoding must preserve nulls"
        );
    }

    /// Every indexed field value of a Tantivy document, as sorted (field, value) pairs.
    fn indexed_values(
        doc: &TantivyDocument,
        schema: &tantivy::schema::Schema,
    ) -> Vec<(String, String)> {
        let mut values: Vec<(String, String)> = doc
            .field_values()
            .map(|(field, value)| {
                let owned: OwnedValue = value.into();
                (
                    schema.get_field_name(field).to_string(),
                    format!("{owned:?}"),
                )
            })
            .collect();
        values.sort();
        values
    }

    /// Rewrites (facet rebuild, HA recovery, partial-update merges) read a
    /// stored record back and index it again. The second indexing must equal
    /// the first: in particular `objectID`, which a normal write keeps out of
    /// the text and facet fields, must not come back as searchable text or a
    /// facet even though the read-back record carries it.
    #[test]
    fn stored_record_read_back_indexes_exactly_like_the_original_write() {
        let dir = tempfile::TempDir::new().unwrap();
        let index = crate::index::Index::create_in_dir(dir.path()).unwrap();
        let tantivy_schema = index.inner().schema();
        let converter = index.converter();
        let settings = IndexSettings {
            attributes_for_faceting: vec!["brand".into(), "objectID".into()],
            ..Default::default()
        };
        let original = Document::from_json(
            &json!({"objectID":"zebra123","name":"plain","brand":"acme","n":3}),
        )
        .unwrap();
        let written = converter.to_tantivy(&original, Some(&settings)).unwrap();

        let mut writer = index.writer().unwrap();
        writer.add_document(written.clone()).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap().build();
        let searcher = index.reader().searcher();
        let stored: TantivyDocument = searcher.doc(tantivy::DocAddress::new(0, 0)).unwrap();

        let read_back = converter
            .from_tantivy(stored, &tantivy_schema, String::new())
            .unwrap();
        // Readers that address the id by name (optional filters, custom
        // ranking, distinct) see the injected copy.
        assert_eq!(
            read_back.fields.get("objectID"),
            Some(&FieldValue::Text("zebra123".into()))
        );
        let rewritten = converter.to_tantivy(&read_back, Some(&settings)).unwrap();
        assert_eq!(
            indexed_values(&rewritten, &tantivy_schema),
            indexed_values(&written, &tantivy_schema),
            "a record indexed again from storage must index the same text and facet paths"
        );
    }

    // ── owned_to_field_value ──────────────────────────────────────────────

    #[test]
    fn owned_null_preserves_customer_content() {
        assert_eq!(
            owned_to_field_value(&OwnedValue::Null),
            Some(FieldValue::Null)
        );
    }

    #[test]
    fn owned_str_to_text() {
        let v = owned_to_field_value(&OwnedValue::Str("hello".to_string()));
        assert_eq!(v, Some(FieldValue::Text("hello".to_string())));
    }

    #[test]
    fn owned_i64_to_integer() {
        let v = owned_to_field_value(&OwnedValue::I64(42));
        assert_eq!(v, Some(FieldValue::Integer(42)));
    }

    #[test]
    fn owned_u64_to_integer() {
        let v = owned_to_field_value(&OwnedValue::U64(100));
        assert_eq!(v, Some(FieldValue::Integer(100)));
    }

    #[test]
    fn owned_f64_to_float() {
        let v = owned_to_field_value(&OwnedValue::F64(2.5));
        assert_eq!(v, Some(FieldValue::Float(2.5)));
    }

    #[test]
    fn owned_bool_to_bool() {
        let v = owned_to_field_value(&OwnedValue::Bool(true));
        assert_eq!(v, Some(FieldValue::Bool(true)));
    }

    #[test]
    fn owned_array_of_strings() {
        let arr = OwnedValue::Array(vec![
            OwnedValue::Str("a".to_string()),
            OwnedValue::Str("b".to_string()),
        ]);
        let v = owned_to_field_value(&arr);
        assert_eq!(
            v,
            Some(FieldValue::Array(vec![
                FieldValue::Text("a".to_string()),
                FieldValue::Text("b".to_string()),
            ]))
        );
    }

    #[test]
    fn owned_empty_array_preserves_customer_content() {
        let arr = OwnedValue::Array(vec![]);
        assert_eq!(
            owned_to_field_value(&arr),
            Some(FieldValue::Array(Vec::new()))
        );
    }

    #[test]
    fn owned_array_with_only_nulls_preserves_customer_content() {
        let arr = OwnedValue::Array(vec![OwnedValue::Null, OwnedValue::Null]);
        assert_eq!(
            owned_to_field_value(&arr),
            Some(FieldValue::Array(vec![FieldValue::Null, FieldValue::Null]))
        );
    }

    #[test]
    fn owned_object_to_field_value() {
        let obj = OwnedValue::Object(vec![
            ("x".to_string(), OwnedValue::I64(1)),
            ("y".to_string(), OwnedValue::I64(2)),
        ]);
        match owned_to_field_value(&obj) {
            Some(FieldValue::Object(map)) => {
                assert_eq!(map.get("x"), Some(&FieldValue::Integer(1)));
                assert_eq!(map.get("y"), Some(&FieldValue::Integer(2)));
            }
            other => panic!("expected Object, got {:?}", other),
        }
    }

    #[test]
    fn owned_empty_object_preserves_customer_content() {
        let obj = OwnedValue::Object(vec![]);
        assert_eq!(
            owned_to_field_value(&obj),
            Some(FieldValue::Object(HashMap::new()))
        );
    }

    // ── owned_value_to_fields ────────────────────────────────────────────

    #[test]
    fn owned_value_to_fields_basic() {
        let obj = OwnedValue::Object(vec![
            ("name".to_string(), OwnedValue::Str("Laptop".to_string())),
            ("price".to_string(), OwnedValue::I64(999)),
        ]);
        let fields = owned_value_to_fields(&obj).unwrap();
        assert_eq!(
            fields.get("name"),
            Some(&FieldValue::Text("Laptop".to_string()))
        );
        assert_eq!(fields.get("price"), Some(&FieldValue::Integer(999)));
    }

    #[test]
    fn owned_value_to_fields_rejects_non_object() {
        let v = OwnedValue::Str("not an object".to_string());
        assert!(owned_value_to_fields(&v).is_err());
    }

    #[test]
    fn owned_value_to_fields_preserves_null() {
        let obj = OwnedValue::Object(vec![
            ("a".to_string(), OwnedValue::Str("ok".to_string())),
            ("b".to_string(), OwnedValue::Null),
        ]);
        let fields = owned_value_to_fields(&obj).unwrap();
        assert_eq!(fields.len(), 2);
        assert!(fields.contains_key("a"));
        assert_eq!(fields.get("b"), Some(&FieldValue::Null));
    }

    // ── fields_to_json roundtrip ─────────────────────────────────────────

    #[test]
    fn fields_to_json_roundtrip() {
        let mut fields = HashMap::new();
        fields.insert("name".to_string(), FieldValue::Text("Widget".to_string()));
        fields.insert("price".to_string(), FieldValue::Integer(10));
        let json_val = fields_to_json(&fields);
        let obj = json_val.as_object().unwrap();
        assert_eq!(obj["name"], json!("Widget"));
        assert_eq!(obj["price"], json!(10));
    }

    // ── json_value_to_owned ──────────────────────────────────────────────

    #[test]
    fn json_null_to_owned() {
        let v = json_value_to_owned(&Value::Null).unwrap();
        assert!(matches!(v, OwnedValue::Null));
    }

    #[test]
    fn json_bool_to_owned() {
        let v = json_value_to_owned(&json!(true)).unwrap();
        assert!(matches!(v, OwnedValue::Bool(true)));
    }

    #[test]
    fn json_int_to_owned() {
        let v = json_value_to_owned(&json!(42)).unwrap();
        assert!(matches!(v, OwnedValue::I64(42)));
    }

    #[test]
    fn json_float_to_owned() {
        let v = json_value_to_owned(&json!(2.5)).unwrap();
        match v {
            OwnedValue::F64(f) => assert!((f - 2.5).abs() < 1e-10),
            other => panic!("expected F64, got {:?}", other),
        }
    }

    #[test]
    fn json_string_to_owned() {
        let v = json_value_to_owned(&json!("hello")).unwrap();
        assert!(matches!(v, OwnedValue::Str(ref s) if s == "hello"));
    }

    #[test]
    fn json_array_to_owned() {
        let v = json_value_to_owned(&json!([1, "two"])).unwrap();
        match v {
            OwnedValue::Array(arr) => assert_eq!(arr.len(), 2),
            other => panic!("expected Array, got {:?}", other),
        }
    }

    #[test]
    fn json_object_to_owned() {
        let v = json_value_to_owned(&json!({"a": 1})).unwrap();
        match v {
            OwnedValue::Object(pairs) => {
                assert_eq!(pairs.len(), 1);
                assert_eq!(pairs[0].0, "a");
            }
            other => panic!("expected Object, got {:?}", other),
        }
    }

    // ── json_to_btree ────────────────────────────────────────────────────

    #[test]
    fn json_to_btree_basic() {
        let val = json!({"name": "Widget", "price": 10});
        let btree = json_to_btree(&val).unwrap();
        assert!(matches!(btree.get("name"), Some(OwnedValue::Str(s)) if s == "Widget"));
        assert!(matches!(btree.get("price"), Some(OwnedValue::I64(10))));
    }

    #[test]
    fn json_to_btree_rejects_non_object() {
        assert!(json_to_btree(&json!("string")).is_err());
        assert!(json_to_btree(&json!(42)).is_err());
        assert!(json_to_btree(&json!([1, 2])).is_err());
    }

    // ── extract_geoloc ───────────────────────────────────────────────────

    #[test]
    fn extract_geoloc_valid() {
        let v = json!({"lat": 48.8566, "lng": 2.3522});
        assert_eq!(extract_geoloc(&v), Some((48.8566, 2.3522)));
    }

    #[test]
    fn extract_geoloc_out_of_range_lat() {
        let v = json!({"lat": 91.0, "lng": 0.0});
        assert_eq!(extract_geoloc(&v), None);
    }

    #[test]
    fn extract_geoloc_out_of_range_lng() {
        let v = json!({"lat": 0.0, "lng": 181.0});
        assert_eq!(extract_geoloc(&v), None);
    }

    #[test]
    fn extract_geoloc_missing_lat() {
        let v = json!({"lng": 2.0});
        assert_eq!(extract_geoloc(&v), None);
    }

    #[test]
    fn extract_geoloc_missing_lng() {
        let v = json!({"lat": 48.0});
        assert_eq!(extract_geoloc(&v), None);
    }

    #[test]
    fn extract_geoloc_from_array() {
        let v = json!([{"lat": 48.8566, "lng": 2.3522}]);
        assert_eq!(extract_geoloc(&v), Some((48.8566, 2.3522)));
    }

    #[test]
    fn extract_geoloc_empty_array() {
        let v = json!([]);
        assert_eq!(extract_geoloc(&v), None);
    }

    #[test]
    fn extract_geoloc_string_returns_none() {
        let v = json!("not a geoloc");
        assert_eq!(extract_geoloc(&v), None);
    }

    #[test]
    fn extract_geoloc_boundary_values() {
        assert_eq!(
            extract_geoloc(&json!({"lat": 90.0, "lng": 180.0})),
            Some((90.0, 180.0))
        );
        assert_eq!(
            extract_geoloc(&json!({"lat": -90.0, "lng": -180.0})),
            Some((-90.0, -180.0))
        );
    }

    // ── split_by_type ────────────────────────────────────────────────────

    #[test]
    fn split_string_goes_to_both() {
        let (s, f) = split_by_type(&json!("hello"));
        assert_eq!(s, json!("hello"));
        assert_eq!(f, json!("hello"));
    }

    #[test]
    fn split_number_goes_to_filter_only() {
        let (s, f) = split_by_type(&json!(42));
        assert_eq!(s, Value::Null);
        assert_eq!(f, json!(42));
    }

    #[test]
    fn split_bool_goes_to_filter_only() {
        let (s, f) = split_by_type(&json!(true));
        assert_eq!(s, Value::Null);
        assert_eq!(f, json!(true));
    }

    #[test]
    fn split_null_gives_both_null() {
        let (s, f) = split_by_type(&Value::Null);
        assert_eq!(s, Value::Null);
        assert_eq!(f, Value::Null);
    }

    #[test]
    fn split_string_array_joins_for_search() {
        let v = json!(["red", "blue", "green"]);
        let (s, f) = split_by_type(&v);
        assert_eq!(s, json!("red blue green"));
        assert_eq!(f, json!(["red", "blue", "green"]));
    }

    #[test]
    fn split_numeric_array_no_search() {
        let v = json!([1, 2, 3]);
        let (s, _f) = split_by_type(&v);
        assert_eq!(s, Value::Null);
    }

    #[test]
    fn split_object_recurses() {
        let v = json!({"title": "Laptop", "price": 999});
        let (s, f) = split_by_type(&v);
        let search_obj = s.as_object().unwrap();
        let filter_obj = f.as_object().unwrap();
        // "title" is a string → in both search and filter
        assert_eq!(search_obj.get("title"), Some(&json!("Laptop")));
        assert_eq!(filter_obj.get("title"), Some(&json!("Laptop")));
        // "price" is a number → only in filter
        assert!(search_obj.get("price").is_none());
        assert_eq!(filter_obj.get("price"), Some(&json!(999)));
    }

    #[test]
    fn split_object_preserves_null_fields_only_in_storage() {
        let v = json!({"title": "Laptop", "removed": null});
        let (s, f) = split_by_type(&v);
        let search_obj = s.as_object().unwrap();
        let filter_obj = f.as_object().unwrap();
        assert!(search_obj.get("removed").is_none());
        assert_eq!(filter_obj.get("removed"), Some(&Value::Null));
    }
}
