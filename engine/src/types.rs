//! Type definitions and conversions for documents, field values, filters, search queries, and results.
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Tenant (index) identifier — a plain string like `"products"`.
pub type TenantId = String;
/// Document identifier — matches `objectID` in the Algolia convention.
pub type DocumentId = String;

/// A document with an ID and a set of named fields.
///
/// Use [`Document::from_json`] to parse from a JSON object, or construct
/// directly for the manual writer API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Document {
    pub id: DocumentId,
    pub fields: HashMap<String, FieldValue>,
}

impl Document {
    /// Parse a [`Document`] from a JSON object.
    ///
    /// Accepts either `"objectID"` (Algolia convention) or `"_id"` as the
    /// document identifier. All other fields are converted to [`FieldValue`]s.
    ///
    /// # Errors
    ///
    /// Returns [`crate::FlapjackError::MissingField`] if neither `objectID` nor
    /// `_id` is present, or [`crate::FlapjackError::InvalidDocument`] if the value
    /// is not a JSON object.
    pub fn from_json(json: &serde_json::Value) -> crate::error::Result<Self> {
        use crate::error::FlapjackError;

        let obj = json
            .as_object()
            .ok_or_else(|| FlapjackError::InvalidDocument("Expected JSON object".to_string()))?;

        // Accept both "_id" (internal) and "objectID" (Algolia-compatible)
        let id = obj
            .get("_id")
            .or_else(|| obj.get("objectID"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| FlapjackError::MissingField("objectID".to_string()))?
            .to_string();

        let mut fields = HashMap::new();
        for (key, val) in obj {
            if key == "_id" || key == "objectID" {
                continue;
            }
            if let Some(field_value) = json_value_to_field_value(val) {
                fields.insert(key.clone(), field_value);
            }
        }

        Ok(Document { id, fields })
    }

    /// Convert Document back to flat JSON format (Algolia-compatible)
    /// Returns {"_id": "...", "field1": value1, "field2": value2, ...}
    pub fn to_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert(
            "_id".to_string(),
            serde_json::Value::String(self.id.clone()),
        );

        for (key, field_value) in &self.fields {
            map.insert(key.clone(), field_value_to_json_value(field_value));
        }

        serde_json::Value::Object(map)
    }
}

/// Convert a JSON value to a FieldValue, preserving nulls and container contents.
///
/// # Arguments
///
/// * `val` - The JSON value to convert
///
/// # Returns
///
/// Numeric JSON values become Integer if they fit in i64, otherwise Float.
/// Returns None only for a number that cannot be represented as either type.
pub fn json_value_to_field_value(val: &serde_json::Value) -> Option<FieldValue> {
    match val {
        serde_json::Value::Bool(b) => Some(FieldValue::Bool(*b)),
        serde_json::Value::String(s) => Some(FieldValue::Text(s.clone())),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(FieldValue::Integer(i))
            } else {
                n.as_f64().map(FieldValue::Float)
            }
        }
        serde_json::Value::Array(arr) => {
            let items: Vec<FieldValue> = arr.iter().filter_map(json_value_to_field_value).collect();
            Some(FieldValue::Array(items))
        }
        serde_json::Value::Object(obj) => {
            let mut nested = std::collections::HashMap::new();
            for (k, v) in obj {
                if let Some(field_val) = json_value_to_field_value(v) {
                    nested.insert(k.clone(), field_val);
                }
            }
            Some(FieldValue::Object(nested))
        }
        serde_json::Value::Null => Some(FieldValue::Null),
    }
}

/// Convert a FieldValue to its JSON representation, recursively processing arrays and nested objects.
///
/// # Arguments
///
/// * `field_value` - The field value to convert
///
/// # Returns
///
/// The equivalent serde_json::Value. Date and Facet values become JSON numbers and strings respectively.
pub fn field_value_to_json_value(field_value: &FieldValue) -> serde_json::Value {
    match field_value {
        FieldValue::Null => serde_json::Value::Null,
        FieldValue::Text(s) => serde_json::Value::String(s.clone()),
        FieldValue::Bool(b) => serde_json::Value::Bool(*b),
        FieldValue::Integer(i) => serde_json::json!(i),
        FieldValue::Float(f) => serde_json::json!(f),
        FieldValue::Date(d) => serde_json::json!(d),
        FieldValue::Facet(f) => serde_json::Value::String(f.clone()),
        FieldValue::Array(arr) => {
            let items: Vec<serde_json::Value> = arr.iter().map(field_value_to_json_value).collect();
            serde_json::Value::Array(items)
        }
        FieldValue::Object(obj) => {
            let mut map = serde_json::Map::new();
            for (k, v) in obj {
                map.insert(k.clone(), field_value_to_json_value(v));
            }
            serde_json::Value::Object(map)
        }
    }
}

/// A dynamically-typed field value stored in a [`Document`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum FieldValue {
    Object(std::collections::HashMap<String, FieldValue>),
    Array(Vec<FieldValue>),
    Bool(bool),
    Text(String),
    Integer(i64),
    Float(f64),
    Date(i64),
    Facet(String),
    Null,
}

impl FieldValue {
    pub fn as_text(&self) -> Option<&str> {
        match self {
            FieldValue::Text(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            FieldValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_integer(&self) -> Option<i64> {
        match self {
            FieldValue::Integer(i) => Some(*i),
            _ => None,
        }
    }

    pub fn as_float(&self) -> Option<f64> {
        match self {
            FieldValue::Float(f) => Some(*f),
            _ => None,
        }
    }

    pub fn as_date(&self) -> Option<i64> {
        match self {
            FieldValue::Date(d) => Some(*d),
            _ => None,
        }
    }

    pub fn as_facet(&self) -> Option<&str> {
        match self {
            FieldValue::Facet(s) => Some(s),
            _ => None,
        }
    }
}

/// A search query (text only). Used internally by the query parser.
#[derive(Debug, Clone)]
pub struct Query {
    pub text: String,
}

/// A composable filter tree for narrowing search results.
///
/// Filters can be combined with [`Filter::And`] and [`Filter::Or`].
#[derive(Debug, Clone, PartialEq)]
pub enum Filter {
    Equals { field: String, value: FieldValue },
    NotEquals { field: String, value: FieldValue },
    GreaterThan { field: String, value: FieldValue },
    GreaterThanOrEqual { field: String, value: FieldValue },
    LessThan { field: String, value: FieldValue },
    LessThanOrEqual { field: String, value: FieldValue },
    Range { field: String, min: f64, max: f64 },
    Not(Box<Filter>),
    And(Vec<Filter>),
    Or(Vec<Filter>),
}

#[derive(Debug, Clone)]
pub enum SortOrder {
    Asc,
    Desc,
}

#[derive(Debug, Clone)]
pub enum Sort {
    ByField { field: String, order: SortOrder },
    ByFields { fields: Vec<(String, SortOrder)> },
    ByRelevance,
}

/// Request facet counts for a specific field.
#[derive(Debug, Clone, Default)]
pub struct FacetRequest {
    /// The field name (e.g. `"category"`).
    pub field: String,
    /// The Tantivy facet path prefix (e.g. `"/category"`).
    pub path: String,
    /// When set (searchForFacetValues), match against ALL distinct values —
    /// not just the top `maxValuesPerFacet` by count — before limiting.
    pub value_query: Option<String>,
}

/// How the one-word route served each execution of a search: the first
/// variants, then the split alternatives' second run when there is one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagReport {
    pub executions: Vec<TagExecution>,
}

/// One execution: routed or today's path, and what its tags cost.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TagExecution {
    pub routed: bool,
    /// Segments whose tags were built, and segments that reused them.
    pub builds: u64,
    pub reuses: u64,
    pub dense: u64,
    pub sparse: u64,
    /// Tag bytes built.
    pub bytes: u64,
    /// Bytes the planned list maps held: the part the route's fixed
    /// allowance must cover besides the tags.
    pub list_map_bytes: u64,
}

impl TagExecution {
    pub fn todays_path() -> Self {
        Self::default()
    }
}

/// Results returned by [`IndexManager::search`](crate::IndexManager::search).
#[derive(Debug, Clone)]
pub struct SearchResult {
    /// Matching documents sorted by relevance (or custom sort).
    pub documents: Vec<ScoredDocument>,
    /// Total number of matching documents (before pagination).
    pub total: usize,
    /// Facet counts keyed by field name.
    pub facets: HashMap<String, Vec<FacetCount>>,
    /// Numeric facet statistics keyed by field name.
    /// Only present for facets whose values are all numeric.
    pub facets_stats: HashMap<String, FacetStats>,
    /// User data injected by query rules.
    pub user_data: Vec<serde_json::Value>,
    /// IDs of query rules that fired.
    pub applied_rules: Vec<String>,
    /// Query text after preprocessing (stopword removal, rules rewrite, etc).
    pub parsed_query: String,
    /// Whether facet values are exhaustive (not truncated/incomplete).
    pub exhaustive_facet_values: bool,
    /// Whether rules evaluation completed exhaustively (no timeout).
    pub exhaustive_rules_match: bool,
    /// When `removeWordsIfNoResults` triggers a fallback, this field contains
    /// the original query with removed words wrapped in `<em>` tags.
    /// Absent when the original query returned results.
    pub query_after_removal: Option<String>,
    /// Rendering content injected by query rules (`consequence.params.renderingContent`).
    pub rendering_content: Option<serde_json::Value>,
    /// Geographic eligibility and automatic radius resolved before collection.
    pub geo: Option<crate::query::geo::GeoSearchInfo>,
    /// Effective `aroundLatLng` after applying rule consequences.
    pub effective_around_lat_lng: Option<String>,
    /// Effective `aroundRadius` after applying rule consequences.
    pub effective_around_radius: Option<serde_json::Value>,
    /// Set when an execution of this search ranked one word from tags.
    pub tag_report: Option<TagReport>,
    /// False when `total` is an upper bound: the distinct group count passed
    /// its memory cap. Rendered as `exhaustive.nbHits` and `exhaustiveNbHits`.
    pub exhaustive_nb_hits: bool,
}

/// A single facet value and its document count.
#[derive(Debug, Clone)]
pub struct FacetCount {
    pub path: String,
    pub count: u64,
}

/// Numeric statistics for a single faceted field.
/// Only computed for facets whose values are all numeric.
#[derive(Debug, Clone, PartialEq)]
pub struct FacetStats {
    pub min: f64,
    pub max: f64,
    pub avg: f64,
    pub sum: f64,
}

/// A document paired with its relevance score.
#[derive(Debug, Clone)]
pub struct ScoredDocument {
    pub document: Document,
    pub score: f32,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskInfo {
    pub id: String,
    pub numeric_id: i64,
    pub status: TaskStatus,
    pub received_documents: usize,
    pub indexed_documents: usize,
    pub rejected_documents: Vec<DocFailure>,
    pub rejected_count: usize,
    pub created_at: std::time::SystemTime,
    #[serde(skip)]
    pub(crate) explicit_delete_term_count: usize,
    #[serde(skip)]
    pub(crate) document_write_delete_term_count: usize,
    // Populated only by successful durable finalization, for this task's own
    // rows. A high uploader watermark cannot fabricate task-specific evidence.
    #[serde(skip)]
    pub(crate) committed_oplog_seqs: Option<std::sync::Arc<[u64]>>,
    #[serde(skip)]
    pub(crate) ha_registration_generation: Option<uuid::Uuid>,
    // The local log tail observed when an issuer-only no-row task was accepted.
    #[serde(skip)]
    pub(crate) ha_noop_source_seq: Option<u64>,
    #[serde(skip)]
    pub(crate) write_timing: Option<std::sync::Arc<crate::index::write_queue::timing::TaskTiming>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Enqueued,
    Processing,
    Succeeded,
    Failed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocFailure {
    pub doc_id: String,
    pub error: String,
    pub message: String,
}

impl TaskInfo {
    /// Read-after-write position for an HA task, including issuer-only no-ops.
    pub fn ha_source_seq(&self) -> Option<u64> {
        self.committed_oplog_seqs
            .as_ref()
            .and_then(|seqs| seqs.last().copied())
            .or(self.ha_noop_source_seq)
    }

    pub fn new(id: String, numeric_id: i64, received_documents: usize) -> Self {
        TaskInfo {
            id,
            numeric_id,
            status: TaskStatus::Enqueued,
            received_documents,
            indexed_documents: 0,
            rejected_documents: Vec::new(),
            rejected_count: 0,
            created_at: std::time::SystemTime::now(),
            explicit_delete_term_count: 0,
            document_write_delete_term_count: 0,
            committed_oplog_seqs: None,
            ha_registration_generation: None,
            ha_noop_source_seq: None,
            write_timing: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- Document::from_json ---

    #[test]
    fn from_json_with_object_id() {
        let json = serde_json::json!({"objectID": "abc", "title": "Hello"});
        let doc = Document::from_json(&json).unwrap();
        assert_eq!(doc.id, "abc");
        assert_eq!(doc.fields["title"], FieldValue::Text("Hello".to_string()));
    }

    #[test]
    fn from_json_with_underscore_id() {
        let json = serde_json::json!({"_id": "xyz", "name": "Test"});
        let doc = Document::from_json(&json).unwrap();
        assert_eq!(doc.id, "xyz");
    }

    #[test]
    fn from_json_underscore_id_takes_priority() {
        // _id is checked before objectID
        let json = serde_json::json!({"_id": "first", "objectID": "second", "v": 1});
        let doc = Document::from_json(&json).unwrap();
        assert_eq!(doc.id, "first");
    }

    #[test]
    fn from_json_missing_id_errors() {
        let json = serde_json::json!({"title": "No ID"});
        assert!(Document::from_json(&json).is_err());
    }

    #[test]
    fn from_json_not_object_errors() {
        let json = serde_json::json!("just a string");
        assert!(Document::from_json(&json).is_err());
    }

    #[test]
    fn from_json_id_not_in_fields() {
        let json = serde_json::json!({"objectID": "1", "color": "red"});
        let doc = Document::from_json(&json).unwrap();
        assert!(!doc.fields.contains_key("objectID"));
        assert!(!doc.fields.contains_key("_id"));
    }

    #[test]
    fn from_json_numeric_fields() {
        let json = serde_json::json!({"objectID": "1", "count": 42, "price": 9.99});
        let doc = Document::from_json(&json).unwrap();
        assert_eq!(doc.fields["count"], FieldValue::Integer(42));
        assert_eq!(doc.fields["price"], FieldValue::Float(9.99));
    }

    #[test]
    fn from_json_array_field() {
        let json = serde_json::json!({"objectID": "1", "tags": ["a", "b"]});
        let doc = Document::from_json(&json).unwrap();
        assert_eq!(
            doc.fields["tags"],
            FieldValue::Array(vec![
                FieldValue::Text("a".to_string()),
                FieldValue::Text("b".to_string()),
            ])
        );
    }

    #[test]
    fn from_json_nested_object() {
        let json = serde_json::json!({"objectID": "1", "meta": {"color": "red"}});
        let doc = Document::from_json(&json).unwrap();
        if let FieldValue::Object(obj) = &doc.fields["meta"] {
            assert_eq!(obj["color"], FieldValue::Text("red".to_string()));
        } else {
            panic!("expected Object");
        }
    }

    #[test]
    fn from_json_null_and_bool_preserved() {
        let json =
            serde_json::json!({"objectID": "1", "active": true, "deleted": null, "name": "ok"});
        let doc = Document::from_json(&json).unwrap();
        assert_eq!(doc.fields.get("active"), Some(&FieldValue::Bool(true)));
        assert_eq!(doc.fields.get("deleted"), Some(&FieldValue::Null));
        assert!(doc.fields.contains_key("name"));
    }

    #[test]
    fn document_from_json_preserves_boolean_fields() {
        let document = Document::from_json(&serde_json::json!({
            "objectID": "helm-live-a",
            "name": "Amber Wrench",
            "price": 17,
            "featured": true,
        }))
        .unwrap();

        assert_eq!(
            document.fields.get("featured"),
            Some(&FieldValue::Bool(true))
        );
        assert_eq!(
            field_value_to_json_value(document.fields.get("featured").unwrap()),
            serde_json::json!(true)
        );
    }

    // --- Document::to_json roundtrip ---

    #[test]
    fn to_json_roundtrip() {
        let mut fields = HashMap::new();
        fields.insert("title".to_string(), FieldValue::Text("Hello".to_string()));
        fields.insert("count".to_string(), FieldValue::Integer(5));
        let doc = Document {
            id: "abc".to_string(),
            fields,
        };
        let json = doc.to_json();
        assert_eq!(json["_id"], "abc");
        assert_eq!(json["title"], "Hello");
        assert_eq!(json["count"], 5);
    }

    // --- json_value_to_field_value ---

    #[test]
    fn json_string_to_text() {
        let v = serde_json::json!("hello");
        assert_eq!(
            json_value_to_field_value(&v),
            Some(FieldValue::Text("hello".to_string()))
        );
    }

    #[test]
    fn json_integer_to_integer() {
        let v = serde_json::json!(42);
        assert_eq!(json_value_to_field_value(&v), Some(FieldValue::Integer(42)));
    }

    #[test]
    fn json_float_to_float() {
        let v = serde_json::json!(2.5);
        assert_eq!(json_value_to_field_value(&v), Some(FieldValue::Float(2.5)));
    }

    #[test]
    fn json_null_preserves_customer_content() {
        assert_eq!(
            json_value_to_field_value(&serde_json::Value::Null),
            Some(FieldValue::Null)
        );
        assert_eq!(
            serde_json::to_value(FieldValue::Null).unwrap(),
            serde_json::Value::Null
        );
        assert_eq!(
            serde_json::from_value::<FieldValue>(serde_json::Value::Null).unwrap(),
            FieldValue::Null
        );
    }

    #[test]
    fn json_bool_to_bool() {
        assert_eq!(
            json_value_to_field_value(&serde_json::json!(true)),
            Some(FieldValue::Bool(true))
        );
    }

    #[test]
    fn json_empty_array_preserves_customer_content() {
        assert_eq!(
            json_value_to_field_value(&serde_json::json!([])),
            Some(FieldValue::Array(Vec::new()))
        );
    }

    #[test]
    fn json_array_with_only_nulls_preserves_customer_content() {
        assert_eq!(
            json_value_to_field_value(&serde_json::json!([null])),
            Some(FieldValue::Array(vec![FieldValue::Null]))
        );
    }

    #[test]
    fn json_empty_object_preserves_customer_content() {
        assert_eq!(
            json_value_to_field_value(&serde_json::json!({})),
            Some(FieldValue::Object(HashMap::new()))
        );
    }

    // --- field_value_to_json_value ---

    #[test]
    fn text_roundtrip() {
        let fv = FieldValue::Text("hello".to_string());
        assert_eq!(field_value_to_json_value(&fv), serde_json::json!("hello"));
    }

    #[test]
    fn bool_roundtrip() {
        let fv = FieldValue::Bool(false);
        assert_eq!(field_value_to_json_value(&fv), serde_json::json!(false));
    }

    #[test]
    fn integer_roundtrip() {
        let fv = FieldValue::Integer(42);
        assert_eq!(field_value_to_json_value(&fv), serde_json::json!(42));
    }

    #[test]
    fn float_roundtrip() {
        let fv = FieldValue::Float(2.5);
        assert_eq!(field_value_to_json_value(&fv), serde_json::json!(2.5));
    }

    #[test]
    fn facet_to_string() {
        let fv = FieldValue::Facet("/electronics/phones".to_string());
        assert_eq!(
            field_value_to_json_value(&fv),
            serde_json::json!("/electronics/phones")
        );
    }

    #[test]
    fn array_roundtrip() {
        let fv = FieldValue::Array(vec![
            FieldValue::Text("a".to_string()),
            FieldValue::Integer(1),
        ]);
        assert_eq!(field_value_to_json_value(&fv), serde_json::json!(["a", 1]));
    }

    #[test]
    fn date_roundtrip() {
        let fv = FieldValue::Date(1_000);
        assert_eq!(field_value_to_json_value(&fv), serde_json::json!(1_000));
    }

    #[test]
    fn object_roundtrip() {
        let mut object = std::collections::HashMap::new();
        object.insert("count".to_string(), FieldValue::Integer(2));
        object.insert("label".to_string(), FieldValue::Text("nested".to_string()));

        let fv = FieldValue::Object(object);
        let json = field_value_to_json_value(&fv);

        assert_eq!(json["count"], serde_json::json!(2));
        assert_eq!(json["label"], serde_json::json!("nested"));
    }

    #[test]
    fn float_nan_to_json_null() {
        assert_eq!(
            field_value_to_json_value(&FieldValue::Float(f64::NAN)),
            serde_json::Value::Null
        );
    }

    #[test]
    fn float_infinity_to_json_null() {
        assert_eq!(
            field_value_to_json_value(&FieldValue::Float(f64::INFINITY)),
            serde_json::Value::Null
        );
    }

    #[test]
    fn float_neg_infinity_to_json_null() {
        assert_eq!(
            field_value_to_json_value(&FieldValue::Float(f64::NEG_INFINITY)),
            serde_json::Value::Null
        );
    }

    // --- FieldValue accessors ---

    #[test]
    fn as_text_some() {
        assert_eq!(FieldValue::Text("hi".to_string()).as_text(), Some("hi"));
    }

    #[test]
    fn as_text_none_for_integer() {
        assert_eq!(FieldValue::Integer(1).as_text(), None);
    }

    #[test]
    fn as_bool_some() {
        assert_eq!(FieldValue::Bool(true).as_bool(), Some(true));
    }

    #[test]
    fn as_bool_none_for_text() {
        assert_eq!(FieldValue::Text("true".to_string()).as_bool(), None);
    }

    #[test]
    fn as_integer_some() {
        assert_eq!(FieldValue::Integer(42).as_integer(), Some(42));
    }

    #[test]
    fn as_integer_none_for_text() {
        assert_eq!(FieldValue::Text("x".to_string()).as_integer(), None);
    }

    #[test]
    fn as_float_some() {
        assert_eq!(FieldValue::Float(1.5).as_float(), Some(1.5));
    }

    #[test]
    fn as_float_none_for_text() {
        assert_eq!(FieldValue::Text("x".to_string()).as_float(), None);
    }

    #[test]
    fn as_facet_some() {
        assert_eq!(FieldValue::Facet("/a".to_string()).as_facet(), Some("/a"));
    }

    #[test]
    fn as_facet_none_for_integer() {
        assert_eq!(FieldValue::Integer(1).as_facet(), None);
    }

    #[test]
    fn as_date_some() {
        assert_eq!(FieldValue::Date(1000).as_date(), Some(1000));
    }

    #[test]
    fn as_date_none_for_text() {
        assert_eq!(FieldValue::Text("x".to_string()).as_date(), None);
    }
}
