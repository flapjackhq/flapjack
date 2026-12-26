//! Nom-based parser for boolean filter expressions (comparisons, AND/OR/NOT, grouping) and a `filter_implies` check that determines whether search filters satisfy a rule condition's facet requirements using attribute-scoped exact-match semantics.

use crate::types::{FieldValue, Filter, NumericOperator, NumericValue};
use nom::{
    branch::alt,
    bytes::complete::{tag, tag_no_case, take_while, take_while1},
    character::complete::{char, multispace0, multispace1, satisfy},
    combinator::{cut, recognize},
    error::context,
    sequence::{delimited, pair, preceded, tuple},
    IResult,
};

// Bound parser and resulting AST recursion on ordinary worker stacks. Parentheses
// inside quoted values are data and do not consume this recursion budget.
const MAX_FILTER_NESTING: usize = 64;

/// Parse a filter expression string into a Filter AST.
///
/// # Errors
/// Returns error string if input is malformed or contains unexpected tokens.
pub fn parse_filter(input: &str) -> Result<Filter, String> {
    match filter(input.trim(), 0) {
        Ok(("", f)) => Ok(f),
        Ok((remaining, _)) => Err(format!("Unexpected input after filter: '{}'", remaining)),
        Err(nom::Err::Failure(error)) if error.code == nom::error::ErrorKind::TooLarge => Err(
            format!("Filter nesting exceeds maximum of {MAX_FILTER_NESTING}"),
        ),
        Err(e) => Err(format!("Parse error: {}", e)),
    }
}

fn filter(input: &str, depth: usize) -> IResult<&str, Filter> {
    if depth > MAX_FILTER_NESTING {
        return Err(nom::Err::Failure(nom::error::Error::new(
            input,
            nom::error::ErrorKind::TooLarge,
        )));
    }
    or_filter(input, depth)
}

fn or_filter(input: &str, depth: usize) -> IResult<&str, Filter> {
    let (input, first) = and_filter(input, depth)?;
    let (input, rest) = nom::multi::many0(preceded(
        delimited(multispace0, keyword("OR"), multispace0),
        cut(|input| and_filter(input, depth)),
    ))(input)?;

    if rest.is_empty() {
        Ok((input, first))
    } else {
        let mut filters = vec![first];
        filters.extend(rest);
        Ok((input, Filter::Or(filters)))
    }
}

fn and_filter(input: &str, depth: usize) -> IResult<&str, Filter> {
    let (input, first) = atom_filter(input, depth)?;
    let (input, rest) = nom::multi::many0(preceded(
        delimited(multispace0, keyword("AND"), multispace0),
        cut(|input| atom_filter(input, depth)),
    ))(input)?;

    if rest.is_empty() {
        Ok((input, first))
    } else {
        let mut filters = vec![first];
        filters.extend(rest);
        Ok((input, Filter::And(filters)))
    }
}

/// Return a nom parser that matches `kw` case-insensitively with word-boundary enforcement.
///
/// The parser fails if the next character after the keyword can continue an attribute
/// name, so `NOTcategory`, `not.x` and `not-x` are names, not the keyword.
fn keyword<'a>(kw: &'static str) -> impl Fn(&'a str) -> IResult<&'a str, &'a str> {
    move |input: &'a str| {
        let (remaining, matched) = tag_no_case(kw)(input)?;

        if remaining.chars().next().is_some_and(is_attribute_char) {
            return Err(nom::Err::Error(nom::error::Error::new(
                input,
                nom::error::ErrorKind::Tag,
            )));
        }

        Ok((remaining, matched))
    }
}

fn atom_filter(input: &str, depth: usize) -> IResult<&str, Filter> {
    alt((
        delimited(
            char('('),
            delimited(multispace0, |input| filter(input, depth + 1), multispace0),
            char(')'),
        ),
        |input| not_filter(input, depth),
        numeric_interval,
        persisted_numeric_comparison,
        numeric_comparison,
        comparison,
    ))(input)
}

/// Parse a `NOT`-prefixed filter expression into a `Filter::Not` node.
///
/// Requires at least one whitespace character between `NOT` and the inner expression.
/// The inner expression may be a parenthesized group, another `NOT`, or a colon comparison.
fn not_filter(input: &str, depth: usize) -> IResult<&str, Filter> {
    let (input, _) = preceded(multispace0, keyword("NOT"))(input)?;
    if depth >= MAX_FILTER_NESTING {
        return Err(nom::Err::Failure(nom::error::Error::new(
            input,
            nom::error::ErrorKind::TooLarge,
        )));
    }

    let (input, inner) = cut(preceded(
        multispace1,
        alt((
            delimited(
                char('('),
                delimited(multispace0, |input| filter(input, depth + 1), multispace0),
                char(')'),
            ),
            |input| not_filter(input, depth + 1),
            comparison,
        )),
    ))(input)?;
    Ok((input, Filter::Not(Box::new(inner))))
}

// This internal form is deliberately outside the older comparison grammar:
// an older reader refuses the whole expression rather than treating it as text.
fn numeric_interval(input: &str) -> IResult<&str, Filter> {
    let (input, _) = tag_no_case("NUMERIC_INTERVAL(")(input)?;
    let (input, field) = delimited(multispace0, attribute, multispace0)(input)?;
    let (input, _) = char(',')(input)?;
    let (input, min) = delimited(multispace0, number_bound, multispace0)(input)?;
    let (input, _) = char(',')(input)?;
    let (input, max) = delimited(multispace0, number_bound, multispace0)(input)?;
    let (input, _) = char(')')(input)?;
    Ok((
        input,
        Filter::NumericInterval {
            field: field.to_string(),
            min,
            max,
        },
    ))
}

/// Parse a colon-separated facet expression into a `Filter` node.
///
/// Handles two forms:
/// - Range: `field:min TO max` → `Filter::NumericInterval`
/// - Equality: `field:value` or `field:"quoted value"` → `Filter::Equals`
///
/// `field` is an `attribute`; an unquoted value follows `unquoted_value`.
fn comparison(input: &str) -> IResult<&str, Filter> {
    let (input, field) =
        context("field name", delimited(multispace0, attribute, multispace0))(input)?;

    let (input, _) = context(
        "colon or comparison operator",
        delimited(multispace0, char(':'), multispace0),
    )(input)?;

    // Try range first (lookahead for TO)
    if let Ok((remaining, (min, _, max))) = tuple((
        number_bound,
        delimited(multispace1, tag_no_case("TO"), multispace1),
        number_bound,
    ))(input)
    {
        return Ok((
            remaining,
            Filter::NumericInterval {
                field: field.to_string(),
                min,
                max,
            },
        ));
    }

    // Try facet value (string)
    if let Ok((remaining, text)) = facet_value(input) {
        return Ok((
            remaining,
            Filter::Equals {
                field: field.to_string(),
                value: FieldValue::Text(text.to_string()),
            },
        ));
    }

    Err(nom::Err::Error(nom::error::Error::new(
        input,
        nom::error::ErrorKind::Alt,
    )))
}

/// Parse a numeric comparison expression (`field op number`) into a `Filter` node.
///
/// Supports `=`, `!=`, `>`, `>=`, `<`, and `<=` operators. The value is parsed as
/// Whole tokens retain their integer type; decimals retain their text and directed integer bounds.
fn numeric_comparison(input: &str) -> IResult<&str, Filter> {
    let (input, field) =
        context("field name", delimited(multispace0, attribute, multispace0))(input)?;
    let (input, op) = context(
        "comparison operator",
        delimited(multispace0, operator, multispace0),
    )(input)?;
    let (input, value) = context(
        "numeric value",
        delimited(multispace0, number_bound, multispace0),
    )(input)?;

    Ok((
        input,
        Filter::numeric_comparison(
            field.to_string(),
            NumericOperator::parse(op).unwrap(),
            value,
        ),
    ))
}

fn operator(input: &str) -> IResult<&str, &str> {
    alt((
        tag(">="),
        tag("<="),
        tag("!="),
        tag("="),
        tag(">"),
        tag("<"),
    ))(input)
}

fn is_attribute_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '.' | '-')
}

/// An attribute name: a letter, digit or `_`, then letters, digits, `_`, `.` or `-`.
/// Nested names (`author.name`) and names such as `north-west` parse; a leading `-`
/// is still refused. Quoted names are not accepted.
fn attribute(input: &str) -> IResult<&str, &str> {
    recognize(pair(
        satisfy(|c| c.is_alphanumeric() || c == '_'),
        take_while(is_attribute_char),
    ))(input)
}

/// Characters an unquoted value may not hold.
const UNQUOTED_VALUE_STOP: &[char] = &['(', ')', '"', '\'', '<', '>', '=', '!', ':'];

/// An unquoted value is the run up to whitespace or `)` holding none of
/// `UNQUOTED_VALUE_STOP`. Algolia asks for quotes only around spaces, the keywords
/// and quote characters, and its own example is `_tags:non-fiction`; so
/// `sku:AB-123` and `rating:4.5` parse. A run that meets a stop character is
/// refused, so `a:b:c` and `brand:Apple<score=2>` stay errors. A value valid before
/// this rule was already followed by whitespace, `)` or the end, so it is unchanged.
fn unquoted_value(input: &str) -> IResult<&str, &str> {
    let (remaining, value) =
        take_while1(|c: char| !c.is_whitespace() && !UNQUOTED_VALUE_STOP.contains(&c))(input)?;
    match remaining.chars().next() {
        None | Some(')') => Ok((remaining, value)),
        Some(c) if c.is_whitespace() => Ok((remaining, value)),
        Some(_) => Err(nom::Err::Error(nom::error::Error::new(
            remaining,
            nom::error::ErrorKind::Verify,
        ))),
    }
}

fn facet_value(input: &str) -> IResult<&str, &str> {
    alt((quoted_string, unquoted_value))(input)
}

fn number_bound(input: &str) -> IResult<&str, NumericValue> {
    let (remaining, text) = nom::number::complete::recognize_float(input)?;
    let value = text.parse().map_err(|_| {
        nom::Err::Error(nom::error::Error::new(input, nom::error::ErrorKind::Float))
    })?;
    Ok((remaining, value))
}

fn persisted_numeric_comparison(input: &str) -> IResult<&str, Filter> {
    let (input, _) = tag_no_case("NUMERIC_COMPARE(")(input)?;
    let (input, field) = delimited(multispace0, attribute, multispace0)(input)?;
    let (input, _) = char(',')(input)?;
    let (input, op) = delimited(multispace0, operator, multispace0)(input)?;
    let (input, _) = char(',')(input)?;
    let (input, value) = delimited(multispace0, number_bound, multispace0)(input)?;
    let (input, _) = char(')')(input)?;
    Ok((
        input,
        Filter::numeric_comparison(
            field.to_string(),
            NumericOperator::parse(op).unwrap(),
            value,
        ),
    ))
}

fn quoted_string(input: &str) -> IResult<&str, &str> {
    delimited(char('"'), take_while1(|c| c != '"'), char('"'))(input)
}

/// Check whether `search_filters` satisfy a rule condition's filter requirements.
///
/// Uses **attribute-scoped exact match** semantics (per Algolia spec):
/// - Parse both filter ASTs and extract per-attribute value sets.
/// - For each attribute in the condition, the search filters must include
///   exactly the same value(s) for that attribute. Extra attributes in search
///   filters are irrelevant. Extra values on the SAME attribute cause mismatch.
pub fn filter_implies(condition_filters: &Filter, search_filters: &Filter) -> bool {
    let condition_attrs = match extract_condition_attribute_values(condition_filters) {
        Some(attrs) => attrs,
        None => return false,
    };
    let (search_attrs, search_unsupported_attrs) = extract_search_attribute_values(search_filters);

    for (attr, condition_values) in &condition_attrs {
        if search_unsupported_attrs.contains(attr) {
            return false;
        }

        match search_attrs.get(attr) {
            None => return false,
            Some(search_values) => {
                // Search must have exactly the condition's values for this attribute.
                // Extra values on the same attribute → mismatch (per Algolia spec).
                if !same_value_set(condition_values, search_values) {
                    return false;
                }
            }
        }
    }

    true
}

fn same_value_set(left: &[FieldValue], right: &[FieldValue]) -> bool {
    left.len() == right.len() && left.iter().all(|v| right.contains(v))
}

/// Extract condition-side attribute → values for supported syntax only:
/// positive facet expressions built from `Equals` with `AND`/`OR`.
fn extract_condition_attribute_values(
    filter: &Filter,
) -> Option<std::collections::HashMap<String, Vec<FieldValue>>> {
    let mut attrs: std::collections::HashMap<String, Vec<FieldValue>> =
        std::collections::HashMap::new();
    if collect_condition_equals(filter, &mut attrs) {
        Some(attrs)
    } else {
        None
    }
}

fn collect_condition_equals(
    filter: &Filter,
    attrs: &mut std::collections::HashMap<String, Vec<FieldValue>>,
) -> bool {
    match filter {
        Filter::DecimalComparison {
            field,
            operator: NumericOperator::Equal,
            value,
        } => {
            push_unique(
                attrs.entry(field.clone()).or_default(),
                FieldValue::Float(value.approximate),
            );
            true
        }
        Filter::Equals { field, value } => {
            push_unique(attrs.entry(field.clone()).or_default(), value.clone());
            true
        }
        Filter::And(children) | Filter::Or(children) => children
            .iter()
            .all(|child| collect_condition_equals(child, attrs)),
        _ => false,
    }
}

fn extract_search_attribute_values(
    filter: &Filter,
) -> (
    std::collections::HashMap<String, Vec<FieldValue>>,
    std::collections::HashSet<String>,
) {
    let mut attrs: std::collections::HashMap<String, Vec<FieldValue>> =
        std::collections::HashMap::new();
    let mut unsupported_attrs: std::collections::HashSet<String> = std::collections::HashSet::new();
    collect_search_equals(filter, &mut attrs, &mut unsupported_attrs);
    (attrs, unsupported_attrs)
}

/// Recursively collect per-attribute equality values from a search-side filter AST.
///
/// `Equals` nodes contribute their value to `attrs`. `AND`/`OR` nodes recurse into
/// children. `NOT` nodes delegate to `mark_unsupported_fields`, and inequality or
/// range nodes add their field to `unsupported_attrs` so callers can reject them.
fn collect_search_equals(
    filter: &Filter,
    attrs: &mut std::collections::HashMap<String, Vec<FieldValue>>,
    unsupported_attrs: &mut std::collections::HashSet<String>,
) {
    match filter {
        Filter::DecimalComparison {
            field,
            operator: NumericOperator::Equal,
            value,
        } => {
            push_unique(
                attrs.entry(field.clone()).or_default(),
                FieldValue::Float(value.approximate),
            );
        }
        Filter::Equals { field, value } => {
            push_unique(attrs.entry(field.clone()).or_default(), value.clone());
        }
        Filter::And(children) | Filter::Or(children) => {
            for child in children {
                collect_search_equals(child, attrs, unsupported_attrs);
            }
        }
        Filter::Not(inner) => mark_unsupported_fields(inner, unsupported_attrs),
        Filter::NotEquals { field, .. }
        | Filter::GreaterThan { field, .. }
        | Filter::GreaterThanOrEqual { field, .. }
        | Filter::LessThan { field, .. }
        | Filter::LessThanOrEqual { field, .. }
        | Filter::Range { field, .. }
        | Filter::NumericInterval { field, .. }
        | Filter::UnsignedComparison { field, .. }
        | Filter::DecimalComparison { field, .. } => {
            unsupported_attrs.insert(field.clone());
        }
    }
}

/// Recursively walk a filter AST and insert every referenced field name into `unsupported_attrs`.
///
/// Used to poison attributes that appear under negation or non-equality operators
/// so that `filter_implies` conservatively rejects them.
fn mark_unsupported_fields(
    filter: &Filter,
    unsupported_attrs: &mut std::collections::HashSet<String>,
) {
    match filter {
        Filter::Equals { field, .. }
        | Filter::NotEquals { field, .. }
        | Filter::GreaterThan { field, .. }
        | Filter::GreaterThanOrEqual { field, .. }
        | Filter::LessThan { field, .. }
        | Filter::LessThanOrEqual { field, .. }
        | Filter::Range { field, .. }
        | Filter::NumericInterval { field, .. }
        | Filter::UnsignedComparison { field, .. }
        | Filter::DecimalComparison { field, .. } => {
            unsupported_attrs.insert(field.clone());
        }
        Filter::Not(inner) => mark_unsupported_fields(inner, unsupported_attrs),
        Filter::And(children) | Filter::Or(children) => {
            for child in children {
                mark_unsupported_fields(child, unsupported_attrs);
            }
        }
    }
}

fn push_unique(values: &mut Vec<FieldValue>, value: FieldValue) {
    if !values.contains(&value) {
        values.push(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_facet_filter_simple() {
        let result = parse_filter("category:Electronics");
        assert!(result.is_ok());
        match result.unwrap() {
            Filter::Equals { field, value } => {
                assert_eq!(field, "category");
                assert_eq!(value, FieldValue::Text("Electronics".to_string()));
            }
            _ => panic!("Expected Equals filter"),
        }
    }

    #[test]
    fn test_parse_facet_filter_quoted() {
        let result = parse_filter("author:\"Stephen King\"");
        assert!(result.is_ok());
        match result.unwrap() {
            Filter::Equals { field, value } => {
                assert_eq!(field, "author");
                assert_eq!(value, FieldValue::Text("Stephen King".to_string()));
            }
            _ => panic!("Expected Equals filter"),
        }
    }

    #[test]
    fn test_parse_numeric_comparison() {
        let result = parse_filter("price > 100");
        assert!(result.is_ok());
        match result.unwrap() {
            Filter::GreaterThan { field, value } => {
                assert_eq!(field, "price");
                assert_eq!(value, FieldValue::Integer(100));
            }
            _ => panic!("Expected GreaterThan filter"),
        }
    }

    #[test]
    fn test_parse_and_filter() {
        let result = parse_filter("price > 100 AND category:Electronics");
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_or_filter() {
        let result = parse_filter("category:Electronics OR category:Books");
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_not_simple() {
        let result = parse_filter("NOT category:Electronics");
        assert!(result.is_ok());
        match result.unwrap() {
            Filter::Not(inner) => match *inner {
                Filter::Equals { field, .. } => assert_eq!(field, "category"),
                _ => panic!("Expected Equals inside Not"),
            },
            _ => panic!("Expected Not filter"),
        }
    }

    // --- filter_implies() tests ---

    #[test]
    fn filter_implies_exact_match() {
        let condition = parse_filter("brand:Apple").unwrap();
        let search = parse_filter("brand:Apple").unwrap();
        assert!(filter_implies(&condition, &search));
    }

    #[test]
    fn filter_implies_condition_subset_of_search_different_attrs() {
        // condition: brand:Apple, search: brand:Apple AND category:Phone
        // Extra attribute (category) is irrelevant → match
        let condition = parse_filter("brand:Apple").unwrap();
        let search = parse_filter("brand:Apple AND category:Phone").unwrap();
        assert!(filter_implies(&condition, &search));
    }

    #[test]
    fn filter_implies_wrong_value_same_attr() {
        let condition = parse_filter("brand:Apple").unwrap();
        let search = parse_filter("brand:Samsung").unwrap();
        assert!(!filter_implies(&condition, &search));
    }

    #[test]
    fn filter_implies_no_search_filters_for_attr() {
        let condition = parse_filter("brand:Apple").unwrap();
        let search = parse_filter("category:Phone").unwrap();
        assert!(!filter_implies(&condition, &search));
    }

    #[test]
    fn filter_implies_extra_value_same_attr_mismatches() {
        // condition: brand:Apple, search: brand:Apple AND brand:Samsung
        // Extra value on SAME attribute → mismatch
        let condition = parse_filter("brand:Apple").unwrap();
        let search = parse_filter("brand:Apple AND brand:Samsung").unwrap();
        assert!(!filter_implies(&condition, &search));
    }

    #[test]
    fn filter_implies_multi_attr_condition() {
        // condition: brand:Apple AND category:Phone
        // search: brand:Apple AND category:Phone AND color:Black
        let condition = parse_filter("brand:Apple AND category:Phone").unwrap();
        let search = parse_filter("brand:Apple AND category:Phone AND color:Black").unwrap();
        assert!(filter_implies(&condition, &search));
    }

    #[test]
    fn filter_implies_multi_attr_condition_partial_miss() {
        // condition: brand:Apple AND category:Phone
        // search: brand:Apple (missing category)
        let condition = parse_filter("brand:Apple AND category:Phone").unwrap();
        let search = parse_filter("brand:Apple").unwrap();
        assert!(!filter_implies(&condition, &search));
    }

    #[test]
    fn filter_implies_condition_not_filter_is_unsupported() {
        let condition = parse_filter("NOT brand:Apple").unwrap();
        let search = parse_filter("brand:Apple").unwrap();
        assert!(!filter_implies(&condition, &search));
    }

    #[test]
    fn filter_implies_condition_numeric_filter_is_unsupported() {
        let condition = parse_filter("price > 100").unwrap();
        let search = parse_filter("price > 100").unwrap();
        assert!(!filter_implies(&condition, &search));
    }

    #[test]
    fn filter_implies_ignores_unsupported_search_attrs_not_in_condition() {
        let condition = parse_filter("brand:Apple").unwrap();
        let search = parse_filter("brand:Apple AND price > 100").unwrap();
        assert!(filter_implies(&condition, &search));
    }
}

#[cfg(test)]
mod nesting_tests {
    use super::*;

    #[test]
    fn filter_nesting_budget_bounds_groups_not_and_mixed_recursion() {
        for (open, close) in [("(", ")"), ("NOT ", ""), ("NOT (", ")")] {
            let allowed = format!(
                "{}scope:private{}",
                open.repeat(MAX_FILTER_NESTING),
                close.repeat(MAX_FILTER_NESTING)
            );
            assert!(parse_filter(&allowed).is_ok(), "at the limit: {open}");
            let refused = format!(
                "{}scope:private{}",
                open.repeat(MAX_FILTER_NESTING + 1),
                close.repeat(MAX_FILTER_NESTING + 1)
            );
            assert_eq!(
                parse_filter(&refused).unwrap_err(),
                format!("Filter nesting exceeds maximum of {MAX_FILTER_NESTING}")
            );
        }
        assert!(
            parse_filter(&"(".repeat(2000)).is_err(),
            "incomplete input is bounded too"
        );
    }

    #[test]
    fn filter_nesting_budget_does_not_count_quoted_parentheses_or_flat_clauses() {
        let quoted = format!(r#"scope:"{}{}""#, "(".repeat(2000), ")".repeat(2000));
        assert!(parse_filter(&quoted).is_ok());
        let flat = std::iter::repeat_n("scope:private", 1000)
            .collect::<Vec<_>>()
            .join(" OR ");
        assert!(parse_filter(&flat).is_ok());
    }
}

#[cfg(test)]
#[path = "filter_parser_grammar_tests.rs"]
mod grammar_tests;
