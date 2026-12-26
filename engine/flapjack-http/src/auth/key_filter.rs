//! The filter an API key forces on every read made with it.
//!
//! A key's restrictions (the parent key's `queryParameters` and a secured
//! key's embedded parameters) are parsed on their own and ANDed with the
//! request's filters as a tree, never joined as text, so no request text can
//! change them. A restriction must never widen: any part that does not parse
//! refuses the key instead of being dropped.
use flapjack::error::FlapjackError;
use flapjack::query::algolia_filters::{
    facet_filters_to_ast, parse_facet_filter_string, parse_numeric_filter_string,
};
use flapjack::types::{FieldValue, Filter};

use super::{ApiKey, SecuredKeyRestrictions};

const FILTER_PARAMS: [&str; 4] = ["filters", "facetFilters", "numericFilters", "tagFilters"];

pub(crate) fn is_filter_param(name: &str) -> bool {
    FILTER_PARAMS.contains(&name)
}

/// Parses one filter-type key parameter. An empty value restricts nothing.
pub(crate) fn parse_filter_param(name: &str, value: &str) -> Result<Option<Filter>, String> {
    let refused = || format!("{name} cannot be enforced");
    let single_literal = matches!(name, "facetFilters" | "tagFilters")
        && !value.trim_start().starts_with('[')
        && !value.trim_start().starts_with('(')
        && !value.contains(',');
    let value = if single_literal { value } else { value.trim() };
    if value.trim().is_empty() {
        return Ok(None);
    }
    let leaf: fn(&str) -> Option<Filter> = match name {
        "filters" => {
            return crate::filter_parser::parse_filter(value)
                .map(Some)
                .map_err(|_| refused())
        }
        "facetFilters" => key_facet_filter,
        "numericFilters" => parse_numeric_filter_string,
        "tagFilters" => tag_filter,
        _ => return Err(refused()),
    };
    // Older clients send JSON (`["a",["b","c"]]`); the current JavaScript
    // client joins arrays with commas (`a,b`), and hand-written keys use the
    // legacy form where a parenthesized group is an OR (`a,(b,c)`).
    let groups: Vec<Vec<String>> = match serde_json::from_str::<serde_json::Value>(value) {
        Ok(serde_json::Value::Array(items)) => items
            .into_iter()
            .map(|item| match item {
                serde_json::Value::String(text) => Some(vec![text]),
                serde_json::Value::Array(alternatives) => alternatives
                    .into_iter()
                    .map(|alternative| alternative.as_str().map(str::to_string))
                    .collect(),
                _ => None,
            })
            .collect::<Option<_>>()
            .ok_or_else(refused)?,
        Ok(serde_json::Value::String(text)) => vec![vec![text]],
        _ => legacy_groups(value).ok_or_else(refused)?,
    };
    let and = groups
        .iter()
        .map(|alternatives| {
            let or = alternatives
                .iter()
                .map(|text| leaf(text).filter(|_| !text.trim().is_empty()))
                .collect::<Option<Vec<_>>>()?;
            (!or.is_empty()).then(|| one_or(or, Filter::Or))
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(refused)?;
    Ok((!and.is_empty()).then(|| one_or(and, Filter::And)))
}

/// Splits `a,(b,c)` into AND groups of OR alternatives; nested or unbalanced
/// parentheses are refused.
fn legacy_groups(value: &str) -> Option<Vec<Vec<String>>> {
    let mut groups = Vec::new();
    let mut rest = value;
    while !rest.is_empty() {
        if let Some(inner) = rest.strip_prefix('(') {
            let (group, after) = inner.split_once(')')?;
            if group.contains('(') {
                return None;
            }
            groups.push(group.split(',').map(str::to_string).collect());
            rest = after.strip_prefix(',').unwrap_or(after);
            if !after.is_empty() && !after.starts_with(',') {
                return None;
            }
        } else {
            let (item, after) = rest.split_once(',').unwrap_or((rest, ""));
            if item.contains(['(', ')']) {
                return None;
            }
            groups.push(vec![item.to_string()]);
            rest = after;
        }
    }
    Some(groups)
}

// A literal interpretation must not admit records the existing key denied.
// Ambiguous persisted atoms are refused rather than silently changing policy.
fn key_facet_filter(text: &str) -> Option<Filter> {
    let literal = facet_filters_to_ast(&serde_json::json!([text])).ok()??;
    (literal == parse_facet_filter_string(text.trim())?).then_some(literal)
}

fn tag_filter(tag: &str) -> Option<Filter> {
    if tag != tag.trim() {
        return None;
    }
    Some(Filter::Equals {
        field: "_tags".to_string(),
        value: FieldValue::Text(tag.to_string()),
    })
}

fn one_or(mut filters: Vec<Filter>, combine: fn(Vec<Filter>) -> Filter) -> Filter {
    if filters.len() == 1 {
        filters.remove(0)
    } else {
        combine(filters)
    }
}

/// Checks that `name=value` is a search parameter the engine applies (it
/// changes a default request) and returns the pair in the form it applies.
/// The current JavaScript client joins arrays with commas
/// (`attributesToRetrieve=title,price`), so a value that does not apply as
/// sent is retried as a JSON list.
pub(crate) fn forced_search_param(name: &str, value: &str) -> Result<(String, String), String> {
    let unchanged = format!("{:?}", crate::dto::SearchRequest::default());
    let applies = |value: &str| {
        let mut req = crate::dto::SearchRequest {
            params: Some(
                url::form_urlencoded::Serializer::new(String::new())
                    .append_pair(name, value)
                    .finish(),
            ),
            ..Default::default()
        };
        req.apply_params_string();
        format!("{req:?}") != unchanged
    };
    if applies(value) {
        return Ok((name.to_string(), value.to_string()));
    }
    let list: Vec<&str> = value.split(',').map(str::trim).collect();
    let list = serde_json::to_string(&list).map_err(|error| error.to_string())?;
    if applies(&list) {
        return Ok((name.to_string(), list));
    }
    Err(format!(
        "parameter {name} is not a search parameter this engine applies"
    ))
}

/// ANDs filters, or `None` when there are none.
pub(crate) fn and_all(filters: Vec<Filter>) -> Option<Filter> {
    (!filters.is_empty()).then(|| one_or(filters, Filter::And))
}

/// The filter every record read with this key must match: the parent key's
/// forced `queryParameters` filters AND the secured key's embedded filters.
/// Every read path ANDs it with whatever the request sends.
pub fn key_filter(
    api_key: Option<&ApiKey>,
    secured: Option<&SecuredKeyRestrictions>,
) -> Result<Option<Filter>, FlapjackError> {
    let mut parts = Vec::new();
    if let Some(key) = api_key {
        for (name, value) in url::form_urlencoded::parse(key.query_parameters.as_bytes()) {
            if is_filter_param(&name) {
                let parsed = parse_filter_param(&name, &value).map_err(|reason| {
                    FlapjackError::InvalidQuery(format!("API key queryParameters: {reason}"))
                })?;
                parts.extend(parsed);
            }
        }
    }
    parts.extend(secured.and_then(|restrictions| restrictions.filter.clone()));
    Ok(and_all(parts))
}

/// Parameters a key may force on the routes that read records without a
/// ranked search: browse, getObject and getObjects. Those routes apply only
/// the key's filter, `attributesToRetrieve` and `hitsPerPage`. The rest of
/// this list is allowed without being applied because none of it can narrow
/// which records a key may read there: query tuning and rule switches only
/// shape a ranked search, and these routes apply no rules (nor does Algolia).
/// Any other forced parameter (`query`, `similarQuery`, every geo parameter,
/// `restrictSearchableAttributes` and so on) refuses the key on those routes,
/// so nothing a key forces that could narrow its records is silently ignored. A parameter not listed here is refused
/// until someone decides it belongs here.
const RECORD_READ_FORCED_PARAMS: &[&str] = &[
    // Applied.
    "attributesToRetrieve",
    "hitsPerPage",
    // Highlight and snippet settings.
    "attributesToHighlight",
    "attributesToSnippet",
    "highlightPreTag",
    "highlightPostTag",
    "snippetEllipsisText",
    "restrictHighlightAndSnippetArrays",
    "replaceSynonymsInHighlight",
    // Analytics, personalization and response shape.
    "analytics",
    "analyticsTags",
    "clickAnalytics",
    "enableABTest",
    "userToken",
    "enablePersonalization",
    "personalizationImpact",
    "getRankingInfo",
    "responseFields",
    // Typo and language settings.
    "typoTolerance",
    "minWordSizefor1Typo",
    "minWordSizefor2Typos",
    "allowTyposOnNumericTokens",
    "disableTypoToleranceOnAttributes",
    "ignorePlurals",
    "removeStopWords",
    "queryLanguages",
    "naturalLanguages",
    "decompoundQuery",
    // Distinct, facet display and rule switches.
    "distinct",
    "facets",
    "maxValuesPerFacet",
    "sortFacetValuesBy",
    "maxFacetHits",
    "facetingAfterDistinct",
    "enableRules",
    "enableReRanking",
    "ruleContexts",
    // Query tuning: ranking and matching of a query these routes do not run.
    "optionalFilters",
    "sumOrFiltersScores",
    "optionalWords",
    "queryType",
    "advancedSyntax",
    "enableSynonyms",
    "synonyms",
    "exactOnSingleWordQuery",
    "alternativesAsExact",
    "minProximity",
    "relevancyStrictness",
    "removeWordsIfNoResults",
];

/// Whether the key carries a filter or a forced parameter: any parent
/// `queryParameters`, or a secured filter, forced parameter or hits cap.
/// Routes that apply none of these yet (recommend, chat) refuse such a key.
pub(crate) fn key_carries_restrictions(
    api_key: Option<&ApiKey>,
    secured: Option<&SecuredKeyRestrictions>,
) -> bool {
    api_key.is_some_and(|key| {
        url::form_urlencoded::parse(key.query_parameters.as_bytes())
            .next()
            .is_some()
    }) || secured.is_some_and(|restrictions| {
        restrictions.filter.is_some()
            || !restrictions.forced_params.is_empty()
            || restrictions.hits_per_page.is_some()
    })
}

/// A read handler's view of the request's key: the authenticated key and the
/// secured-key restrictions the auth middleware attached, if any.
#[derive(Default)]
pub struct RequestKey {
    pub api_key: Option<ApiKey>,
    pub secured: Option<SecuredKeyRestrictions>,
}

impl RequestKey {
    pub fn filter(&self) -> Result<Option<Filter>, FlapjackError> {
        key_filter(self.api_key.as_ref(), self.secured.as_ref())
    }

    /// For browse, getObject and getObjects: refuses a key forcing a parameter
    /// outside `RECORD_READ_FORCED_PARAMS`, then applies the key's forced
    /// parameters and filter to `req` exactly as on search.
    pub fn apply_to_record_read(
        &self,
        req: &mut crate::dto::SearchRequest,
    ) -> Result<(), FlapjackError> {
        let parent = self
            .api_key
            .as_ref()
            .map_or("", |key| key.query_parameters.as_str());
        let secured = self
            .secured
            .as_ref()
            .map_or("", |restrictions| restrictions.forced_params.as_str());
        for forced in [parent, secured] {
            for (name, _) in url::form_urlencoded::parse(forced.as_bytes()) {
                if !is_filter_param(&name) && !RECORD_READ_FORCED_PARAMS.contains(&name.as_ref()) {
                    tracing::warn!(
                        parameter = %name,
                        "key refused: it forces a parameter this route does not apply"
                    );
                    return Err(super::invalid_api_credentials_flapjack_error());
                }
            }
        }
        crate::handlers::search::request::apply_key_restrictions(
            req,
            self.api_key.as_ref(),
            self.secured.as_ref(),
        )
    }

    /// For routes that name indexes in the body, which the middleware cannot see.
    pub fn carries_restrictions(&self) -> bool {
        key_carries_restrictions(self.api_key.as_ref(), self.secured.as_ref())
    }

    pub fn has_index_restrictions(&self) -> bool {
        super::index_scope_is_restricted(self.api_key.as_ref(), self.secured.as_ref())
    }

    pub fn allows_index(&self, index_name: &str) -> bool {
        self.api_key
            .as_ref()
            .is_none_or(|key| super::key_allows_index(key, self.secured.as_ref(), index_name))
    }

    /// Check every explicit logical target before any effect or cached reply.
    pub fn require_indexes<'a>(
        &self,
        indexes: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), FlapjackError> {
        if indexes.into_iter().all(|name| self.allows_index(name)) {
            Ok(())
        } else {
            Err(super::invalid_api_credentials_flapjack_error())
        }
    }
}

#[axum::async_trait]
impl<S: Send + Sync> axum::extract::FromRequestParts<S> for RequestKey {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self {
            api_key: parts.extensions.get::<ApiKey>().cloned(),
            secured: parts.extensions.get::<SecuredKeyRestrictions>().cloned(),
        })
    }
}
