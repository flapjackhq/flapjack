//! Stub summary for browse.rs.
use axum::{
    extract::{Path, State},
    Extension, Json,
};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use super::AppState;
use crate::auth::AuthenticatedAppId;
use crate::dto::SearchRequest;
use crate::filter_parser::parse_filter;
use crate::handlers::search::build_params_echo;
use flapjack::error::FlapjackError;
use flapjack::index::SearchOptions;

use flapjack::types::field_value_to_json_value;

/// Deserialized body for the browse endpoint, supporting cursor-based pagination, optional query/filter parameters, and an Algolia-compatible `params` query-string override.
#[derive(Deserialize)]
pub struct BrowseRequest {
    #[serde(default)]
    pub cursor: Option<String>,

    #[serde(default)]
    pub query: String,

    #[serde(default)]
    pub filters: Option<String>,

    #[serde(default = "default_browse_hits_per_page")]
    #[serde(rename = "hitsPerPage")]
    pub hits_per_page: usize,

    #[serde(default, rename = "attributesToRetrieve")]
    pub attributes_to_retrieve: Option<Vec<String>>,

    #[serde(default)]
    pub params: Option<String>,
}

fn default_browse_hits_per_page() -> usize {
    1000
}

/// The continuation a browse page returns. Pages walk matches in objectID
/// order, so the next page starts strictly after `after` on whatever reader
/// serves it: commits, merges and another node cannot repeat or skip a
/// record that existed and matched for the whole browse.
#[derive(Serialize, Deserialize)]
struct BrowseCursor {
    /// The last objectID returned.
    after: String,
    /// The first page's exact match count, so later pages need no count.
    #[serde(rename = "nbHits")]
    nb_hits: usize,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    filters: Option<String>,
    #[serde(default, rename = "hitsPerPage")]
    hits_per_page: Option<usize>,
}

impl BrowseRequest {
    /// Merge the URL-encoded `params` query string into the top-level fields.
    ///
    /// Delegates to `SearchRequest::apply_params_string` so that key-value pairs inside `params` (e.g. `filters=...&hitsPerPage=50`) override the corresponding fields on this request. Consumes `self.params` in the process.
    fn apply_params_string(&mut self) {
        let mut req = SearchRequest {
            query: self.query.clone(),
            filters: self.filters.clone(),
            hits_per_page: Some(self.hits_per_page),
            attributes_to_retrieve: self.attributes_to_retrieve.clone(),
            params: self.params.take(),
            ..Default::default()
        };

        req.apply_params_string();

        self.query = req.query;
        self.filters = req.filters;
        self.hits_per_page = req.hits_per_page.unwrap_or(default_browse_hits_per_page());
        self.attributes_to_retrieve = req.attributes_to_retrieve;
    }
}

fn decode_cursor(cursor_str: &str) -> Result<BrowseCursor, FlapjackError> {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(cursor_str)
        .map_err(|_| FlapjackError::InvalidQuery("Invalid cursor".to_string()))?;
    let cursor_json = String::from_utf8(decoded)
        .map_err(|_| FlapjackError::InvalidQuery("Invalid cursor encoding".to_string()))?;
    serde_json::from_str(&cursor_json)
        .map_err(|_| FlapjackError::InvalidQuery("Invalid cursor format".to_string()))
}

fn encode_cursor(cursor: &BrowseCursor) -> String {
    let cursor_json = serde_json::to_string(cursor).unwrap();
    base64::engine::general_purpose::STANDARD.encode(cursor_json.as_bytes())
}

/// TODO: Document resolve_browse_params.
fn resolve_browse_params(
    req: &BrowseRequest,
    cursor: Option<&BrowseCursor>,
) -> (String, Option<String>, usize) {
    let mut effective_query = req.query.clone();
    let mut effective_filters = req.filters.clone();
    let mut effective_hits_per_page = req.hits_per_page;

    if let Some(cursor) = cursor {
        effective_query = cursor.query.clone().unwrap_or_else(|| req.query.clone());
        // Cursor-driven pagination must keep the original filter context, including
        // "no filters", instead of allowing request-time overrides.
        effective_filters = cursor.filters.clone();
        effective_hits_per_page = cursor.hits_per_page.unwrap_or(req.hits_per_page);
    }

    (effective_query, effective_filters, effective_hits_per_page)
}

/// TODO: Document shape_browse_hits.
fn shape_browse_hits(
    documents: &[flapjack::types::Document],
    attributes_to_retrieve: Option<&[String]>,
) -> Vec<serde_json::Value> {
    documents
        .iter()
        .map(|document| {
            let mut doc_map = serde_json::Map::new();
            doc_map.insert(
                "objectID".to_string(),
                serde_json::Value::String(document.id.clone()),
            );

            for (key, value) in &document.fields {
                if let Some(attrs) = attributes_to_retrieve {
                    if !super::restrictions::retrieves(attrs, key) {
                        continue;
                    }
                }
                doc_map.insert(key.clone(), field_value_to_json_value(value));
            }

            serde_json::Value::Object(doc_map)
        })
        .collect()
}

/// Browse all documents in an index with cursor-based pagination.
///
/// Supports Algolia-compatible browse payloads, including `params` overrides,
/// stable cursor validation, filter parsing, and attribute projection for
/// large index scans that should not rely on ranked search pagination.
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/browse",
    tag = "documents",
    params(
        ("indexName" = String, Path, description = "Index name")
    ),
    request_body(content = serde_json::Value, description = "Browse request with optional cursor"),
    responses(
        (status = 200, description = "Documents page with cursor", body = serde_json::Value),
        (status = 404, description = "Index not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn browse_index(
    State(state): State<Arc<AppState>>,
    Path(index_name): Path<String>,
    application: Option<Extension<AuthenticatedAppId>>,
    required_configuration: Option<Extension<crate::auth::RequiredApplicationConfiguration>>,
    key: crate::auth::RequestKey,
    headers: axum::http::HeaderMap,
    Json(mut req): Json<BrowseRequest>,
) -> Result<axum::response::Response, FlapjackError> {
    let restrictions = super::restrictions::ReadRestrictions::parse(&headers)?;
    let privacy_settings = if restrictions.hide {
        super::restrictions::settings_for_read_async(&state, &index_name).await?
    } else {
        None
    };
    req.apply_params_string();
    let dictionary_snapshot = super::search::capture_required_configuration(
        &state,
        application.as_ref().map(|Extension(id)| id.0.as_str()),
        required_configuration.map(|Extension(required)| required),
    )?;

    let cursor = req.cursor.as_deref().map(decode_cursor).transpose()?;
    let (effective_query, effective_filters, effective_hits_per_page) =
        resolve_browse_params(&req, cursor.as_ref());

    let filter = if let Some(filter_str) = &effective_filters {
        Some(
            parse_filter(filter_str)
                .map_err(|e| FlapjackError::InvalidQuery(format!("Filter parse error: {}", e)))?,
        )
    } else {
        None
    };

    // The key's forced parameters and filter, applied as on search.
    let mut keyed = SearchRequest {
        hits_per_page: Some(effective_hits_per_page),
        attributes_to_retrieve: req.attributes_to_retrieve.clone(),
        ..Default::default()
    };
    key.apply_to_record_read(&mut keyed)?;
    req.attributes_to_retrieve = keyed.attributes_to_retrieve;
    let filter = super::restrictions::and_forced(filter, keyed.key_filter.as_ref());

    let hits_per_page = keyed
        .hits_per_page
        .unwrap_or(effective_hits_per_page)
        .min(1000);
    if hits_per_page == 0 {
        return Err(FlapjackError::InvalidQuery(
            "hitsPerPage must be between 1 and 1000".to_string(),
        ));
    }

    // An exact walk: no ranking and no search total, so paginationLimitedTo
    // does not apply (Algolia browse semantics expect all docs can be scanned).
    let page = state.manager.browse_page(
        &index_name,
        &effective_query,
        &SearchOptions {
            dictionary_application_id: application.as_ref().map(|Extension(id)| id.0.as_str()),
            dictionary_snapshot: dictionary_snapshot.as_deref(),
            filter: filter.as_ref(),
            ..Default::default()
        },
        (cursor.as_ref().map(|c| c.after.as_str()), hits_per_page),
        cursor.as_ref().map(|cursor| cursor.nb_hits),
    )?;
    let total = page.count;

    let mut hits = shape_browse_hits(&page.documents, req.attributes_to_retrieve.as_deref());
    if let Some(settings) = privacy_settings {
        for hit in &mut hits {
            super::restrictions::hide_record(hit, &settings);
        }
    }

    let next_cursor = page.documents.last().filter(|_| page.more).map(|last| {
        encode_cursor(&BrowseCursor {
            after: last.id.clone(),
            nb_hits: total,
            query: Some(effective_query.clone()),
            filters: effective_filters.clone(),
            hits_per_page: Some(hits_per_page),
        })
    });

    let nb_pages = if total == 0 {
        0
    } else {
        total.div_ceil(hits_per_page)
    };
    let params_echo = build_params_echo(&SearchRequest {
        query: effective_query.clone(),
        filters: effective_filters.clone(),
        hits_per_page: Some(hits_per_page),
        attributes_to_retrieve: req.attributes_to_retrieve.clone(),
        ..Default::default()
    });

    let mut response = serde_json::Map::new();
    response.insert("hits".to_string(), serde_json::Value::Array(hits));
    response.insert("nbHits".to_string(), serde_json::json!(total));
    response.insert("page".to_string(), serde_json::json!(0));
    response.insert("nbPages".to_string(), serde_json::json!(nb_pages));
    response.insert("hitsPerPage".to_string(), serde_json::json!(hits_per_page));
    response.insert(
        "query".to_string(),
        serde_json::Value::String(effective_query),
    );
    response.insert("params".to_string(), serde_json::Value::String(params_echo));
    // The last page leaves `cursor` out: Algolia clients' `browseObjects`
    // stops only when it is absent, and asks for page one again on null.
    if let Some(cursor) = next_cursor {
        response.insert("cursor".to_string(), serde_json::Value::String(cursor));
    }

    Ok(restrictions.acknowledge(Json(serde_json::Value::Object(response)), true, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cursor(query: &str, filters: Option<&str>, hits_per_page: usize) -> BrowseCursor {
        BrowseCursor {
            after: "r00015".to_string(),
            nb_hits: 40,
            query: Some(query.to_string()),
            filters: filters.map(str::to_string),
            hits_per_page: Some(hits_per_page),
        }
    }

    #[test]
    fn cursor_round_trips_position_count_and_context() {
        let encoded = encode_cursor(&cursor("hello", Some("category:books"), 33));
        let parsed = decode_cursor(&encoded).expect("valid cursor");
        assert_eq!(parsed.after, "r00015");
        assert_eq!(parsed.nb_hits, 40);
        assert_eq!(parsed.query.as_deref(), Some("hello"));
        assert_eq!(parsed.filters.as_deref(), Some("category:books"));
        assert_eq!(parsed.hits_per_page, Some(33));
    }

    fn invalid_query_message(cursor: &str) -> String {
        match decode_cursor(cursor) {
            Err(FlapjackError::InvalidQuery(message)) => message,
            Err(other) => panic!("unexpected error: {other:?}"),
            Ok(_) => panic!("expected an invalid cursor"),
        }
    }

    #[test]
    fn decode_cursor_rejects_malformed_tokens() {
        let engine = base64::engine::general_purpose::STANDARD;
        assert_eq!(invalid_query_message("%%%not-base64%%%"), "Invalid cursor");
        assert_eq!(
            invalid_query_message(&engine.encode([0xff, 0xfe, 0xfd])),
            "Invalid cursor encoding"
        );
        assert_eq!(
            invalid_query_message(&engine.encode("not-json")),
            "Invalid cursor format"
        );
        // An offset cursor from an earlier build has no position to resume.
        assert_eq!(
            invalid_query_message(&engine.encode(r#"{"offset":15,"generation":7}"#)),
            "Invalid cursor format"
        );
    }

    fn request() -> BrowseRequest {
        BrowseRequest {
            cursor: None,
            query: "from-request".to_string(),
            filters: Some("brand:acme".to_string()),
            hits_per_page: 50,
            attributes_to_retrieve: None,
            params: None,
        }
    }

    #[test]
    fn resolve_browse_params_prefers_cursor_values() {
        let cursor = cursor("from-cursor", Some("brand:globex"), 70);
        let (query, filters, hits_per_page) = resolve_browse_params(&request(), Some(&cursor));
        assert_eq!(query, "from-cursor");
        assert_eq!(filters.as_deref(), Some("brand:globex"));
        assert_eq!(hits_per_page, 70);
    }

    #[test]
    fn resolve_browse_params_cursor_without_filters_clears_request_filters() {
        let cursor = cursor("from-cursor", None, 70);
        let (query, filters, hits_per_page) = resolve_browse_params(&request(), Some(&cursor));
        assert_eq!(query, "from-cursor");
        assert!(filters.is_none());
        assert_eq!(hits_per_page, 70);
    }
}

#[cfg(test)]
#[path = "browse_exact_tests.rs"]
mod exact_tests;
