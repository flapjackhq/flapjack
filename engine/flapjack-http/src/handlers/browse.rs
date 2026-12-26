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
#[derive(Default, Deserialize)]
pub struct BrowseRequest {
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(flatten, deserialize_with = "deserialize_browse_search")]
    pub search: SearchRequest,
}

const REFUSED_BROWSE_FIELDS: &[&str] = &[
    "restrictSearchableAttributes",
    "similarQuery",
    "aroundLatLng",
    "aroundLatLngViaIP",
    "aroundRadius",
    "insideBoundingBox",
    "insidePolygon",
    "offset",
    "length",
    "page",
];

fn deserialize_browse_search<'de, D>(deserializer: D) -> Result<SearchRequest, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct BrowseFields;
    impl<'de> serde::de::Visitor<'de> for BrowseFields {
        type Value = serde_json::Map<String, serde_json::Value>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("browse fields")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut input: M,
        ) -> Result<Self::Value, M::Error> {
            let mut fields = serde_json::Map::new();
            while let Some(name) = input.next_key::<String>()? {
                if is_browse_search_field(&name) {
                    if fields.contains_key(&name) {
                        return Err(serde::de::Error::custom(format!(
                            "Duplicate browse field {name}"
                        )));
                    }
                    fields.insert(name, input.next_value()?);
                } else {
                    input.next_value::<serde::de::IgnoredAny>()?;
                }
            }
            Ok(fields)
        }
    }
    let fields = deserializer.deserialize_map(BrowseFields)?;
    let names = fields.keys().cloned().collect::<Vec<_>>().join(", ");
    serde_json::from_value(serde_json::Value::Object(fields))
        .map_err(|e| serde::de::Error::custom(format!("Invalid browse fields {names}: {e}")))
}

fn is_browse_search_field(name: &str) -> bool {
    REFUSED_BROWSE_FIELDS.contains(&name)
        || matches!(
            name,
            "query"
                | "filters"
                | "facetFilters"
                | "numericFilters"
                | "tagFilters"
                | "hitsPerPage"
                | "attributesToRetrieve"
                | "params"
        )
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
    fn apply_params_string(&mut self) -> Result<(), FlapjackError> {
        let params = self.search.params.clone().unwrap_or_default();
        for (name, value) in url::form_urlencoded::parse(params.as_bytes()) {
            if REFUSED_BROWSE_FIELDS.contains(&name.as_ref())
                && !(name == "page" && value.parse::<usize>() == Ok(0))
            {
                return Err(crate::dto::exact_error(&name));
            }
            if name == "cursor" {
                self.cursor = Some(value.to_string());
            }
        }
        self.search.apply_params_string();
        self.search.validate_exact_geo()?;
        for (name, active) in [
            (
                "restrictSearchableAttributes",
                self.search.restrict_searchable_attributes.is_some(),
            ),
            ("similarQuery", self.search.similar_query.is_some()),
            (
                "aroundLatLngViaIP",
                self.search.around_lat_lng_via_ip == Some(true),
            ),
            ("offset", self.search.offset.is_some()),
            ("length", self.search.length.is_some()),
            ("page", self.search.page != 0),
        ] {
            if active {
                return Err(crate::dto::exact_error(name));
            }
        }
        Ok(())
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
    let mut effective_query = req.search.query.clone();
    let mut effective_filters = req.search.filters.clone();
    let mut effective_hits_per_page = req
        .search
        .hits_per_page
        .unwrap_or(default_browse_hits_per_page());

    if let Some(cursor) = cursor {
        effective_query = cursor
            .query
            .clone()
            .unwrap_or_else(|| req.search.query.clone());
        // Cursor-driven pagination must keep the original filter context, including
        // "no filters", instead of allowing request-time overrides.
        effective_filters = cursor.filters.clone();
        effective_hits_per_page = cursor.hits_per_page.unwrap_or(effective_hits_per_page);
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
    payload: Result<Json<BrowseRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<axum::response::Response, FlapjackError> {
    let Json(mut req) = payload.map_err(|e| FlapjackError::InvalidQuery(e.body_text()))?;
    let restrictions = super::restrictions::ReadRestrictions::parse(&headers)?;
    let privacy_settings = if restrictions.hide {
        super::restrictions::settings_for_read_async(&state, &index_name).await?
    } else {
        None
    };
    req.apply_params_string()?;
    let dictionary_snapshot = super::search::capture_required_configuration(
        &state,
        application.as_ref().map(|Extension(id)| id.0.as_str()),
        required_configuration.map(|Extension(required)| required),
    )?;

    let cursor = req.cursor.as_deref().map(decode_cursor).transpose()?;
    let (effective_query, mut effective_filters, effective_hits_per_page) =
        resolve_browse_params(&req, cursor.as_ref());

    // Validate supplied predicates even on a continuation; the cursor still
    // owns the effective first-page predicate.
    let body_filter = req.search.build_browse_filter()?;
    let filter = if cursor.is_some() {
        effective_filters
            .as_deref()
            .map(parse_filter)
            .transpose()
            .map_err(|_| crate::dto::exact_error("filters"))?
    } else {
        effective_filters = body_filter.as_ref().map(|(_, text)| text.clone());
        body_filter.map(|(filter, _)| filter)
    };

    // The key's forced parameters and filter, applied as on search.
    let mut keyed = SearchRequest {
        hits_per_page: Some(effective_hits_per_page),
        attributes_to_retrieve: req.search.attributes_to_retrieve.clone(),
        ..Default::default()
    };
    key.apply_to_record_read(&mut keyed)?;
    req.search.attributes_to_retrieve = keyed.attributes_to_retrieve;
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

    let mut hits = shape_browse_hits(
        &page.documents,
        req.search.attributes_to_retrieve.as_deref(),
    );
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
        attributes_to_retrieve: req.search.attributes_to_retrieve.clone(),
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
            search: SearchRequest {
                query: "from-request".into(),
                filters: Some("brand:acme".into()),
                hits_per_page: Some(50),
                ..Default::default()
            },
            ..Default::default()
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
