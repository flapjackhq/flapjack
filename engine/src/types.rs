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
    /// The one identity rule for a record's JSON form: a present `objectID`
    /// names the record (an integer is stringified, as Algolia does; any other
    /// type is refused), and `_id` does only when `objectID` is absent (the
    /// internal form [`Document::to_json`] writes). The flag says whether `_id`
    /// was consumed as the identity; otherwise it is an ordinary attribute, as
    /// in Algolia, where MongoDB exports carry one.
    pub fn json_identity(
        obj: &serde_json::Map<String, serde_json::Value>,
    ) -> crate::error::Result<(std::borrow::Cow<'_, str>, bool)> {
        if let Some(id) = Self::object_id_value(obj.get("objectID"))? {
            return Ok((id, false));
        }
        match obj.get("_id").and_then(|v| v.as_str()) {
            Some(id) => Ok((id.into(), true)),
            None => Err(crate::error::FlapjackError::MissingField(
                "objectID".to_string(),
            )),
        }
    }

    /// The public `objectID` rule, shared by every write path: a nonempty string
    /// is the identity, an integer is stringified (Algolia stores integer
    /// objectIDs as strings) and any other value is refused; an empty string
    /// names no record a URL can address. `None` when there is none.
    pub fn object_id_value(
        value: Option<&serde_json::Value>,
    ) -> crate::error::Result<Option<std::borrow::Cow<'_, str>>> {
        use serde_json::Value;
        match value {
            None => Ok(None),
            Some(Value::String(id)) if id.is_empty() => {
                Err(crate::error::FlapjackError::InvalidDocument(
                    "objectID must not be empty".to_string(),
                ))
            }
            Some(Value::String(id)) => Ok(Some(id.as_str().into())),
            Some(Value::Number(n)) if n.is_i64() || n.is_u64() => Ok(Some(n.to_string().into())),
            Some(_) => Err(crate::error::FlapjackError::InvalidDocument(
                "objectID must be a string or an integer".to_string(),
            )),
        }
    }

    /// Build a record named by `object_id` alone: every body attribute,
    /// including one named `_id`, is stored as an ordinary field.
    pub fn from_body(
        object_id: String,
        body: impl IntoIterator<Item = (String, serde_json::Value)>,
    ) -> Self {
        let fields = body
            .into_iter()
            .filter(|(key, _)| key != "objectID")
            .filter_map(|(key, val)| json_value_to_field_value(&val).map(|v| (key, v)))
            .collect();
        Document {
            id: object_id,
            fields,
        }
    }

    /// Parse a [`Document`] from a JSON object named by [`Document::json_identity`].
    /// All other fields are converted to [`FieldValue`]s.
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

        let (id, id_is_internal) = Self::json_identity(obj)?;

        let mut fields = HashMap::new();
        for (key, val) in obj {
            if key == "objectID" || (id_is_internal && key == "_id") {
                continue;
            }
            if let Some(field_value) = json_value_to_field_value(val) {
                fields.insert(key.clone(), field_value);
            }
        }

        Ok(Document {
            id: id.into_owned(),
            fields,
        })
    }

    /// Convert Document back to flat JSON format: {"_id": "...", "field1": value1, ...}.
    /// A record with its own `_id` attribute is named by `objectID` instead, so
    /// [`Document::from_json`] reads the same identity back; every other record
    /// keeps the `_id` form. A field named `objectID` is never written: it is
    /// only the filter copy a record read back from the index carries, and
    /// writing it beside `_id` would turn that `_id` into an attribute.
    pub fn to_json(&self) -> serde_json::Value {
        let identity_key = if self.fields.contains_key("_id") {
            "objectID"
        } else {
            "_id"
        };
        let mut map = serde_json::Map::new();
        map.insert(
            identity_key.to_string(),
            serde_json::Value::String(self.id.clone()),
        );

        for (key, field_value) in &self.fields {
            if key != identity_key && key != "objectID" {
                map.insert(key.clone(), field_value_to_json_value(field_value));
            }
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

#[path = "numeric_decimal.rs"]
mod numeric_decimal;
pub use numeric_decimal::DecimalBound;

/// A numeric bound retains its source type until a segment chooses its column.
#[derive(Debug, Clone, PartialEq)]
pub enum NumericValue {
    I64(i64),
    U64(u64),
    F64(f64),
    Decimal(DecimalBound),
}

impl std::str::FromStr for NumericValue {
    type Err = &'static str;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.contains(['.', 'e', 'E']) {
            return DecimalBound::parse(text).map(Self::Decimal);
        }
        text.parse::<i64>()
            .map(Self::I64)
            .or_else(|_| text.parse::<u64>().map(Self::U64))
            .map_err(|_| "Integer bound is outside i64 and u64")
    }
}

impl std::fmt::Display for NumericValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::I64(value) => write!(f, "{value}"),
            Self::U64(value) => write!(f, "{value}"),
            Self::F64(value) => write!(f, "{value:?}"),
            Self::Decimal(value) => write!(f, "{value}"),
        }
    }
}

impl NumericValue {
    pub fn is_finite(&self) -> bool {
        !matches!(self, Self::F64(value) if !value.is_finite())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NumericOperator {
    Equal,
    NotEqual,
    Greater,
    GreaterEqual,
    Less,
    LessEqual,
}

impl NumericOperator {
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "=" => Self::Equal,
            "!=" => Self::NotEqual,
            ">" => Self::Greater,
            ">=" => Self::GreaterEqual,
            "<" => Self::Less,
            "<=" => Self::LessEqual,
            _ => return None,
        })
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Equal => "=",
            Self::NotEqual => "!=",
            Self::Greater => ">",
            Self::GreaterEqual => ">=",
            Self::Less => "<",
            Self::LessEqual => "<=",
        }
    }
}

/// A composable filter tree for narrowing search results.
///
/// Filters can be combined with [`Filter::And`] and [`Filter::Or`].
#[derive(Debug, Clone, PartialEq)]
pub enum Filter {
    Equals {
        field: String,
        value: FieldValue,
    },
    NotEquals {
        field: String,
        value: FieldValue,
    },
    GreaterThan {
        field: String,
        value: FieldValue,
    },
    GreaterThanOrEqual {
        field: String,
        value: FieldValue,
    },
    LessThan {
        field: String,
        value: FieldValue,
    },
    LessThanOrEqual {
        field: String,
        value: FieldValue,
    },
    Range {
        field: String,
        min: f64,
        max: f64,
    },
    NumericInterval {
        field: String,
        min: NumericValue,
        max: NumericValue,
    },
    DecimalComparison {
        field: String,
        operator: NumericOperator,
        value: DecimalBound,
    },
    UnsignedComparison {
        field: String,
        operator: NumericOperator,
        value: u64,
    },
    Not(Box<Filter>),
    And(Vec<Filter>),
    Or(Vec<Filter>),
}

impl Filter {
    pub fn numeric_comparison(
        field: String,
        operator: NumericOperator,
        value: NumericValue,
    ) -> Self {
        let value = match value {
            NumericValue::I64(value) => FieldValue::Integer(value),
            NumericValue::F64(value) => FieldValue::Float(value),
            NumericValue::Decimal(value) => {
                return Self::DecimalComparison {
                    field,
                    operator,
                    value,
                };
            }
            NumericValue::U64(value) => {
                return Self::UnsignedComparison {
                    field,
                    operator,
                    value,
                }
            }
        };
        match operator {
            NumericOperator::Equal => Self::Equals { field, value },
            NumericOperator::NotEqual => Self::NotEquals { field, value },
            NumericOperator::Greater => Self::GreaterThan { field, value },
            NumericOperator::GreaterEqual => Self::GreaterThanOrEqual { field, value },
            NumericOperator::Less => Self::LessThan { field, value },
            NumericOperator::LessEqual => Self::LessThanOrEqual { field, value },
        }
    }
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

/// How the tag route served each execution of a search: the first
/// variants, then the split alternatives' second run when there is one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagReport {
    pub executions: Vec<TagExecution>,
}

/// One execution: routed or today's path, and what its tags cost, every
/// word of the query together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TagExecution {
    pub routed: bool,
    /// Query words ranked from tags (one tag per word and record).
    pub words: u64,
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
    /// One record's positions decoded from one list, for proximity.
    pub position_reads: u64,
    /// Count, then rank: 1 when the execution counted its matches first;
    /// `ranked_all` 1 when it then ranked every match (no tag built), 0 when
    /// it fell back to the tags. Entries the count read, and list seeks of
    /// the ranking.
    pub counted: u64,
    pub ranked_all: u64,
    pub count_entries: u64,
    /// List cursors and filter scorers the count opened, and its
    /// per-candidate list membership tests.
    pub count_opens: u64,
    pub count_seek_tests: u64,
    pub probe_seeks: u64,
    /// When the matches did not fit the work: 1 in the one way it stopped,
    /// ranking the top bucket only (`stop_top`), a proved walk, or the walk
    /// budget; the static-order records walked, and the walk's rounds.
    pub stop_top: u64,
    pub stop_proved: u64,
    pub stop_budget: u64,
    pub walked: u64,
    pub walk_rounds: u64,
}

impl TagExecution {
    pub fn todays_path() -> Self {
        Self::default()
    }
}

/// Results returned by [`IndexManager::search`](crate::IndexManager::search).
#[derive(Debug, Clone)]
pub struct SearchResult {
    /// Effective synonym setting after key, rule and request resolution.
    pub effective_enable_synonyms: Option<bool>,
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
    /// False when facet counts are estimates. Every path counts exactly
    /// today. Rendered as `exhaustive.facetsCount` and `exhaustiveFacetsCount`.
    pub exhaustive_facets_count: bool,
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
    // Only COPY/MOVE tasks have a second endpoint. MOVE reconstructs these
    // from its existing durable intent; ordinary tasks keep one exact owner.
    #[serde(skip)]
    pub(crate) operation_indexes: Option<[String; 2]>,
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
    // The exact no-effect marker sequence, or the captured tail of an internal zero-row barrier.
    #[serde(skip)]
    pub(crate) ha_noop_source_seq: Option<u64>,
    #[serde(skip)]
    pub(crate) write_timing: Option<std::sync::Arc<crate::index::write_queue::timing::TaskTiming>>,
    #[cfg(feature = "s3-snapshots")]
    #[serde(skip)]
    pub(crate) ha_retry:
        Option<std::sync::Arc<crate::index::ha_log::task_numbers::retry_results::Record>>,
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
    /// The exact index recorded in an engine-issued task or native export ID.
    /// UUID, numeric and internal suffixes contain no underscores; index names may.
    pub fn index_name(&self) -> Option<&str> {
        Self::index_name_from_id(&self.id)
    }

    pub(crate) fn index_name_from_id(id: &str) -> Option<&str> {
        let rest = id
            .strip_prefix("task_")
            .or_else(|| id.strip_prefix("export_"))?;
        let (index, suffix) = rest.rsplit_once('_')?;
        (!index.is_empty() && !suffix.is_empty()).then_some(index)
    }

    /// Exact recorded endpoints; a COPY/MOVE may be waited on either one.
    pub fn index_names(&self) -> impl Iterator<Item = &str> {
        self.index_name().into_iter().chain(
            self.operation_indexes
                .as_ref()
                .filter(|pair| {
                    pair.iter()
                        .any(|name| Some(name.as_str()) == self.index_name())
                })
                .into_iter()
                .flatten()
                .map(String::as_str),
        )
    }

    pub fn owns_index(&self, index: &str) -> bool {
        self.index_names().any(|owner| owner == index)
    }

    pub(crate) fn set_operation_indexes(&mut self, source: &str, destination: &str) {
        self.operation_indexes = Some([source.to_owned(), destination.to_owned()]);
    }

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
            #[cfg(feature = "s3-snapshots")]
            ha_retry: None,
            operation_indexes: None,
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
    fn from_json_object_id_names_the_record_and_keeps_body_id() {
        let json = serde_json::json!({"_id": "mongo", "objectID": "public", "v": 1});
        let doc = Document::from_json(&json).unwrap();
        assert_eq!(doc.id, "public");
        assert_eq!(doc.fields["_id"], FieldValue::Text("mongo".to_string()));
    }

    #[test]
    fn from_json_present_object_id_is_the_identity_or_the_record_is_refused() {
        // Algolia stringifies an integer objectID.
        let doc = Document::from_json(&serde_json::json!({"objectID": 123, "_id": "m"})).unwrap();
        assert_eq!(doc.id, "123");
        assert_eq!(doc.fields["_id"], FieldValue::Text("m".to_string()));
        for object_id in [
            serde_json::json!(1.5),
            serde_json::json!(null),
            serde_json::json!({}),
        ] {
            let record = serde_json::json!({"objectID": object_id, "_id": "m"});
            assert!(Document::from_json(&record).is_err(), "{record}");
        }
    }

    #[test]
    fn to_json_of_a_read_back_record_does_not_grow_an_id_attribute() {
        // Stored records read back carry a filter copy of objectID as a field.
        let doc = Document::from_body(
            "x".to_string(),
            [("title".to_string(), serde_json::json!("t"))],
        );
        let mut read_back = doc.clone();
        read_back
            .fields
            .insert("objectID".to_string(), FieldValue::Text("x".to_string()));
        let restored = Document::from_json(&read_back.to_json()).unwrap();
        assert_eq!(restored.id, "x");
        assert_eq!(restored.fields, doc.fields);
    }

    #[test]
    fn to_json_round_trips_a_record_with_its_own_id_attribute() {
        let doc = Document::from_body(
            "public".to_string(),
            [("_id".to_string(), serde_json::json!("mongo"))],
        );
        let restored = Document::from_json(&doc.to_json()).unwrap();
        assert_eq!(restored.id, "public");
        assert_eq!(restored.fields, doc.fields);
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
