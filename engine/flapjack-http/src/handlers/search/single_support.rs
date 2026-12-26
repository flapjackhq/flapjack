//! Stub summary for single_support.rs.
use crate::dto::SearchRequest;
use flapjack::error::{FlapjackError, Result};
use flapjack::index::settings::IndexSettings;
use flapjack::index::DEFAULT_RELEVANCY_STRICTNESS;
use flapjack::query::algolia_filters::OptionalFilterGroups;
use flapjack::types::{FacetRequest, Sort, SortOrder};

use super::personalization::PERSONALIZATION_RERANK_BUFFER;

#[cfg(test)]
use super::hybrid::HybridSearchInputs;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SearchWindow {
    pub(super) hits_per_page: usize,
    pub(super) limit: usize,
    pub(super) offset: usize,
    pub(super) should_window_for_personalization: bool,
}

/// Parses sort specifications (`field:asc`/`field:desc`) from the search request.
pub(super) fn resolve_search_sort(req: &SearchRequest) -> Result<Option<Sort>> {
    let Some(sort_specs) = &req.sort else {
        return Ok(None);
    };
    let mut fields = sort_specs
        .iter()
        .map(|spec| {
            let invalid = || {
                FlapjackError::InvalidQuery(format!(
                    "Invalid sort specification: {spec}. Expected field:asc or field:desc"
                ))
            };
            let (field, direction) = spec.rsplit_once(':').ok_or_else(invalid)?;
            if field.is_empty() {
                return Err(invalid());
            }
            let order = match direction {
                "asc" => SortOrder::Asc,
                "desc" => SortOrder::Desc,
                _ => return Err(invalid()),
            };
            Ok((field.to_string(), order))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(match fields.len() {
        0 => None,
        1 => {
            let (field, order) = fields.pop().unwrap();
            Some(Sort::ByField { field, order })
        }
        _ => Some(Sort::ByFields { fields }),
    })
}

/// Keep the original selector until core search pins its reader and settings.
pub(super) fn build_facet_requests(
    req: &SearchRequest,
    _loaded_settings: Option<&IndexSettings>,
) -> Option<Vec<FacetRequest>> {
    let requests = req
        .facets
        .as_ref()?
        .iter()
        .map(|field| FacetRequest {
            field: field.clone(),
            path: format!("/{field}"),
            value_query: None,
        })
        .collect::<Vec<_>>();
    (!requests.is_empty()).then_some(requests)
}

/// Resolves the distinct deduplication count from the request or index settings.
/// A request's `true` means 1 whatever the index sets (Algolia: "true | 1").
pub(super) fn resolve_distinct_count(
    req: &SearchRequest,
    loaded_settings: Option<&IndexSettings>,
) -> Option<u32> {
    match &req.distinct {
        Some(serde_json::Value::Bool(true)) => Some(1),
        Some(serde_json::Value::Bool(false)) => Some(0),
        Some(serde_json::Value::Number(number)) => number.as_u64().map(|value| value as u32),
        _ => loaded_settings
            .and_then(|settings| settings.distinct.as_ref())
            .map(|distinct| distinct.as_count()),
    }
}

pub(super) fn resolve_effective_relevancy_strictness(
    req: &SearchRequest,
    settings_override: Option<&IndexSettings>,
) -> u32 {
    req.relevancy_strictness
        .or_else(|| settings_override.and_then(|settings| settings.relevancy_strictness))
        .unwrap_or(DEFAULT_RELEVANCY_STRICTNESS)
}

/// Computes the internal search window size accounting for pagination, geo, and personalization.
pub(super) fn resolve_search_window(
    req: &SearchRequest,
    should_window_for_personalization: bool,
    has_geo_filter: bool,
    has_optional_filters: bool,
) -> SearchWindow {
    let hits_per_page = req.effective_hits_per_page();
    let (mut limit, mut offset) = if should_window_for_personalization {
        let limit = req
            .pagination_offset()
            .saturating_add(hits_per_page)
            .saturating_add(PERSONALIZATION_RERANK_BUFFER);
        (limit.max(hits_per_page), 0)
    } else {
        (hits_per_page, req.pagination_offset())
    };

    if has_optional_filters && offset > 0 && !has_geo_filter {
        limit = limit.saturating_add(offset);
        offset = 0;
    }

    SearchWindow {
        hits_per_page,
        limit,
        offset,
        should_window_for_personalization,
    }
}

pub(super) fn resolve_typo_tolerance(req: &SearchRequest) -> Option<bool> {
    match &req.typo_tolerance {
        Some(serde_json::Value::Bool(false)) => Some(false),
        Some(serde_json::Value::String(value)) if value == "false" => Some(false),
        _ => None,
    }
}

pub(super) fn resolve_optional_filter_groups(
    req: &SearchRequest,
) -> Result<Option<OptionalFilterGroups>> {
    Ok(req
        .optional_filters
        .as_ref()
        .map(crate::dto::parse_optional_filters_grouped)
        .transpose()?
        .filter(|groups| !groups.is_empty()))
}

pub(super) fn apply_similar_query_override(req: &mut SearchRequest) -> bool {
    let Some(similar_query) = req.similar_query.take() else {
        return false;
    };

    req.query = similar_query;
    req.query_type_prefix = Some("prefixNone".to_string());
    req.remove_stop_words = Some(flapjack::query::stopwords::RemoveStopWordsValue::All);
    true
}

pub(super) fn normalize_query_languages(req: &mut SearchRequest) {
    if req.query_languages.is_none() {
        req.query_languages = req.natural_languages.take();
    }
}

#[test]
fn hybrid_search_inputs_reports_inactive_without_query_vector() {
    let query_vector = None;
    let hybrid_params = None;
    let inputs = HybridSearchInputs {
        query_vector: &query_vector,
        hybrid_params: &hybrid_params,
    };

    assert!(!inputs.is_hybrid_active());
}
/// TODO: Document resolve_search_sort_parses_asc_and_desc_suffixes.
#[test]
fn resolve_search_sort_parses_asc_and_desc_suffixes() {
    let req = SearchRequest {
        sort: Some(vec!["price:asc".to_string()]),
        ..Default::default()
    };
    assert!(matches!(
        resolve_search_sort(&req).unwrap(),
        Some(Sort::ByField {
            field,
            order: SortOrder::Asc,
        }) if field == "price"
    ));

    let req = SearchRequest {
        sort: Some(vec!["price:desc".to_string()]),
        ..Default::default()
    };
    assert!(matches!(
        resolve_search_sort(&req).unwrap(),
        Some(Sort::ByField {
            field,
            order: SortOrder::Desc,
        }) if field == "price"
    ));
}

#[test]
fn resolve_search_window_resets_offset_for_optional_filters() {
    let req = SearchRequest {
        hits_per_page: Some(20),
        page: 3,
        ..Default::default()
    };

    let window = resolve_search_window(&req, false, false, true);

    assert_eq!(window.limit, 80);
    assert_eq!(window.offset, 0);
}

#[test]
fn apply_similar_query_override_updates_query_defaults() {
    let mut req = SearchRequest {
        query: "ignored".to_string(),
        similar_query: Some("replacement".to_string()),
        ..Default::default()
    };

    assert!(apply_similar_query_override(&mut req));
    assert_eq!(req.query, "replacement");
    assert_eq!(req.query_type_prefix.as_deref(), Some("prefixNone"));
    assert_eq!(
        req.remove_stop_words,
        Some(flapjack::query::stopwords::RemoveStopWordsValue::All)
    );
}

#[tokio::test]
async fn wildcard_facets_resolve_with_the_reader_settings_snapshot() {
    use flapjack::index::SearchOptions;
    use flapjack::types::Document;
    use serde_json::json;
    let temp = tempfile::TempDir::new().unwrap();
    let manager = flapjack::IndexManager::new(temp.path());
    manager.create_tenant("snapshot").unwrap();
    let old = IndexSettings {
        attributes_for_faceting: vec!["old".into()],
        ..Default::default()
    };
    old.save(temp.path().join("snapshot/settings.json"))
        .unwrap();
    manager.invalidate_settings_cache("snapshot");
    let doc = Document::from_json(&json!({"objectID":"kept","old":"all","group":"new"})).unwrap();
    manager
        .add_documents_sync("snapshot", vec![doc.clone()])
        .await
        .unwrap();
    let request = SearchRequest {
        facets: Some(vec!["*".into()]),
        ..Default::default()
    };
    // Pause a real request between HTTP parameter preparation and core execution.
    let prepared = build_facet_requests(&request, Some(&old));
    let new = IndexSettings {
        attributes_for_faceting: vec!["group".into()],
        ..old
    };
    let rebuild = manager.rebuild_facets("snapshot", new).unwrap();
    manager.wait_for_facet_rebuild(&rebuild.id).await.unwrap();
    manager
        .add_documents_sync("snapshot", vec![doc])
        .await
        .unwrap();
    let result = manager
        .search_with_options(
            "snapshot",
            "",
            &SearchOptions {
                facets: prepared.as_deref(),
                limit: 0,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(result.total, 1);
    let facets = result.facets;
    assert_eq!(facets.len(), 1);
    let group = facets
        .get("group")
        .expect("wildcard must expand from the executed settings snapshot");
    assert_eq!(group.len(), 1);
    assert_eq!(group[0].path, "new");
    assert_eq!(group[0].count, 1);
}
