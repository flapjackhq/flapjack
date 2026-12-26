//! HTTP composition of the core-owned Algolia filter parsers.
use flapjack::error::FlapjackError;
use flapjack::query::algolia_filters::{
    facet_filters_to_ast, numeric_filters_to_ast, tag_filters_to_ast,
};
use flapjack::types::Filter;

impl super::SearchRequest {
    /// Merge `filters`, `facet_filters`, `numeric_filters`, and `tag_filters` into a single `Filter` AST.
    ///
    /// Each source is parsed once; results are AND-ed together. Malformed
    /// parameters return `InvalidQuery`. Empty defaults return `Ok(None)`.
    pub fn build_combined_filter(&self) -> Result<Option<Filter>, FlapjackError> {
        let mut parts: Vec<Filter> = self.key_filter.iter().cloned().collect();

        if let Some(filter_str) = self.filters.as_ref().filter(|text| !text.trim().is_empty()) {
            let parsed = crate::filter_parser::parse_filter(filter_str).map_err(|error| {
                FlapjackError::InvalidQuery(format!("Filter parse error: {error}"))
            })?;
            parts.push(parsed);
        }

        if let Some(ref ff) = self.facet_filters {
            if let Some(filter) = facet_filters_to_ast(ff)? {
                parts.push(filter);
            }
        }

        if let Some(ref nf) = self.numeric_filters {
            if let Some(filter) = numeric_filters_to_ast(nf)? {
                parts.push(filter);
            }
        }

        if let Some(ref tf) = self.tag_filters {
            if let Some(filter) = tag_filters_to_ast(tf)? {
                parts.push(filter);
            }
        }

        match parts.len() {
            0 => Ok(None),
            1 => Ok(Some(parts.remove(0))),
            _ => Ok(Some(Filter::And(parts))),
        }
    }
}

impl super::SearchRequest {
    pub(crate) fn validate_exact_geo(&self) -> Result<(), FlapjackError> {
        for (name, present) in [
            ("aroundLatLng", self.around_lat_lng.is_some()),
            ("aroundRadius", self.around_radius.is_some()),
            ("insideBoundingBox", self.inside_bounding_box.is_some()),
            ("insidePolygon", self.inside_polygon.is_some()),
        ] {
            if present {
                return Err(exact_error(name));
            }
        }
        Ok(())
    }

    /// Durable delete text is refused as a whole by readers without typed bounds.
    pub(crate) fn build_exact_filter(&self) -> Result<Option<(Filter, String)>, FlapjackError> {
        self.build_record_filter(true)
    }

    /// Cursors keep ordinary caller SQL, including its original numeric tokens.
    pub(crate) fn build_browse_filter(&self) -> Result<Option<(Filter, String)>, FlapjackError> {
        self.build_record_filter(false)
    }

    // Key restrictions stay separate and are never echoed.
    fn build_record_filter(
        &self,
        durable: bool,
    ) -> Result<Option<(Filter, String)>, FlapjackError> {
        self.validate_exact_geo()?;
        let mut parts = Vec::new();
        if let Some(text) = self.filters.as_ref().filter(|text| !text.trim().is_empty()) {
            let filter =
                crate::filter_parser::parse_filter(text).map_err(|_| exact_error("filters"))?;
            parts.push((filter, text.clone()));
        }
        for (name, value, parse) in [
            (
                "facetFilters",
                self.facet_filters.as_ref(),
                facet_filters_to_ast
                    as fn(&serde_json::Value) -> Result<Option<Filter>, FlapjackError>,
            ),
            (
                "numericFilters",
                self.numeric_filters.as_ref(),
                numeric_filters_to_ast,
            ),
            ("tagFilters", self.tag_filters.as_ref(), tag_filters_to_ast),
        ] {
            if let Some(filter) = value.map(parse).transpose()?.flatten() {
                let text = filter_expression(&filter, durable).ok_or_else(|| exact_error(name))?;
                if crate::filter_parser::parse_filter(&text).ok().as_ref() != Some(&filter) {
                    return Err(exact_error(name));
                }
                parts.push((filter, text));
            }
        }
        if parts.is_empty() {
            return Ok(None);
        }
        if parts.len() == 1 {
            let (filter, original) = parts.pop().unwrap();
            let text = persisted_expression(&filter, original, durable)?;
            if crate::filter_parser::parse_filter(&text).ok().as_ref() != Some(&filter) {
                return Err(exact_error("filters"));
            }
            return Ok(Some((filter, text)));
        }
        let (filters, texts): (Vec<_>, Vec<_>) = parts.into_iter().unzip();
        let filter = Filter::And(filters);
        let text = texts
            .into_iter()
            .map(|s| format!("({s})"))
            .collect::<Vec<_>>()
            .join(" AND ");
        if crate::filter_parser::parse_filter(&text).ok().as_ref() != Some(&filter) {
            return Err(exact_error("filters"));
        }
        let text = persisted_expression(&filter, text, durable)?;
        if crate::filter_parser::parse_filter(&text).ok().as_ref() != Some(&filter) {
            return Err(exact_error("filters"));
        }
        Ok(Some((filter, text)))
    }
}

pub(crate) fn exact_error(name: &str) -> FlapjackError {
    FlapjackError::InvalidQuery(format!(
        "{name} cannot be applied safely to this exact operation"
    ))
}

// Only numeric predicates need the new replay spelling. Ordinary SQL text
// remains byte-for-byte stable in browse's echoed params and cursor context.
fn persisted_expression(
    filter: &Filter,
    original: String,
    durable: bool,
) -> Result<String, FlapjackError> {
    fn has_numeric(filter: &Filter) -> bool {
        match filter {
            Filter::Equals {
                value: flapjack::types::FieldValue::Text(_),
                ..
            } => false,
            Filter::Not(inner) => has_numeric(inner),
            Filter::And(values) | Filter::Or(values) => values.iter().any(has_numeric),
            _ => true,
        }
    }
    if durable && has_numeric(filter) {
        filter_expression(filter, true).ok_or_else(|| exact_error("filters"))
    } else {
        Ok(original)
    }
}

// Only durable deletes use internal atoms. Cursors use the public grammar;
// neither spelling can escape a double quote in the existing text grammar.
fn filter_expression(filter: &Filter, durable: bool) -> Option<String> {
    use flapjack::types::FieldValue;
    let numeric = |v: &FieldValue| match v {
        FieldValue::Integer(n) => Some(n.to_string()),
        FieldValue::Float(n) if n.is_finite() => Some(format!("{n:?}")),
        _ => None,
    };
    match filter {
        Filter::Equals {
            field,
            value: FieldValue::Text(value),
        } if !value.contains('"') => Some(format!("{field}:\"{value}\"")),
        Filter::Equals { field, value } => {
            Some(comparison_expression(field, "=", &numeric(value)?, durable))
        }
        Filter::NotEquals { field, value } => Some(comparison_expression(
            field,
            "!=",
            &numeric(value)?,
            durable,
        )),
        Filter::GreaterThan { field, value } => {
            Some(comparison_expression(field, ">", &numeric(value)?, durable))
        }
        Filter::GreaterThanOrEqual { field, value } => Some(comparison_expression(
            field,
            ">=",
            &numeric(value)?,
            durable,
        )),
        Filter::LessThan { field, value } => {
            Some(comparison_expression(field, "<", &numeric(value)?, durable))
        }
        Filter::LessThanOrEqual { field, value } => Some(comparison_expression(
            field,
            "<=",
            &numeric(value)?,
            durable,
        )),
        Filter::NumericInterval { field, min, max } if min.is_finite() && max.is_finite() => {
            Some(if durable {
                format!("NUMERIC_INTERVAL({field},{min},{max})")
            } else {
                format!("{field}:{min} TO {max}")
            })
        }
        Filter::UnsignedComparison {
            field,
            operator,
            value,
        } => Some(comparison_expression(
            field,
            operator.as_str(),
            &value.to_string(),
            durable,
        )),
        Filter::DecimalComparison {
            field,
            operator,
            value,
        } => Some(comparison_expression(
            field,
            operator.as_str(),
            &value.to_string(),
            durable,
        )),
        Filter::Range { field, min, max } if min.is_finite() && max.is_finite() => {
            Some(format!("{field}:{min:?} TO {max:?}"))
        }
        Filter::Not(inner) => Some(format!("NOT ({})", filter_expression(inner, durable)?)),
        Filter::And(values) | Filter::Or(values) => {
            let join = if matches!(filter, Filter::And(_)) {
                " AND "
            } else {
                " OR "
            };
            Some(
                values
                    .iter()
                    .map(|v| filter_expression(v, durable).map(|s| format!("({s})")))
                    .collect::<Option<Vec<_>>>()?
                    .join(join),
            )
        }
        _ => None,
    }
}

fn comparison_expression(field: &str, op: &str, value: &str, durable: bool) -> String {
    if durable {
        format!("NUMERIC_COMPARE({field},{op},{value})")
    } else {
        format!("{field}{op}{value}")
    }
}

#[cfg(test)]
mod precision_text_tests {
    use serde_json::json;

    #[test]
    fn exact_text_filters_keep_the_original_browse_context() {
        for text in [
            "category:dairy",
            "(category:dairy OR category:bread) AND NOT brand:other",
            "category:  dairy",
            "category:\"dairy products\"",
        ] {
            let request: super::super::SearchRequest =
                serde_json::from_value(json!({"filters":text})).unwrap();
            let (filter, persisted) = request.build_exact_filter().unwrap().unwrap();
            assert_eq!(persisted, text);
            assert_eq!(
                crate::filter_parser::parse_filter(&persisted).unwrap(),
                filter
            );
        }
    }

    #[test]
    fn decimal_tokens_survive_durable_text_and_public_cursor_text() {
        for token in [
            "9007199254740993.0",
            "9007199254740993e0",
            "4503599627370495.9",
            "-4503599627370495.5",
            "0.1e1",
            "1e-400",
            "1e300",
            "18446744073709551615.0",
            "1e999999999",
        ] {
            for (text, expected) in [
                (
                    format!("n>{token}"),
                    format!("NUMERIC_COMPARE(n,>,{token})"),
                ),
                (
                    format!("n:{token} TO {token}"),
                    format!("NUMERIC_INTERVAL(n,{token},{token})"),
                ),
            ] {
                for body in [json!({"filters":text}), json!({"numericFilters":[text]})] {
                    let request: super::super::SearchRequest =
                        serde_json::from_value(body).unwrap();
                    let (filter, durable) = request.build_exact_filter().unwrap().unwrap();
                    assert_eq!(durable, expected);
                    assert_eq!(
                        crate::filter_parser::parse_filter(&durable).unwrap(),
                        filter
                    );
                    let (_, cursor) = request.build_browse_filter().unwrap().unwrap();
                    assert_eq!(cursor, text);
                }
            }
        }
    }

    #[test]
    fn persisted_numeric_text_preserves_the_callers_integer_and_decimal_values() {
        for (body, expected) in [
            (
                json!({"numericFilters":["n:1000000000000000100 TO 1000000000000000100"]}),
                "NUMERIC_INTERVAL(n,1000000000000000100,1000000000000000100)",
            ),
            (
                json!({"filters":"n:9007199254740993 TO 18446744073709551615"}),
                "NUMERIC_INTERVAL(n,9007199254740993,18446744073709551615)",
            ),
            (
                json!({"numericFilters":["n:1.5 TO 2.5"]}),
                "NUMERIC_INTERVAL(n,1.5,2.5)",
            ),
            (
                json!({"filters":"n>9007199254740993"}),
                "NUMERIC_COMPARE(n,>,9007199254740993)",
            ),
            (
                json!({"numericFilters":["n!=18446744073709551615"]}),
                "NUMERIC_COMPARE(n,!=,18446744073709551615)",
            ),
        ] {
            let request: super::super::SearchRequest =
                serde_json::from_value(body.clone()).unwrap();
            let (filter, text) = request.build_exact_filter().unwrap().unwrap();
            assert_eq!(text, expected, "caller sent {body}");
            assert_eq!(crate::filter_parser::parse_filter(&text).unwrap(), filter);
        }
    }
}
