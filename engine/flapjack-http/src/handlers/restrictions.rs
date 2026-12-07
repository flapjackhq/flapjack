//! Request-local restrictions forwarded by a trusted caller. Any caller may narrow a read.
use axum::{
    http::{HeaderMap, HeaderValue},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use flapjack::{error::FlapjackError, index::settings::IndexSettings, types::Filter};
use serde_json::Value;
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct ReadRestrictions {
    pub hide: bool,
    pub forced_filter: Option<Filter>,
}

impl ReadRestrictions {
    pub fn parse(headers: &HeaderMap) -> Result<Self, FlapjackError> {
        fn one<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, FlapjackError> {
            let mut values = headers.get_all(name).iter();
            let value = values.next();
            if values.next().is_some() {
                return Err(FlapjackError::InvalidQuery(format!(
                    "Repeated {name} header"
                )));
            }
            value
                .map(|v| {
                    v.to_str()
                        .map_err(|_| FlapjackError::InvalidQuery(format!("Invalid {name} header")))
                })
                .transpose()
        }
        let hide = match one(headers, "x-flapjack-hide-unretrievable")? {
            None => false,
            Some("true") => true,
            Some(_) => {
                return Err(FlapjackError::InvalidQuery(
                    "X-Flapjack-Hide-Unretrievable must be true".into(),
                ))
            }
        };
        let forced_filter = one(headers, "x-flapjack-forced-filters")?
            .map(|text| {
                let invalid = || FlapjackError::InvalidQuery(
                    "X-Flapjack-Forced-Filters must encode a nonempty JSON array of filter strings".into()
                );
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(text).map_err(|_| invalid())?;
                let strings: Vec<String> = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
                if strings.is_empty() { return Err(invalid()); }
                let filters = strings.iter().map(|text| {
                    crate::filter_parser::parse_filter(text)
                        .map_err(|e| FlapjackError::InvalidQuery(format!("Invalid forced filter: {e}")))
                }).collect::<Result<Vec<_>, _>>()?;
                Ok(Filter::And(filters))
            }).transpose()?;
        Ok(Self {
            hide,
            forced_filter,
        })
    }

    /// Callers choose capabilities at entry, independent of results or operands.
    pub fn acknowledge(&self, value: impl IntoResponse, hide: bool, forced: bool) -> Response {
        let names = match (hide && self.hide, forced && self.forced_filter.is_some()) {
            (true, true) => Some("hide-unretrievable,forced-filters"),
            (true, false) => Some("hide-unretrievable"),
            (false, true) => Some("forced-filters"),
            _ => None,
        };
        let mut response = value.into_response();
        if let Some(names) = names {
            response.headers_mut().insert(
                "x-flapjack-restrictions-applied",
                HeaderValue::from_static(names),
            );
        }
        response
    }
}

/// Combine policies from the requested index and its linked primary.
/// Keep the requested query settings; only hidden attributes are additive.
pub(crate) fn settings_for_read(
    state: &crate::handlers::AppState,
    requested: &str,
) -> Result<Option<Arc<IndexSettings>>, FlapjackError> {
    let named = state.manager.try_get_settings(requested)?;
    // A standard replica keeps its own records, but the trusted hide policy
    // still includes its primary, just as it does for a virtual or HA view.
    let owner = named
        .as_ref()
        .and_then(|settings| settings.primary.as_deref())
        .unwrap_or(requested);
    if owner == requested {
        return Ok(named);
    }
    let source = state
        .manager
        .try_get_settings(owner)
        .map_err(|error| FlapjackError::Config(format!("Cannot read primary settings: {error}")))?;
    Ok(union_hidden_settings(named, source.as_deref()))
}

/// A single-index experiment may select another index before execution.
/// Its query settings still win, while the originally named policy also applies.
pub(crate) fn settings_for_search_read(
    state: &crate::handlers::AppState,
    requested: &str,
    effective: &str,
) -> Result<Option<Arc<IndexSettings>>, FlapjackError> {
    let settings = settings_for_read(state, effective)?;
    if requested == effective {
        return Ok(settings);
    }
    let named = settings_for_read(state, requested)?;
    Ok(union_hidden_settings(settings, named.as_deref()))
}

/// Policy reads share the cold-load mutex. Wait on the blocking pool rather
/// than parking an async worker while another request loads or deletes an index.
pub(crate) async fn settings_for_search_read_async(
    state: &Arc<crate::handlers::AppState>,
    requested: &str,
    effective: &str,
) -> Result<Option<Arc<IndexSettings>>, FlapjackError> {
    let state = Arc::clone(state);
    let requested = requested.to_owned();
    let effective = effective.to_owned();
    tokio::task::spawn_blocking(move || settings_for_search_read(&state, &requested, &effective))
        .await
        .map_err(|error| FlapjackError::Io(format!("policy read worker failed: {error}")))?
}

pub(crate) async fn settings_for_read_async(
    state: &Arc<crate::handlers::AppState>,
    requested: &str,
) -> Result<Option<Arc<IndexSettings>>, FlapjackError> {
    settings_for_search_read_async(state, requested, requested).await
}

fn union_hidden_settings(
    base: Option<Arc<IndexSettings>>,
    policy: Option<&IndexSettings>,
) -> Option<Arc<IndexSettings>> {
    let Some(attributes) = policy
        .and_then(|settings| settings.unretrievable_attributes.as_ref())
        .filter(|attributes| !attributes.is_empty())
    else {
        return base;
    };
    let mut combined = base.as_deref().cloned().unwrap_or_default();
    let hidden = combined
        .unretrievable_attributes
        .get_or_insert_with(Vec::new);
    hidden.extend(attributes.iter().cloned());
    hidden.sort_unstable();
    hidden.dedup();
    Some(Arc::new(combined))
}

/// Whether an `attributesToRetrieve` list returns `attribute`, in Algolia's
/// form: with `*` in the list, every attribute except those named `-attr`;
/// without `*`, only the attributes named (a `-attr` entry then names nothing).
/// Every place a retrieve list is applied, from a request or a key, uses this.
pub(crate) fn retrieves(list: &[String], attribute: &str) -> bool {
    if list.iter().any(|entry| entry == "*") {
        !list
            .iter()
            .any(|entry| entry.strip_prefix('-') == Some(attribute))
    } else {
        list.iter().any(|entry| entry == attribute)
    }
}

pub(crate) fn and_forced(filter: Option<Filter>, forced: Option<&Filter>) -> Option<Filter> {
    match (filter, forced) {
        (Some(filter), Some(forced)) => Some(Filter::And(vec![filter, forced.clone()])),
        (None, Some(forced)) => Some(forced.clone()),
        (filter, None) => filter,
    }
}

/// Remove both a literal dotted key and its nested representation, including arrays.
fn remove_path(value: &mut Value, path: &str) {
    match value {
        Value::Object(map) => {
            map.retain(|key, _| {
                key != path
                    && !key
                        .strip_prefix(path)
                        .is_some_and(|tail| tail.starts_with('.'))
            });
            for (key, child) in map.iter_mut() {
                if let Some(rest) = path
                    .strip_prefix(key.as_str())
                    .and_then(|tail| tail.strip_prefix('.'))
                {
                    remove_path(child, rest);
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                remove_path(value, path);
            }
        }
        _ => {}
    }
}

pub(crate) fn hide_record(value: &mut Value, settings: &IndexSettings) {
    for path in settings.unretrievable_attributes.iter().flatten() {
        if path == "_geoloc" || path.starts_with("_geoloc.") {
            if let Some(Value::Object(info)) = value.get_mut("_rankingInfo") {
                info.remove("matchedGeoLocation");
            }
        }
        remove_path(value, path);
        for metadata in ["_highlightResult", "_snippetResult"] {
            if let Some(result) = value.get_mut(metadata) {
                remove_path(result, path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn key_header_nested_paths_cover_parents_and_dotted_representations() {
        let mut hit = json!({
            "objectID":"a", "profile":{"email":"private"}, "profile.email":"private",
            "children":[{"email":"private","label":"public"}],
            "attrs.deep":{"secret":"private","public":"retained"},
            "_highlightResult":{"profile.email":{"value":"private"},"title":{"value":"public"}},
            "_snippetResult":{"profile.email":{"value":"private"}},
            "_rankingInfo":{"profile.email":"retained"}
        });
        hide_record(
            &mut hit,
            &IndexSettings {
                unretrievable_attributes: Some(vec![
                    "profile".into(),
                    "children.email".into(),
                    "attrs.deep.secret".into(),
                ]),
                ..Default::default()
            },
        );
        assert_eq!(
            hit,
            json!({
                "objectID":"a", "children":[{"label":"public"}],
                "attrs.deep":{"public":"retained"},
                "_highlightResult":{"title":{"value":"public"}}, "_snippetResult":{},
                "_rankingInfo":{"profile.email":"retained"}
            })
        );
    }
}
