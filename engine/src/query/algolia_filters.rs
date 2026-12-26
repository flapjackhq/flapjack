//! Algolia filter parameters are parsed once into mandatory ASTs or optional score groups.
use crate::error::{FlapjackError, Result};
use crate::types::{FieldValue, Filter, NumericOperator, NumericValue};
use serde_json::Value;

/// Optional clauses grouped for OR scoring within each outer entry.
pub type OptionalFilterGroups = Vec<Vec<(String, String, f32)>>;

fn facet_parts(s: &str, literal: bool) -> Option<(String, String, bool)> {
    let s = if literal { s.trim_start() } else { s.trim() };
    let (negated, s) = s.strip_prefix('-').map_or((false, s), |s| (true, s));
    let (field, value) = s.split_once(':')?;
    let field = field.trim();
    let value = if literal { value } else { value.trim() };
    let (value_negated, value) = value
        .strip_prefix('-')
        .map_or((false, value), |v| (true, v));
    let value = if literal {
        value
    } else {
        match value.chars().next()? {
            quote @ ('\'' | '"') => value
                .strip_prefix(quote)
                .and_then(|s| s.strip_suffix(quote))
                .unwrap_or(value),
            _ => value,
        }
    };
    let value = if value.starts_with("\\-") {
        &value[1..]
    } else {
        value
    };
    if field.is_empty() || value.is_empty() {
        return None;
    }
    Some((
        field.to_string(),
        value.to_string(),
        negated || value_negated,
    ))
}

/// Parse the legacy single-atom spelling used by persisted key restrictions.
pub fn parse_facet_filter_string(s: &str) -> Option<Filter> {
    let s = s.trim();
    let (negated, s) = if let Some(rest) = s.strip_prefix('-') {
        (true, rest)
    } else {
        (false, s)
    };
    let colon_pos = s.find(':')?;
    let field = s[..colon_pos].to_string();
    let value = &s[colon_pos + 1..];
    let (value_negated, value) = if let Some(value) = value.strip_prefix('-') {
        (true, value)
    } else {
        (
            false,
            if value.starts_with("\\-") {
                &value[1..]
            } else {
                value
            },
        )
    };
    let value = value.trim_matches('"').trim_matches('\'').to_string();
    let filter = Filter::Equals {
        field,
        value: FieldValue::Text(value),
    };
    if negated || value_negated {
        Some(Filter::Not(Box::new(filter)))
    } else {
        Some(filter)
    }
}

fn facet_filter(s: &str, literal: bool) -> Option<Filter> {
    let (field, value, negated) = facet_parts(s, literal)?;
    let filter = Filter::Equals {
        field,
        value: FieldValue::Text(value),
    };
    Some(if negated {
        Filter::Not(Box::new(filter))
    } else {
        filter
    })
}

/// Parse an inclusive numeric range or a comparison with finite bounds.
pub fn parse_numeric_filter_string(s: &str) -> Option<Filter> {
    let s = s.trim();
    if let Some((field, bounds)) = s.split_once(':') {
        let bounds: Vec<_> = bounds.split_whitespace().collect();
        if field.trim().is_empty() || bounds.len() != 3 || !bounds[1].eq_ignore_ascii_case("TO") {
            return None;
        }
        let min: NumericValue = bounds[0].parse().ok()?;
        let max: NumericValue = bounds[2].parse().ok()?;
        return (min.is_finite() && max.is_finite()).then(|| Filter::NumericInterval {
            field: field.trim().to_string(),
            min,
            max,
        });
    }
    for op in [">=", "<=", "!=", ">", "<", "="] {
        if let Some((field, raw)) = s.split_once(op) {
            let field = field.trim().to_string();
            if field.is_empty() || field.contains(['<', '>', '=', '!']) {
                return None;
            }
            let raw = raw.trim();
            let value = raw.parse::<NumericValue>().ok()?;
            return Some(Filter::numeric_comparison(
                field,
                NumericOperator::parse(op)?,
                value,
            ));
        }
    }
    None
}

// Commas join AND clauses; parentheses enclose an OR group. Quoted values
// protect separators. Array entries are already atoms and never pass here.
fn legacy_groups(s: &str) -> Option<Value> {
    let s = s.trim();
    if s.is_empty() {
        return Some(Value::Array(Vec::new()));
    }
    if !s.contains(',') && !s.starts_with('(') {
        return Some(serde_json::json!([s]));
    }
    let mut groups = Vec::new();
    let mut or_group: Option<Vec<Value>> = None;
    let (mut start, mut quote, mut escaped, mut closed, mut literal_depth) =
        (0, None, false, false, 0usize);
    let atom = |s: &str| (!s.trim().is_empty()).then(|| Value::String(s.trim().to_string()));
    for (i, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        if start == i && ch.is_whitespace() {
            start += ch.len_utf8();
            continue;
        }
        let prefix = || s[start..i].trim_end();
        if matches!(ch, '\'' | '"')
            && (prefix().is_empty()
                || prefix() == "-"
                || prefix().trim_end_matches('-').ends_with(':'))
        {
            quote = Some(ch);
            continue;
        }
        match ch {
            '(' if !prefix().is_empty() => literal_depth += 1,
            ')' if literal_depth > 0 => literal_depth -= 1,
            ',' if literal_depth > 0 => {}
            '(' => {
                if or_group.is_some() || closed {
                    return None;
                }
                or_group = Some(Vec::new());
                start = i + 1;
            }
            ')' => {
                let mut group = or_group.take()?;
                group.push(atom(&s[start..i])?);
                groups.push(Value::Array(group));
                closed = true;
                start = i + 1;
            }
            ',' => {
                if closed {
                    if !prefix().is_empty() {
                        return None;
                    }
                    closed = false;
                } else {
                    let value = atom(&s[start..i])?;
                    if let Some(group) = or_group.as_mut() {
                        group.push(value);
                    } else {
                        groups.push(value);
                    }
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    if quote.is_some() || escaped || or_group.is_some() || literal_depth > 0 {
        return None;
    }
    if closed {
        if !s[start..].trim().is_empty() {
            return None;
        }
    } else {
        groups.push(atom(&s[start..])?);
    }
    Some(Value::Array(groups))
}

fn parse_groups<T>(
    value: &Value,
    parameter: &str,
    parse: impl Fn(&str, bool) -> Option<T>,
) -> Result<Vec<Vec<T>>> {
    let invalid =
        || FlapjackError::InvalidQuery(format!("Invalid {parameter}: unrecognized filter syntax"));
    let normalized;
    let mut literal = true;
    let value = if let Value::String(s) = value {
        normalized = if s.trim_start().starts_with('[') {
            serde_json::from_str(s).map_err(|_| invalid())?
        } else if s.contains(',')
            || s.trim_start().starts_with('(')
            || parameter == "optionalFilters"
                && s.split_once(':')
                    .is_some_and(|(field, _)| field != field.trim())
        {
            literal = false;
            legacy_groups(s).ok_or_else(&invalid)?
        } else if s.trim().is_empty() {
            Value::Array(Vec::new())
        } else {
            Value::Array(vec![Value::String(s.clone())])
        };
        &normalized
    } else {
        value
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let items = value.as_array().ok_or_else(&invalid)?;
    let one = |value: &Value| {
        value
            .as_str()
            .and_then(|s| parse(s, literal))
            .ok_or_else(&invalid)
    };
    let mut groups = Vec::new();
    for item in items {
        let group = match item {
            Value::String(_) => vec![one(item)?],
            Value::Array(items) => items.iter().map(&one).collect::<Result<Vec<_>>>()?,
            _ => return Err(invalid()),
        };
        if !group.is_empty() {
            groups.push(group);
        }
    }
    Ok(groups)
}

fn combine(mut parts: Vec<Filter>, or: bool) -> Option<Filter> {
    match parts.len() {
        0 => None,
        1 => parts.pop(),
        _ => Some(if or {
            Filter::Or(parts)
        } else {
            Filter::And(parts)
        }),
    }
}

fn filters_to_ast(
    value: &Value,
    parameter: &str,
    parse: impl Fn(&str, bool) -> Option<Filter>,
) -> Result<Option<Filter>> {
    let groups = parse_groups(value, parameter, parse)?;
    Ok(combine(
        groups
            .into_iter()
            .filter_map(|group| combine(group, true))
            .collect(),
        false,
    ))
}

/// Parse AND/OR facet groups atomically; a malformed clause rejects the parameter.
pub fn facet_filters_to_ast(value: &Value) -> Result<Option<Filter>> {
    filters_to_ast(value, "facetFilters", facet_filter)
}

/// Parse AND/OR numeric comparisons and inclusive ranges without dropping clauses.
pub fn numeric_filters_to_ast(value: &Value) -> Result<Option<Filter>> {
    filters_to_ast(value, "numericFilters", |s, _| {
        parse_numeric_filter_string(s)
    })
}

/// Parse AND/OR tag groups, including exclusions and escaped leading minus signs.
pub fn tag_filters_to_ast(value: &Value) -> Result<Option<Filter>> {
    filters_to_ast(value, "tagFilters", |s, literal| {
        facet_filter(&format!("_tags:{s}"), literal)
    })
}

fn optional_expression_padding(s: &str) -> bool {
    let Some((field, value)) = s.split_once(':') else {
        return false;
    };
    if field
        .trim_start()
        .strip_prefix('-')
        .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
    {
        return true;
    }
    if field == field.trim() {
        return false;
    }
    let value = value.trim();
    ['\'', '"'].into_iter().any(|quote| {
        value
            .strip_prefix(quote)
            .and_then(|s| s.strip_suffix(quote))
            .is_some()
    })
}

fn parse_optional_filter_one(s: &str, literal: bool) -> Option<(String, String, f32)> {
    let (s, score) = if let Some((filter, score)) = s.split_once("<score=") {
        let score: f32 = score.trim_end().strip_suffix('>')?.trim().parse().ok()?;
        // Preserve the existing non-finite default; negative numeric weights
        // also use the default rather than encoding a value-side exclusion.
        let score = if score.is_finite() && score >= 0.0 {
            score
        } else {
            1.0
        };
        (filter, score)
    } else {
        (s, 1.0)
    };
    // A spaced field-side minus, or padded quoted expression, keeps the
    // legacy expression grammar. Unquoted list values retain their bytes.
    let literal = literal && !optional_expression_padding(s);
    let (field, value, negated) = facet_parts(s, literal)?;
    Some((field, value, if negated { -score } else { score }))
}

/// Preserve OR groups and return an error for every unrecognized clause.
pub fn parse_optional_filters_grouped(value: &Value) -> Result<OptionalFilterGroups> {
    parse_groups(value, "optionalFilters", parse_optional_filter_one)
}

/// Parse optional filters as a flat list of field, value, and score tuples.
pub fn parse_optional_filters(value: &Value) -> Result<Vec<(String, String, f32)>> {
    Ok(parse_optional_filters_grouped(value)?
        .into_iter()
        .flatten()
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Test verifying that a single nested OR array in facet filters produces an Or filter, with single-entry AND groups collapsed.
    #[test]
    fn facet_filters_nested_or() {
        // Single inner OR-array: outer And collapses to the single Or directly.
        let f = facet_filters_to_ast(&json!([["brand:Apple", "brand:Samsung"]]))
            .unwrap()
            .unwrap();
        match f {
            Filter::Or(parts) => {
                assert_eq!(parts.len(), 2);
                match &parts[0] {
                    Filter::Equals { field, value } => {
                        assert_eq!(field, "brand");
                        assert_eq!(*value, FieldValue::Text("Apple".to_string()));
                    }
                    _ => panic!("expected Equals for parts[0]"),
                }
                match &parts[1] {
                    Filter::Equals { field, value } => {
                        assert_eq!(field, "brand");
                        assert_eq!(*value, FieldValue::Text("Samsung".to_string()));
                    }
                    _ => panic!("expected Equals for parts[1]"),
                }
            }
            _ => panic!("expected Or filter from single inner-array OR group"),
        }
    }

    #[test]
    fn numeric_filters_single_string() {
        let f = numeric_filters_to_ast(&json!("price>=10"))
            .unwrap()
            .unwrap();
        match f {
            Filter::GreaterThanOrEqual { field, .. } => assert_eq!(field, "price"),
            _ => panic!("expected greater-than-or-equal filter"),
        }
    }

    #[test]
    fn tag_filters_string() {
        let f = tag_filters_to_ast(&json!("featured")).unwrap().unwrap();
        match f {
            Filter::Equals { field, value } => {
                assert_eq!(field, "_tags");
                assert_eq!(value, FieldValue::Text("featured".to_string()));
            }
            _ => panic!("expected equals filter"),
        }
    }

    #[test]
    fn optional_filters_score_suffix() {
        let specs = parse_optional_filters(&json!("brand:apple<score=2>")).unwrap();
        assert_eq!(specs, vec![("brand".to_string(), "apple".to_string(), 2.0)]);
    }

    /// Test verifying that nested OR arrays in optional filter groups remain distinct from AND-level entries.
    #[test]
    fn optional_filters_grouped_preserves_nested_or() {
        let grouped = parse_optional_filters_grouped(&json!([
            ["brand:Apple<score=2>", "color:Red<score=2>"],
            "color:Green<score=3>"
        ]))
        .unwrap();
        assert_eq!(grouped.len(), 2);
        // OR group: both entries with correct field, value, and score
        assert_eq!(grouped[0].len(), 2);
        assert_eq!(
            grouped[0][0],
            ("brand".to_string(), "Apple".to_string(), 2.0)
        );
        assert_eq!(grouped[0][1], ("color".to_string(), "Red".to_string(), 2.0));
        // AND-level single entry
        assert_eq!(grouped[1].len(), 1);
        assert_eq!(
            grouped[1][0],
            ("color".to_string(), "Green".to_string(), 3.0)
        );
    }

    #[test]
    fn negative_optional_filter_negates_score() {
        let specs = parse_optional_filters(&json!("-brand:Nike")).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].0, "brand");
        assert_eq!(specs[0].1, "Nike");
        assert!(
            specs[0].2 < 0.0,
            "negative filter must produce negative score, got {}",
            specs[0].2
        );
    }

    #[test]
    fn negative_optional_filter_negates_explicit_score() {
        let specs = parse_optional_filters(&json!("-brand:Nike<score=5>")).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].0, "brand");
        assert_eq!(specs[0].1, "Nike");
        assert_eq!(
            specs[0].2, -5.0,
            "negative filter must negate explicit score"
        );
    }

    #[test]
    fn optional_filter_non_finite_score_defaults_to_one() {
        let specs = parse_optional_filters(&json!("brand:Nike<score=NaN>")).unwrap();
        assert_eq!(specs, vec![("brand".to_string(), "Nike".to_string(), 1.0)]);
    }

    #[test]
    fn negative_optional_filter_non_finite_score_defaults_to_negative_one() {
        let specs = parse_optional_filters(&json!("-brand:Nike<score=inf>")).unwrap();
        assert_eq!(specs, vec![("brand".to_string(), "Nike".to_string(), -1.0)]);
    }

    #[test]
    fn optional_filter_trims_field_and_value_whitespace() {
        let specs = parse_optional_filters(&json!(" brand : Nike ")).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0], ("brand".to_string(), "Nike".to_string(), 1.0));
    }

    #[test]
    fn optional_filter_rejects_empty_field_or_value() {
        assert!(parse_optional_filters(&json!(":Nike")).is_err());
        assert!(parse_optional_filters(&json!("brand:")).is_err());
        assert!(parse_optional_filters(&json!("  :  ")).is_err());
    }

    #[test]
    fn optional_filter_parses_whitespace_padded_score_suffix() {
        let specs = parse_optional_filters(&json!("-brand:Nike<score= 3 >")).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0], ("brand".to_string(), "Nike".to_string(), -3.0));
    }
}

#[cfg(test)]
mod negative_facet_tests {
    use super::*;
    use crate::{index::Index, query::filter::FilterCompiler};
    use serde_json::json;
    use tantivy::collector::Count;

    // https://www.algolia.com/doc/api-reference/api-parameters/facetFilters
    #[test]
    fn negative_facet_filters_and_escaped_minus_match_documents() {
        let tmp = tempfile::TempDir::new().unwrap();
        let index = Index::create_in_dir(tmp.path()).unwrap();
        index
            .add_documents_simple(&[
                json!({"objectID":"a", "brand":"Apple"}),
                json!({"objectID":"b", "brand":"Samsung"}),
                json!({"objectID":"c", "brand":"-Apple"}),
                json!({"objectID":"d", "brand":["Apple", "Other"]}),
                json!({"objectID":"e", "title":"missing brand"}),
            ])
            .unwrap();
        let settings = crate::index::settings::IndexSettings {
            attributes_for_faceting: vec!["brand".into()],
            ..Default::default()
        };
        let compiler = FilterCompiler::new(index.schema().to_tantivy());
        let reader = index.reader();
        reader.reload().unwrap();
        let searcher = reader.searcher();
        for (spec, expected) in [
            (json!(["brand:-Apple"]), 3),
            (json!("brand:\\-Apple"), 1),
            (json!(["brand:-Apple", "brand:Samsung"]), 1),
            (json!([["brand:-Apple", "brand:Apple"]]), 5),
            (json!("brand:-Samsung"), 4),
            (json!("-brand:Apple"), 3), // retain legacy spelling
        ] {
            let filter = facet_filters_to_ast(&spec).unwrap().unwrap();
            let query = compiler.compile(&filter, Some(&settings)).unwrap();
            assert_eq!(searcher.search(&query, &Count).unwrap(), expected, "{spec}");
        }
    }
}
