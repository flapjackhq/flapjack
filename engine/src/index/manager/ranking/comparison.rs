use super::super::*;
use crate::index::settings::{parse_custom_ranking_token, CustomRankingDirection};

#[derive(Debug, Clone)]
pub(in crate::index::manager) struct CustomRankingSpec {
    pub field: String,
    pub asc: bool,
}

pub(in crate::index::manager) type RankingSortValue = crate::query::executor::SortValue;

/// Parse custom ranking specifications from index settings into `(field_path,
/// direction)` pairs. Each spec is formatted as `asc(field)` or `desc(field)`.
pub(in crate::index::manager) fn parse_custom_ranking_specs(
    settings: Option<&IndexSettings>,
) -> Vec<CustomRankingSpec> {
    let mut specs = Vec::new();
    let Some(custom_ranking) = settings.and_then(|s| s.custom_ranking.as_ref()) else {
        return specs;
    };

    for spec in custom_ranking {
        if let Some(parsed) = parse_custom_ranking_token(spec) {
            specs.push(CustomRankingSpec {
                field: parsed.attribute,
                asc: parsed.direction == CustomRankingDirection::Asc,
            });
        }
    }

    specs
}

/// Compare scalar values by numeric magnitude or text. The caller applies
/// direction and missing-last semantics.
pub(in crate::index::manager) fn compare_ranking_sort_value(
    a: &RankingSortValue,
    b: &RankingSortValue,
) -> Ordering {
    a.cmp(b)
}

/// Compare two `FieldValue` entries for custom ranking. Coerces across types
/// (numeric comparison when both are numbers, string fallback), with null or
/// missing values sorting last.
pub(in crate::index::manager) fn compare_custom_values(
    a_values: &[RankingSortValue],
    b_values: &[RankingSortValue],
    specs: &[CustomRankingSpec],
) -> Ordering {
    for (idx, spec) in specs.iter().enumerate() {
        let a = a_values.get(idx).unwrap_or(&RankingSortValue::Missing);
        let b = b_values.get(idx).unwrap_or(&RankingSortValue::Missing);
        let cmp = compare_ordered_ranking_value(a, b, spec.asc);
        if cmp != Ordering::Equal {
            return cmp;
        }
    }
    Ordering::Equal
}

pub(super) fn compare_ordered_ranking_value(
    a: &RankingSortValue,
    b: &RankingSortValue,
    asc: bool,
) -> Ordering {
    match (a, b) {
        (RankingSortValue::Missing, RankingSortValue::Missing) => Ordering::Equal,
        (RankingSortValue::Missing, _) => Ordering::Greater,
        (_, RankingSortValue::Missing) => Ordering::Less,
        _ => {
            let value_cmp = compare_ranking_sort_value(a, b);
            if asc {
                value_cmp
            } else {
                value_cmp.reverse()
            }
        }
    }
}

/// The ranking value at a dotted path. Arrays are flattened along the path,
/// as the fast columns store them, and nulls hold no value: exactly one scalar
/// is the value, none or several rank as missing. So a one-element array
/// ranks as its element (a column cannot tell `[7]` from `7`).
pub(in crate::index::manager) fn extract_custom_ranking_value(
    document: &Document,
    field_path: &str,
) -> RankingSortValue {
    fn leaves<'a>(value: &'a FieldValue, rest: &[&str], found: &mut Vec<&'a FieldValue>) {
        match value {
            FieldValue::Array(items) => items.iter().for_each(|item| leaves(item, rest, found)),
            FieldValue::Object(map) => {
                if let Some((head, tail)) = rest.split_first() {
                    if let Some(next) = map.get(*head) {
                        leaves(next, tail, found);
                    }
                }
            }
            FieldValue::Null => {}
            leaf if rest.is_empty() => found.push(leaf),
            _ => {}
        }
    }
    let parts: Vec<&str> = field_path.split('.').collect();
    let mut found = Vec::new();
    if let Some(root) = document.fields.get(parts[0]) {
        leaves(root, &parts[1..], &mut found);
    }
    let [current] = found.as_slice() else {
        return RankingSortValue::Missing;
    };
    match current {
        FieldValue::Bool(b) => RankingSortValue::Integer(i64::from(*b)),
        FieldValue::Integer(i) => RankingSortValue::Integer(*i),
        FieldValue::Date(i) => RankingSortValue::Integer(*i),
        FieldValue::Float(f) => RankingSortValue::Float(*f),
        FieldValue::Text(s) => match s.parse::<i64>() {
            Ok(i) => RankingSortValue::Integer(i),
            Err(_) => RankingSortValue::Text(s.clone()),
        },
        FieldValue::Facet(s) => RankingSortValue::Text(s.clone()),
        _ => RankingSortValue::Missing,
    }
}

/// Pre-computed context for stage-2 re-ranking. Holds parsed ranking criteria,
/// custom ranking specs, searchable attributes, typo settings, and optional
/// filter scores to avoid recomputation per comparison.
pub(in crate::index::manager) struct Stage2RankingContext<'a> {
    pub query_text: &'a str,
    pub searchable_paths: &'a [String],
    pub settings: Option<&'a IndexSettings>,
    pub synonym_store: Option<&'a SynonymStore>,
    pub plural_map: Option<&'a HashMap<String, Vec<String>>>,
    pub query_type: &'a str,
    pub optional_filter_groups: super::super::OptionalFilterSpecs<'a>,
    pub sum_or_filters_scores: bool,
    pub exact_on_single_word_query: &'a str,
    pub disable_exact_on_attributes: &'a [String],
    pub custom_normalization: &'a [(char, String)],
    pub keep_diacritics_on_characters: &'a str,
    pub camel_case_attributes: &'a [String],
    pub all_query_words_optional: bool,
    pub relevancy_strictness: Option<u32>,
    pub min_proximity: Option<u32>,
}

/// Collect the expected filter values for a dotted field path from the optional
/// filter specs. Returns the values and their associated boost scores.
pub(in crate::index::manager) fn resolve_optional_filter_values_for_path<'a>(
    document: &'a Document,
    field_path: &str,
) -> Vec<&'a FieldValue> {
    let parts: Vec<&str> = field_path
        .split('.')
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        return Vec::new();
    }
    let Some(root) = document.fields.get(parts[0]) else {
        return Vec::new();
    };

    let mut current_values = vec![root];
    for part in &parts[1..] {
        let mut next_values = Vec::new();
        for value in current_values {
            match value {
                FieldValue::Object(map) => {
                    if let Some(next) = map.get(*part) {
                        next_values.push(next);
                    }
                }
                FieldValue::Array(items) => {
                    for item in items {
                        if let FieldValue::Object(map) = item {
                            if let Some(next) = map.get(*part) {
                                next_values.push(next);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if next_values.is_empty() {
            return Vec::new();
        }
        current_values = next_values;
    }

    current_values
}

/// Test whether a document's field value matches an optional filter value, with
/// type coercion (string-to-number, bool-to-string) for cross-type comparison.
pub(in crate::index::manager) fn field_value_matches_optional_filter_value(
    value: &FieldValue,
    expected: &str,
) -> bool {
    match value {
        FieldValue::Null => false,
        FieldValue::Bool(b) => expected
            .parse::<bool>()
            .map(|parsed| parsed == *b)
            .unwrap_or(false),
        FieldValue::Text(s) | FieldValue::Facet(s) => s.eq_ignore_ascii_case(expected),
        FieldValue::Integer(i) | FieldValue::Date(i) => expected
            .parse::<i64>()
            .map(|parsed| parsed == *i)
            .unwrap_or(false),
        FieldValue::Float(f) => expected
            .parse::<f64>()
            .map(|parsed| (parsed - *f).abs() <= f64::EPSILON)
            .unwrap_or(false),
        FieldValue::Array(items) => items
            .iter()
            .any(|item| field_value_matches_optional_filter_value(item, expected)),
        FieldValue::Object(map) => map
            .values()
            .any(|nested| field_value_matches_optional_filter_value(nested, expected)),
    }
}

pub(in crate::index::manager) fn doc_matches_optional_filter_spec(
    document: &Document,
    field: &str,
    value: &str,
) -> bool {
    resolve_optional_filter_values_for_path(document, field)
        .into_iter()
        .any(|field_value| field_value_matches_optional_filter_value(field_value, value))
}

/// Sum the boost scores for all optional filter specs whose values match the
/// document's fields. Higher scores indicate stronger optional filter affinity.
pub(in crate::index::manager) fn compute_optional_filter_score(
    document: &Document,
    groups: &[Vec<(String, String, f32)>],
    sum_mode: bool,
) -> f32 {
    sum_matching_optional_scores(groups, sum_mode, |(field, value, score)| {
        doc_matches_optional_filter_spec(document, field, value).then_some(*score)
    })
}

pub(super) fn sum_matching_optional_scores<T>(
    groups: &[Vec<T>],
    sum_mode: bool,
    matching_score: impl Fn(&T) -> Option<f32>,
) -> f32 {
    if sum_mode {
        return groups.iter().flatten().filter_map(matching_score).sum();
    }
    groups
        .iter()
        .map(|group| {
            group
                .iter()
                .filter_map(&matching_score)
                .reduce(f32::max)
                .unwrap_or(0.0)
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_sort_stage2_compares_mixed_values_by_magnitude() {
        assert_eq!(
            compare_ranking_sort_value(
                &RankingSortValue::Integer(2),
                &RankingSortValue::Float(1.5)
            ),
            Ordering::Greater
        );
        assert_eq!(
            compare_ranking_sort_value(
                &RankingSortValue::Integer(9_007_199_254_740_993),
                &RankingSortValue::Float(9_007_199_254_740_992.0)
            ),
            Ordering::Greater
        );
    }

    use std::collections::HashMap;

    #[test]
    fn extract_custom_ranking_value_maps_bool_to_integer_sort_value() {
        let mut fields = HashMap::new();
        fields.insert("featured".to_string(), FieldValue::Bool(true));
        let document = Document {
            id: "doc-1".to_string(),
            fields,
        };

        assert_eq!(
            extract_custom_ranking_value(&document, "featured"),
            RankingSortValue::Integer(1)
        );
    }

    #[test]
    fn optional_filter_value_matching_supports_bool_fields() {
        assert!(field_value_matches_optional_filter_value(
            &FieldValue::Bool(false),
            "false"
        ));
        assert!(!field_value_matches_optional_filter_value(
            &FieldValue::Bool(true),
            "false"
        ));
    }
}
