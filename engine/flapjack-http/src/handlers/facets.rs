//! Handlers for the facet-value search endpoint, supporting query highlighting, filtering, and configurable sort order.
use super::AppState;
use crate::dto::{FacetHit, SearchFacetValuesRequest, SearchFacetValuesResponse};
use axum::{
    extract::{FromRequest, Path, State},
    response::IntoResponse,
    Json,
};
use flapjack::error::FlapjackError;
use flapjack::index::settings::IndexSettings;
use flapjack::types::{FacetCount, FacetRequest};
use std::sync::Arc;
use std::time::Instant;

pub fn parse_facet_params(params_str: &str) -> SearchFacetValuesRequest {
    let mut req = SearchFacetValuesRequest {
        facet_query: String::new(),
        filters: None,
        max_facet_hits: 10,
        sort_facet_values_by: None,
    };
    apply_facet_params(&mut req, params_str);
    req
}

fn apply_facet_params(req: &mut SearchFacetValuesRequest, params_str: &str) {
    for (key, value) in url::form_urlencoded::parse(params_str.as_bytes()) {
        match key.as_ref() {
            "facetQuery" => req.facet_query = value.into_owned(),
            "filters" => req.filters = Some(value.into_owned()),
            "maxFacetHits" => req.max_facet_hits = value.parse().unwrap_or(10),
            "sortFacetValuesBy" => req.sort_facet_values_by = Some(value.into_owned()),
            _ => {}
        }
    }
}

/// Highlight the first case-insensitive facet match with the ordinary hit tag owner.
///
/// Returns the original value unchanged when `query` is empty or not found. The match preserves the original casing of the value.
fn highlight_facet_match(
    value: &str,
    query: &str,
    highlighter: &flapjack::query::highlighter::Highlighter,
) -> String {
    if query.is_empty() {
        return value.to_string();
    }
    let lowered = flapjack::query::highlighter::LowercasedText::new(value);
    let query_lower = query.to_lowercase();
    if let Some(pos) = lowered.lower.find(&query_lower) {
        // The match is found in the lowercase value; map it back onto `value`
        // so both ends sit on its character boundaries.
        let (start, end) = lowered.original_range(pos, pos + query_lower.len());
        highlighter.apply_highlights(value, &[(start, end)])
    } else {
        value.to_string()
    }
}

fn use_alpha_facet_sort(
    request_sort_facet_values_by: Option<&str>,
    settings_sort_facet_values_by: Option<&str>,
) -> bool {
    request_sort_facet_values_by
        .or(settings_sort_facet_values_by)
        .unwrap_or("count")
        == "alpha"
}

fn sort_facet_counts(counts: &mut Vec<&FacetCount>, sort_alpha: bool) {
    if sort_alpha {
        counts.sort_by(|a, b| a.path.cmp(&b.path));
    } else {
        counts.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.path.cmp(&b.path)));
    }
}

/// HA reads use the fallible canonical policy seam, which preserves a held
/// primary's refusal for direct indexes and sorted views. Ordinary loading stays
/// on the same file/missing-index path.
fn facet_settings(
    state: &AppState,
    index_name: &str,
) -> Result<Option<IndexSettings>, FlapjackError> {
    #[cfg(test)]
    facet_worker_tests::hold_search(&format!("settings:{index_name}"));
    if state.manager.ha_log().is_some() {
        return state
            .manager
            .try_get_settings(index_name)
            .map(|settings| settings.map(|settings| (*settings).clone()));
    }
    let path = state
        .manager
        .base_path
        .join(index_name)
        .join("settings.json");
    if path.exists() {
        IndexSettings::load(path).map(Some)
    } else {
        Ok(None)
    }
}

// Validate the wire grammar and compiler limits before dispatching a query
// worker. The canonical filter schema needs no index or settings I/O here.
fn validate_facet_filters(request: &crate::dto::SearchRequest) -> Result<(), FlapjackError> {
    let filter = super::restrictions::and_forced(
        request.build_combined_filter()?,
        request.forced_filter.as_ref(),
    );
    if let Some(filter) = filter {
        let schema = flapjack::index::schema::SchemaBuilder::new()
            .build()
            .to_tantivy();
        let _ = flapjack::query::FilterCompiler::new(schema)
            .compile_exact(&filter, None)
            .map_err(|error| FlapjackError::InvalidQuery(format!("Invalid filters: {error}")))?;
    }
    if let Some(optional) = &request.optional_filters {
        let _ = flapjack::query::algolia_filters::parse_optional_filters_grouped(optional)?;
    }
    Ok(())
}

/// Search for facet values from a multi-search `type: "facet"` query.
/// Called by the batch_search handler when a request has `type: "facet"`.
pub async fn search_facet_values_inline(
    state: Arc<AppState>,
    index_name: &str,
    request: &crate::dto::SearchRequest,
    dictionary_application_id: Option<String>,
) -> Result<serde_json::Value, FlapjackError> {
    let start = Instant::now();
    let index_name = index_name.to_owned();
    let request = request.clone();
    validate_facet_filters(&request)?;
    // Ordinary searches use this runtime's blocking pool too. Keep settings
    // reads, engine execution and facet formatting off async workers.
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        facet_worker_tests::hold_search(&format!("dispatch:{index_name}"));
        search_facet_values_inline_sync(
            state,
            &index_name,
            &request,
            start,
            dictionary_application_id.as_deref(),
        )
    })
    .await
    .map_err(|error| FlapjackError::Io(format!("facet search worker failed: {error}")))?
}

fn search_facet_values_inline_sync(
    state: Arc<AppState>,
    index_name: &str,
    request: &crate::dto::SearchRequest,
    start: Instant,
    dictionary_application_id: Option<&str>,
) -> Result<serde_json::Value, FlapjackError> {
    let facet_name = request.facet.as_deref().unwrap_or_default();
    let facet_query = request.facet_query.as_deref().unwrap_or_default();
    let max_facet_hits = request.max_facet_hits.unwrap_or(10);
    let sort_facet_values_by = request.sort_facet_values_by.as_deref();
    if request.forced_filter.is_some() {
        super::search::single_execution::reject_forced_non_keyword(&state, index_name, request)?;
    }
    flapjack::index::manager::validate_index_name(index_name)?;

    let settings = if request.hide_unretrievable {
        super::restrictions::settings_for_read(&state, index_name)?
            .map(|settings| (*settings).clone())
    } else {
        facet_settings(&state, index_name)?
    };
    let Some(settings) = settings else {
        // Return empty facet hits for missing index (don't fail the batch).
        return Ok(serde_json::json!({
            "facetHits": [], "exhaustiveFacetsCount": true, "processingTimeMS": 0
        }));
    };

    if !settings.facet_search_allowed(facet_name) {
        return Ok(serde_json::json!({
            "facetHits": [],
            "exhaustiveFacetsCount": true,
            "processingTimeMS": 0
        }));
    }

    let facet_request = FacetRequest {
        field: facet_name.to_string(),
        path: format!("/{}", facet_name),
        value_query: (!facet_query.is_empty()).then(|| facet_query.to_string()),
    };

    #[cfg(test)]
    facet_worker_tests::hold_search(index_name);
    let result = super::search::execute_facet_search(
        &state,
        index_name,
        request,
        facet_request,
        &settings,
        dictionary_application_id,
    )?;

    let facet_counts = result.facets.get(facet_name);
    let query_lower = facet_query.to_lowercase();
    let empty_vec = Vec::new();
    let counts = facet_counts.unwrap_or(&empty_vec);

    let mut matching: Vec<_> = counts
        .iter()
        .filter(|fc| {
            if query_lower.is_empty() {
                return true;
            }
            let leaf_value = fc.path.rsplit(" > ").next().unwrap_or(&fc.path);
            leaf_value.to_lowercase().contains(&query_lower)
        })
        .collect();

    let sort_alpha = use_alpha_facet_sort(
        sort_facet_values_by,
        settings.sort_facet_values_by.as_deref(),
    );
    sort_facet_counts(&mut matching, sort_alpha);

    let highlighter = super::search::build_highlighter(request, Some(&settings));
    let hits: Vec<serde_json::Value> = matching
        .into_iter()
        .take(max_facet_hits)
        .map(|fc| {
            let value = fc.path.clone();
            let highlighted = if facet_query.is_empty() {
                value.clone()
            } else {
                highlight_facet_match(&value, facet_query, &highlighter)
            };
            serde_json::json!({
                "value": value,
                "highlighted": highlighted,
                "count": fc.count
            })
        })
        .collect();

    Ok(serde_json::json!({
        "facetHits": hits,
        "exhaustiveFacetsCount": result.exhaustive_facet_values,
        "processingTimeMS": start.elapsed().as_millis() as u64
    }))
}

/// Search for facet values with optional filtering
#[utoipa::path(
    post,
    path = "/1/indexes/{indexName}/facets/{facetName}/query",
    tag = "search",
    params(
        ("indexName" = String, Path, description = "Index name"),
        ("facetName" = String, Path, description = "Facet field name")
    ),
    request_body(content = SearchFacetValuesRequest, description = "Facet search parameters"),
    responses(
        (status = 200, description = "Facet values matching query", body = SearchFacetValuesResponse),
        (status = 404, description = "Index or facet not found")
    ),
    security(
        ("api_key" = [])
    )
)]
pub async fn search_facet_values(
    State(state): State<Arc<AppState>>,
    Path((index_name, facet_name)): Path<(String, String)>,
    key: crate::auth::RequestKey,
    application: Option<axum::Extension<crate::auth::AuthenticatedAppId>>,
    configuration: Option<axum::Extension<crate::auth::RequiredApplicationConfiguration>>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, FlapjackError> {
    let start = Instant::now();
    let user_ip = crate::middleware::extract_client_ip_opt(&request).map(|ip| ip.to_string());
    let headers = request.headers().clone();
    // Preserve Bytes' configured body limit and its native rejection response.
    let body = match axum::body::Bytes::from_request(request, &state).await {
        Ok(body) => body,
        Err(rejection) => return Ok(rejection.into_response()),
    };
    let mut filter_request: crate::dto::SearchRequest = if body.is_empty() {
        Default::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|error| FlapjackError::InvalidQuery(error.to_string()))?
    };
    filter_request.apply_params_string();
    super::search::request::apply_key_restrictions(
        &mut filter_request,
        key.api_key.as_ref(),
        key.secured.as_ref(),
    )?;
    filter_request.forced_filter =
        super::restrictions::ReadRestrictions::parse(&headers)?.forced_filter;
    validate_facet_filters(&filter_request)?;
    let scope = (
        key,
        application.map(|axum::Extension(id)| id.0),
        configuration.map(|axum::Extension(value)| value),
        user_ip,
    );
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        facet_worker_tests::hold_search(&format!("dispatch:{index_name}"));
        search_facet_values_sync(state, index_name, facet_name, headers, body, start, scope)
    })
    .await
    .map_err(|error| FlapjackError::Io(format!("facet search worker failed: {error}")))?
}

fn search_facet_values_sync(
    state: Arc<AppState>,
    index_name: String,
    facet_name: String,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
    start: Instant,
    (key, dictionary_application_id, required_configuration, user_ip): (
        crate::auth::RequestKey,
        Option<String>,
        Option<crate::auth::RequiredApplicationConfiguration>,
        Option<String>,
    ),
) -> Result<axum::response::Response, FlapjackError> {
    let restrictions = super::restrictions::ReadRestrictions::parse(&headers)?;

    let body_str = String::from_utf8_lossy(&body);

    let req: SearchFacetValuesRequest = if body_str.is_empty() || body_str == "{}" {
        SearchFacetValuesRequest {
            facet_query: String::new(),
            filters: None,
            max_facet_hits: 10,
            sort_facet_values_by: None,
        }
    } else {
        let body_json: serde_json::Value = serde_json::from_str(&body_str)
            .map_err(|e| FlapjackError::InvalidQuery(format!("Invalid JSON: {}", e)))?;

        let mut req = SearchFacetValuesRequest {
            facet_query: body_json
                .get("facetQuery")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            filters: body_json
                .get("filters")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            max_facet_hits: body_json
                .get("maxFacetHits")
                .and_then(|v| v.as_u64())
                .unwrap_or(10) as usize,
            sort_facet_values_by: body_json
                .get("sortFacetValuesBy")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
        };

        if let Some(params_val) = body_json.get("params") {
            if let Some(params_str) = params_val.as_str() {
                apply_facet_params(&mut req, params_str);
            } else {
                return Err(FlapjackError::InvalidQuery(
                    "params must be a string".to_string(),
                ));
            }
        }

        req
    };

    req.validate()?;
    flapjack::index::manager::validate_index_name(&index_name)?;

    let settings = facet_settings(&state, &index_name)?.ok_or_else(|| {
        FlapjackError::InvalidQuery(
            format!("Cannot search in `{}` attribute, you need to add `searchable({})` to attributesForFaceting.", facet_name, facet_name)
        )
    })?;

    if !settings.facet_search_allowed(&facet_name) {
        return Err(FlapjackError::InvalidQuery(
            format!("Cannot search in `{}` attribute, you need to add `searchable({})` to attributesForFaceting.", facet_name, facet_name)
        ));
    }

    let mut search_request: crate::dto::SearchRequest = if body.is_empty() {
        Default::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| FlapjackError::InvalidQuery(e.to_string()))?
    };
    search_request.apply_params_string();
    super::search::request::apply_key_restrictions(
        &mut search_request,
        key.api_key.as_ref(),
        key.secured.as_ref(),
    )?;
    search_request.user_ip = user_ip;
    search_request.validate()?;
    search_request.dictionary_snapshot = super::search::capture_required_configuration(
        &state,
        dictionary_application_id.as_deref(),
        required_configuration,
    )?;
    search_request.forced_filter = restrictions.forced_filter.clone();

    if restrictions.forced_filter.is_some() {
        super::search::single_execution::reject_forced_non_keyword(
            &state,
            &index_name,
            &search_request,
        )?;
    }
    let facet_query = search_request
        .facet_query
        .as_deref()
        .unwrap_or(&req.facet_query);
    let max_facet_hits = search_request.max_facet_hits.unwrap_or(req.max_facet_hits);
    let sort_facet_values_by = search_request
        .sort_facet_values_by
        .as_deref()
        .or(req.sort_facet_values_by.as_deref());
    let facet_request = FacetRequest {
        field: facet_name.clone(),
        path: format!("/{}", facet_name),
        value_query: (!facet_query.is_empty()).then(|| facet_query.to_owned()),
    };

    #[cfg(test)]
    facet_worker_tests::hold_search(&index_name);
    let result = super::search::execute_facet_search(
        &state,
        &index_name,
        &search_request,
        facet_request,
        &settings,
        dictionary_application_id.as_deref(),
    )?;

    let facet_counts = result.facets.get(&facet_name);

    let query_lower = facet_query.to_lowercase();
    let empty_vec = Vec::new();
    let counts = facet_counts.unwrap_or(&empty_vec);

    let mut matching: Vec<_> = counts
        .iter()
        .filter(|fc| {
            if query_lower.is_empty() {
                return true;
            }
            let leaf_value = fc.path.rsplit(" > ").next().unwrap_or(&fc.path);
            leaf_value.to_lowercase().contains(&query_lower)
        })
        .collect();

    let sort_alpha = use_alpha_facet_sort(
        sort_facet_values_by,
        settings.sort_facet_values_by.as_deref(),
    );
    sort_facet_counts(&mut matching, sort_alpha);

    let highlighter = super::search::build_highlighter(&search_request, Some(&settings));
    let hits: Vec<FacetHit> = matching
        .into_iter()
        .take(max_facet_hits)
        .map(|fc| {
            let value = fc.path.clone();
            let highlighted = if facet_query.is_empty() {
                value.clone()
            } else {
                highlight_facet_match(&value, facet_query, &highlighter)
            };

            FacetHit {
                value,
                highlighted,
                count: fc.count,
            }
        })
        .collect();

    Ok(restrictions.acknowledge(
        Json(SearchFacetValuesResponse {
            facet_hits: hits,
            exhaustive_facets_count: result.exhaustive_facet_values,
            processing_time_ms: start.elapsed().as_millis() as u64,
        }),
        false,
        true,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── highlight_facet_match ──

    #[test]
    fn highlight_exact_match() {
        assert_eq!(
            highlight_facet_match("Nike", "Nike", &Default::default()),
            "<em>Nike</em>"
        );
    }

    #[test]
    fn highlight_prefix_match() {
        assert_eq!(
            highlight_facet_match("Nike Air", "Nike", &Default::default()),
            "<em>Nike</em> Air"
        );
    }

    #[test]
    fn highlight_suffix_match() {
        assert_eq!(
            highlight_facet_match("Air Nike", "Nike", &Default::default()),
            "Air <em>Nike</em>"
        );
    }

    #[test]
    fn highlight_case_insensitive() {
        assert_eq!(
            highlight_facet_match("NIKE Shoes", "nike", &Default::default()),
            "<em>NIKE</em> Shoes"
        );
    }

    #[test]
    fn highlight_no_match() {
        assert_eq!(
            highlight_facet_match("Adidas", "Nike", &Default::default()),
            "Adidas"
        );
    }

    #[test]
    fn highlight_empty_query() {
        assert_eq!(
            highlight_facet_match("Nike", "", &Default::default()),
            "Nike"
        );
    }

    #[test]
    fn highlight_middle_match() {
        assert_eq!(
            highlight_facet_match("Air Nike Max", "Nike", &Default::default()),
            "Air <em>Nike</em> Max"
        );
    }

    /// Offsets found in the lowercase value must map back to the original
    /// value's characters: '\u{130}' lowercases from 2 bytes to 3, the Kelvin
    /// sign from 3 bytes to 1.
    #[test]
    fn highlight_maps_lowercase_offsets_back_to_original_characters() {
        assert_eq!(
            highlight_facet_match("\u{130}\u{e9}", "\u{e9}", &Default::default()),
            "\u{130}<em>\u{e9}</em>"
        );
        assert_eq!(
            highlight_facet_match("kx\u{e9}", "\u{212A}", &Default::default()),
            "<em>k</em>x\u{e9}"
        );
        assert_eq!(
            highlight_facet_match("\u{212A}elvin", "kel", &Default::default()),
            "<em>\u{212A}el</em>vin"
        );
    }

    // ── parse_facet_params ──

    #[test]
    fn parse_facet_params_basic() {
        let req = parse_facet_params("facetQuery=ni&maxFacetHits=5");
        assert_eq!(req.facet_query, "ni");
        assert_eq!(req.max_facet_hits, 5);
        assert!(req.filters.is_none());
    }

    #[test]
    fn parse_facet_params_with_filters() {
        let req = parse_facet_params("facetQuery=test&filters=brand%3ANike");
        assert_eq!(req.facet_query, "test");
        assert_eq!(req.filters, Some("brand:Nike".to_string()));
    }

    #[test]
    fn parse_facet_params_defaults() {
        let req = parse_facet_params("");
        assert_eq!(req.facet_query, "");
        assert_eq!(req.max_facet_hits, 10);
        assert!(req.filters.is_none());
    }

    #[test]
    fn parse_facet_params_invalid_max() {
        let req = parse_facet_params("maxFacetHits=abc");
        assert_eq!(req.max_facet_hits, 10); // falls back to default
    }

    #[test]
    fn parse_facet_params_empty_query() {
        let req = parse_facet_params("facetQuery=&maxFacetHits=10");
        assert_eq!(req.facet_query, "");
        assert_eq!(req.max_facet_hits, 10);
    }

    #[test]
    fn parse_facet_params_empty_string() {
        let req = parse_facet_params("");
        assert_eq!(req.facet_query, "");
        assert_eq!(req.max_facet_hits, 10);
        assert!(req.filters.is_none());
    }

    #[test]
    fn parse_facet_params_sort_facet_values_by() {
        let req = parse_facet_params("facetQuery=ni&sortFacetValuesBy=alpha");
        assert_eq!(req.facet_query, "ni");
        assert_eq!(req.sort_facet_values_by, Some("alpha".to_string()));
    }

    // ── Stage 4: sortFacetValuesBy helpers ──

    #[test]
    fn sort_mode_request_overrides_settings() {
        assert!(use_alpha_facet_sort(Some("alpha"), Some("count")));
        assert!(!use_alpha_facet_sort(Some("count"), Some("alpha")));
    }

    #[test]
    fn sort_mode_falls_back_to_settings_then_default() {
        assert!(use_alpha_facet_sort(None, Some("alpha")));
        assert!(!use_alpha_facet_sort(None, Some("count")));
        assert!(!use_alpha_facet_sort(None, None));
    }

    /// Verify that alphabetical facet sorting orders entries lexicographically by path, ignoring count.
    #[test]
    fn sort_facet_counts_alpha_orders_lexicographically() {
        let values = [
            flapjack::types::FacetCount {
                path: "zeta".to_string(),
                count: 100,
            },
            flapjack::types::FacetCount {
                path: "alpha".to_string(),
                count: 1,
            },
            flapjack::types::FacetCount {
                path: "beta".to_string(),
                count: 50,
            },
        ];
        let mut refs: Vec<_> = values.iter().collect();
        sort_facet_counts(&mut refs, true);
        let ordered: Vec<&str> = refs.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(ordered, vec!["alpha", "beta", "zeta"]);
    }

    /// Verify that count-based facet sorting orders entries by descending count with lexicographic tiebreak on equal counts.
    #[test]
    fn sort_facet_counts_count_orders_desc_then_alpha_tiebreak() {
        let values = [
            flapjack::types::FacetCount {
                path: "beta".to_string(),
                count: 5,
            },
            flapjack::types::FacetCount {
                path: "alpha".to_string(),
                count: 5,
            },
            flapjack::types::FacetCount {
                path: "gamma".to_string(),
                count: 8,
            },
        ];
        let mut refs: Vec<_> = values.iter().collect();
        sort_facet_counts(&mut refs, false);
        let ordered: Vec<(&str, u64)> = refs.iter().map(|f| (f.path.as_str(), f.count)).collect();
        assert_eq!(ordered, vec![("gamma", 8), ("alpha", 5), ("beta", 5)]);
    }
}

#[cfg(test)]
mod facet_worker_tests;

#[cfg(test)]
#[path = "facets/highlight_tags_http_tests.rs"]
mod highlight_tags_http_tests;
