//! Stub summary for filter.rs.
use super::numeric_filter::{NumericPredicate, NumericQuery};
use crate::error::Result;
use crate::index::settings::IndexSettings;
use crate::types::Filter;
use tantivy::query::{AllQuery, BooleanQuery, Occur, Query};
use tantivy::schema::Schema;

pub struct FilterCompiler {
    json_filter_field: tantivy::schema::Field,
    query_parser: tantivy::query::QueryParser,
    /// Whether the schema has the `_facets` field that long string values are
    /// matched against by their cut facet value.
    has_facets_field: bool,
}

impl FilterCompiler {
    pub fn new(schema: Schema) -> Self {
        let json_filter_field = schema
            .get_field("_json_filter")
            .expect("_json_filter field must exist in schema");

        let has_facets_field = schema.get_field("_facets").is_ok();
        let query_parser = tantivy::query::QueryParser::new(
            schema,
            vec![json_filter_field],
            tantivy::tokenizer::TokenizerManager::default(),
        );

        FilterCompiler {
            json_filter_field,
            query_parser,
            has_facets_field,
        }
    }

    const MAX_FILTER_DEPTH: usize = 10;
    const MAX_BOOLEAN_CLAUSES: usize = 1000;

    /// Allow only identifier-like JSON filter paths so user-controlled field names
    /// cannot inject Tantivy query syntax into `_json_filter.<field>:...`.
    /// Each dot-separated part must be non-empty.
    fn json_filter_field_path(&self, field: &str) -> Result<String> {
        if field.is_empty()
            || !field
                .split('.')
                .all(|segment| !segment.is_empty() && Self::is_safe_field_segment(segment))
        {
            return Err(crate::error::FlapjackError::InvalidQuery(format!(
                "Invalid filter field '{}'",
                field
            )));
        }

        Ok(format!("_json_filter.{}", field))
    }

    /// Letters and digits in any script, `_` and `-`. None is Tantivy query syntax in
    /// a field name; Tantivy refuses `-` only as a name's first character, and the
    /// name built here always starts with `_json_filter.`.
    fn is_safe_field_segment(segment: &str) -> bool {
        segment
            .chars()
            .all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '-')
    }

    fn escape_quoted_query_value(value: &str) -> String {
        value.replace('\\', "\\\\").replace('"', "\\\"")
    }

    fn is_safe_bare_text_char(ch: char) -> bool {
        ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')
    }

    /// Compile a `Filter` tree into a Tantivy query, enforcing clause-count and
    /// nesting-depth limits. Falls back to facet-only validation when available.
    pub fn compile(
        &self,
        filter: &Filter,
        settings: Option<&IndexSettings>,
    ) -> Result<Box<dyn Query>> {
        self.compile_with_validation(filter, settings, false)
    }

    /// Compile every path and structural limit before facet availability can
    /// return no matches. Exact operations use this before admitting a task.
    pub fn compile_exact(
        &self,
        filter: &Filter,
        settings: Option<&IndexSettings>,
    ) -> Result<Box<dyn Query>> {
        self.compile_with_validation(filter, settings, true)
    }

    fn compile_with_validation(
        &self,
        filter: &Filter,
        settings: Option<&IndexSettings>,
        validate_all: bool,
    ) -> Result<Box<dyn Query>> {
        let clause_count = self.count_clauses(filter);
        if clause_count > Self::MAX_BOOLEAN_CLAUSES {
            return Err(crate::error::FlapjackError::InvalidQuery(format!(
                "Filter has {} clauses, exceeds maximum {}",
                clause_count,
                Self::MAX_BOOLEAN_CLAUSES
            )));
        }

        // An index without saved settings still filters on `objectID` and `_tags`.
        let no_settings;
        let settings = match settings {
            Some(settings) => settings,
            None => {
                no_settings = IndexSettings::default();
                &no_settings
            }
        };
        let available = self.is_valid_for_facet_set(filter, settings);
        if !validate_all && !available {
            return Ok(Box::new(tantivy::query::EmptyQuery));
        }
        let query = if self.has_not(filter) {
            self.compile_with_hybrid(filter, 0)?
        } else if Self::has_numeric_predicate(filter) {
            self.compile_tree(filter, 0, false)?
        } else {
            let query_string = self.to_query_string(filter)?;
            self.query_parser
                .parse_query(&query_string)
                .map_err(|e| crate::error::FlapjackError::InvalidQuery(e.to_string()))?
        };
        if !available {
            return Ok(Box::new(tantivy::query::EmptyQuery));
        }
        Ok(query)
    }

    /// Check that every text-equality field in the filter tree is covered by
    /// `attributesForFaceting` (`IndexSettings::facet_covers`); numeric and range
    /// filters are always valid.
    fn is_valid_for_facet_set(&self, filter: &Filter, settings: &IndexSettings) -> bool {
        match filter {
            Filter::Equals { field, value } => {
                if matches!(value, crate::types::FieldValue::Text(_)) {
                    settings.facet_covers(field)
                } else {
                    true
                }
            }
            Filter::And(filters) | Filter::Or(filters) => filters
                .iter()
                .all(|f| self.is_valid_for_facet_set(f, settings)),
            Filter::Not(inner) => self.is_valid_for_facet_set(inner, settings),
            _ => true,
        }
    }

    fn has_not(&self, filter: &Filter) -> bool {
        match filter {
            Filter::Not(_)
            | Filter::NotEquals { .. }
            | Filter::DecimalComparison {
                operator: crate::types::NumericOperator::NotEqual,
                ..
            }
            | Filter::UnsignedComparison {
                operator: crate::types::NumericOperator::NotEqual,
                ..
            } => true,
            Filter::And(filters) | Filter::Or(filters) => filters.iter().any(|f| self.has_not(f)),
            _ => false,
        }
    }

    fn has_numeric_predicate(filter: &Filter) -> bool {
        match filter {
            _ if NumericPredicate::from_filter(filter).is_some() => true,
            Filter::And(values) | Filter::Or(values) => {
                values.iter().any(Self::has_numeric_predicate)
            }
            Filter::Not(inner) => Self::has_numeric_predicate(inner),
            _ => false,
        }
    }

    /// Serialize a `Filter` tree into a Tantivy query string, quoting text values
    /// that contain spaces or special characters.
    fn to_query_string(&self, filter: &Filter) -> Result<String> {
        match filter {
            Filter::Equals { field, value } => self.equals_query_string_for_value(field, value),
            Filter::NumericInterval { .. }
            | Filter::UnsignedComparison { .. }
            | Filter::DecimalComparison { .. } => Err(crate::error::FlapjackError::InvalidQuery(
                "Numeric intervals require typed compilation".into(),
            )),
            Filter::Range { field, min, max } => Ok(format!(
                "{}:[{} TO {}]",
                self.json_filter_field_path(field)?,
                min,
                max
            )),
            // Retained for query-string formatting; numeric execution uses typed bounds.
            Filter::GreaterThan { field, value } => Ok(format!(
                "{}:{{{} TO *]",
                self.json_filter_field_path(field)?,
                self.format_range_value(value)?
            )),
            Filter::GreaterThanOrEqual { field, value } => Ok(format!(
                "{}:[{} TO *]",
                self.json_filter_field_path(field)?,
                self.format_range_value(value)?
            )),
            Filter::LessThan { field, value } => Ok(format!(
                "{}:[* TO {}}}",
                self.json_filter_field_path(field)?,
                self.format_range_value(value)?
            )),
            Filter::LessThanOrEqual { field, value } => Ok(format!(
                "{}:[* TO {}]",
                self.json_filter_field_path(field)?,
                self.format_range_value(value)?
            )),
            Filter::And(filters) => {
                let parts: Result<Vec<_>> =
                    filters.iter().map(|f| self.to_query_string(f)).collect();
                Ok(format!("({})", parts?.join(" AND ")))
            }
            Filter::Or(filters) => {
                let parts: Result<Vec<_>> =
                    filters.iter().map(|f| self.to_query_string(f)).collect();
                Ok(format!("({})", parts?.join(" OR ")))
            }
            Filter::Not(_) | Filter::NotEquals { .. } => {
                Err(crate::error::FlapjackError::InvalidQuery(
                    "NOT filters must use hybrid compilation".to_string(),
                ))
            }
        }
    }

    fn format_value(&self, value: &crate::types::FieldValue) -> Result<String> {
        match value {
            crate::types::FieldValue::Null => Err(crate::error::FlapjackError::InvalidQuery(
                "Null values cannot be used in filters directly".to_string(),
            )),
            crate::types::FieldValue::Object(_) => Err(crate::error::FlapjackError::InvalidQuery(
                "Object values cannot be used in filters directly".to_string(),
            )),
            crate::types::FieldValue::Array(_) => Err(crate::error::FlapjackError::InvalidQuery(
                "Array values cannot be used in filters directly".to_string(),
            )),
            crate::types::FieldValue::Bool(b) => Ok(b.to_string()),
            crate::types::FieldValue::Text(s) => Ok(self.format_text_value(s)),
            crate::types::FieldValue::Integer(i) => Ok(i.to_string()),
            crate::types::FieldValue::Float(f) => Ok(f.to_string()),
            crate::types::FieldValue::Date(d) => Ok(d.to_string()),
            crate::types::FieldValue::Facet(s) => Ok(self.format_facet_value(s)),
        }
    }

    /// TODO: Document FilterCompiler.equals_query_string_for_value.
    fn equals_query_string_for_value(
        &self,
        field: &str,
        value: &crate::types::FieldValue,
    ) -> Result<String> {
        let field_path = self.json_filter_field_path(field)?;
        match value {
            crate::types::FieldValue::Integer(i) => Ok(format!("{}:[{} TO {}]", field_path, i, i)),
            crate::types::FieldValue::Float(f) => Ok(format!("{}:[{} TO {}]", field_path, f, f)),
            crate::types::FieldValue::Date(d) => Ok(format!("{}:[{} TO {}]", field_path, d, d)),
            crate::types::FieldValue::Text(s) | crate::types::FieldValue::Facet(s)
                if self.has_facets_field
                    && crate::index::facet_translation::reaches_facet_cut(s) =>
            {
                // Facet values are cut to 1,000 characters, and a refinement
                // sends back the cut value the facet list showed. The record
                // field keeps the full text, so match either the full text or
                // the facet term the value is indexed under (built by the same
                // function indexing uses). Records whose values share those
                // first 1,000 characters share the facet value and match alike.
                let formatted = self.format_value(value)?;
                let facet_path = crate::index::facet_translation::facet_value_path(field, s);
                Ok(format!(
                    "({}:{} OR _facets:\"{}\")",
                    field_path,
                    formatted,
                    Self::escape_quoted_query_value(&facet_path)
                ))
            }
            _ => {
                let formatted = self.format_value(value)?;
                Ok(format!("{}:{}", field_path, formatted))
            }
        }
    }

    fn format_text_value(&self, value: &str) -> String {
        if !value.starts_with('-') && value.chars().all(Self::is_safe_bare_text_char) {
            value.to_string()
        } else {
            format!("\"{}\"", Self::escape_quoted_query_value(value))
        }
    }

    fn format_facet_value(&self, value: &str) -> String {
        format!("\"{}\"", Self::escape_quoted_query_value(value))
    }

    fn format_range_value(&self, value: &crate::types::FieldValue) -> Result<String> {
        match value {
            crate::types::FieldValue::Integer(i) => Ok(i.to_string()),
            crate::types::FieldValue::Float(f) => Ok(f.to_string()),
            crate::types::FieldValue::Date(d) => Ok(d.to_string()),
            _ => Err(crate::error::FlapjackError::InvalidQuery(
                "Range queries only support numeric/date values".to_string(),
            )),
        }
    }

    /// Recursively count the total number of leaf clauses in a filter tree
    /// for enforcement against `MAX_BOOLEAN_CLAUSES`.
    fn count_clauses(&self, filter: &Filter) -> usize {
        fn count_recursive(filter: &Filter) -> usize {
            match filter {
                Filter::Equals { .. }
                | Filter::NotEquals { .. }
                | Filter::GreaterThan { .. }
                | Filter::GreaterThanOrEqual { .. }
                | Filter::LessThan { .. }
                | Filter::LessThanOrEqual { .. }
                | Filter::Range { .. }
                | Filter::NumericInterval { .. }
                | Filter::UnsignedComparison { .. }
                | Filter::DecimalComparison { .. } => 1,
                Filter::Not(inner) => count_recursive(inner),
                Filter::And(filters) | Filter::Or(filters) => {
                    filters.iter().map(count_recursive).sum()
                }
            }
        }
        count_recursive(filter)
    }

    /// Recursively compile a filter tree into Tantivy boolean queries, enforcing
    /// `MAX_FILTER_DEPTH` and mapping each leaf/combinator to the appropriate query type.
    fn compile_with_hybrid(&self, filter: &Filter, depth: usize) -> Result<Box<dyn Query>> {
        self.compile_tree(filter, depth, true)
    }

    fn compile_tree(
        &self,
        filter: &Filter,
        depth: usize,
        enforce_depth: bool,
    ) -> Result<Box<dyn Query>> {
        if enforce_depth && depth > Self::MAX_FILTER_DEPTH {
            return Err(crate::error::FlapjackError::InvalidQuery(format!(
                "Filter nesting exceeds {} levels",
                Self::MAX_FILTER_DEPTH
            )));
        }

        if let Some((field, predicate, negative)) = NumericPredicate::from_filter(filter) {
            self.json_filter_field_path(field)?;
            if !predicate.is_finite() {
                return Err(crate::error::FlapjackError::InvalidQuery(
                    "Numeric bounds must be finite".into(),
                ));
            }
            let query = Box::new(NumericQuery::new(self.json_filter_field, field, predicate))
                as Box<dyn Query>;
            return Ok(if negative {
                Box::new(BooleanQuery::new(vec![
                    (Occur::Must, Box::new(AllQuery)),
                    (Occur::MustNot, query),
                ]))
            } else {
                query
            });
        }
        match filter {
            Filter::Not(inner) => {
                let inner_query = self.compile_tree(inner, depth + 1, enforce_depth)?;
                Ok(Box::new(BooleanQuery::new(vec![
                    (Occur::Must, Box::new(AllQuery) as Box<dyn Query>),
                    (Occur::MustNot, inner_query),
                ])))
            }
            Filter::NotEquals { field, value } => {
                let equals_str = self.equals_query_string_for_value(field, value)?;
                let equals_query = self
                    .query_parser
                    .parse_query(&equals_str)
                    .map_err(|e| crate::error::FlapjackError::InvalidQuery(e.to_string()))?;
                Ok(Box::new(BooleanQuery::new(vec![
                    (Occur::Must, Box::new(AllQuery) as Box<dyn Query>),
                    (Occur::MustNot, equals_query),
                ])))
            }
            Filter::And(filters) => {
                let mut subqueries = Vec::new();
                for f in filters {
                    subqueries.push((Occur::Must, self.compile_tree(f, depth + 1, enforce_depth)?));
                }
                Ok(Box::new(BooleanQuery::new(subqueries)))
            }
            Filter::Or(filters) => {
                let mut subqueries = Vec::new();
                for f in filters {
                    subqueries.push((
                        Occur::Should,
                        self.compile_tree(f, depth + 1, enforce_depth)?,
                    ));
                }
                Ok(Box::new(BooleanQuery::new(subqueries)))
            }
            _ => {
                let query_str = self.to_query_string(filter)?;
                self.query_parser
                    .parse_query(&query_str)
                    .map_err(|e| crate::error::FlapjackError::InvalidQuery(e.to_string()))
            }
        }
    }
}

#[cfg(test)]
#[path = "filter_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "filter_edge_tests.rs"]
mod edge_tests;

#[cfg(test)]
mod security_tests {
    use super::*;
    use crate::error::FlapjackError;
    use crate::index::schema::SchemaBuilder;
    use crate::types::FieldValue;

    fn make_compiler() -> FilterCompiler {
        let schema = SchemaBuilder::new().build();
        FilterCompiler::new(schema.to_tantivy())
    }

    #[test]
    fn invalid_filter_field_is_rejected_before_query_string_build() {
        let compiler = make_compiler();
        let filter = Filter::Equals {
            field: "category:admin".into(),
            value: FieldValue::Text("books".into()),
        };

        match compiler.to_query_string(&filter) {
            Err(FlapjackError::InvalidQuery(message)) => {
                assert!(message.contains("Invalid filter field"));
            }
            other => panic!("expected InvalidQuery, got {other:?}"),
        }
    }

    /// TODO: Document quoted_filter_values_escape_backslashes_and_quotes.
    #[test]
    fn quoted_filter_values_escape_backslashes_and_quotes() {
        let compiler = make_compiler();

        assert_eq!(
            compiler
                .format_value(&FieldValue::Text("promo\\bundle\"today".into()))
                .unwrap(),
            "\"promo\\\\bundle\\\"today\""
        );
        assert_eq!(
            compiler
                .format_value(&FieldValue::Facet("brand\\\"name".into()))
                .unwrap(),
            "\"brand\\\\\\\"name\""
        );
    }

    #[test]
    fn bool_filter_values_serialize_without_quotes() {
        let compiler = make_compiler();
        let filter = Filter::Equals {
            field: "featured".into(),
            value: FieldValue::Bool(true),
        };

        assert_eq!(
            compiler.to_query_string(&filter).unwrap(),
            "_json_filter.featured:true"
        );
    }
}

#[cfg(test)]
#[path = "numeric_bounds_tests.rs"]
mod numeric_bounds_tests;

#[cfg(test)]
#[path = "numeric_decimal_tests.rs"]
mod numeric_decimal_tests;
