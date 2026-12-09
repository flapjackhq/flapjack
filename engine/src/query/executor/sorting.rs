//! Global field ordering using exact numeric keys and bounded per-segment windows.
use super::distinct::{group_count, DistinctGroups};
use super::facet_collector::{PreparedFacetCollector, PreparedFacetCounts};
use super::metrics::{QueryExecutionPath, QueryPhase};
use super::QueryExecutor;
use crate::error::Result;
use crate::types::{ScoredDocument, SearchResult, Sort, SortOrder};
use std::sync::Arc;
use tantivy::collector::Count;
use tantivy::query::Query as TantivyQuery;
use tantivy::Searcher;

/// Groups field-sort and pagination parameters for `execute_pure_sort_internal`.
pub(crate) struct SortExecutionParams<'a> {
    pub field: &'a str,
    pub order: &'a SortOrder,
    pub limit: usize,
    pub offset: usize,
}

impl QueryExecutor {
    /// Apply the query and filter, then order all matching records by relevance or the requested field.
    pub fn execute_with_sort(
        &self,
        searcher: &Searcher,
        query: Box<dyn TantivyQuery>,
        filter: Option<&crate::types::Filter>,
        sort: Option<&Sort>,
        limit: usize,
        has_text_query: bool,
    ) -> Result<SearchResult> {
        let execution_path = match sort {
            None | Some(Sort::ByRelevance) => QueryExecutionPath::Relevance,
            Some(Sort::ByField { .. } | Sort::ByFields { .. }) if has_text_query => {
                QueryExecutionPath::SortFallback
            }
            Some(Sort::ByField { .. } | Sort::ByFields { .. }) => QueryExecutionPath::SortFast,
        };
        let _phase_guard = self.begin_phase_report(searcher, execution_path);
        (|| {
            let expanded_query = self.expand_short_query_with_searcher(query, searcher)?;
            let prepare_started_at = std::time::Instant::now();
            let final_query = self.apply_filter(expanded_query, filter)?;
            self.observe_phase(QueryPhase::Prepare, prepare_started_at);

            let (documents, total) = match sort {
                None | Some(Sort::ByRelevance) => {
                    self.execute_relevance_sort(searcher, final_query, limit, 0, None)?
                }
                Some(Sort::ByField { field, order }) => {
                    if has_text_query {
                        self.execute_relevance_first_sort(
                            searcher,
                            final_query,
                            field,
                            order,
                            limit,
                            0,
                        )?
                    } else {
                        self.execute_pure_sort_fast(searcher, final_query, field, order, limit, 0)?
                    }
                }
                Some(Sort::ByFields { fields }) => {
                    let (documents, total, _) = self.execute_exact_field_sort(
                        searcher,
                        final_query,
                        fields.clone(),
                        (limit, 0),
                        None,
                        None,
                    )?;
                    (documents, total)
                }
            };

            Ok(self.build_result(documents, total))
        })()
    }

    /// Explicit field ordering is global, including when a text query supplies the matches.
    pub(crate) fn execute_relevance_first_sort(
        &self,
        searcher: &Searcher,
        query: Box<dyn TantivyQuery>,
        field: &str,
        order: &SortOrder,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<ScoredDocument>, usize)> {
        self.execute_pure_sort(searcher, query, field, order, limit, offset)
    }

    pub(crate) fn execute_pure_sort_fast(
        &self,
        searcher: &Searcher,
        query: Box<dyn TantivyQuery>,
        field: &str,
        order: &SortOrder,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<ScoredDocument>, usize)> {
        let (documents, total, _) = self.execute_pure_sort_internal(
            searcher,
            query,
            &SortExecutionParams {
                field,
                order,
                limit,
                offset,
            },
            None,
            None,
        )?;
        Ok((documents, total))
    }

    pub(crate) fn execute_pure_sort(
        &self,
        searcher: &Searcher,
        query: Box<dyn TantivyQuery>,
        field: &str,
        order: &SortOrder,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<ScoredDocument>, usize)> {
        self.execute_pure_sort_fast(searcher, query, field, order, limit, offset)
    }

    pub(crate) fn execute_pure_sort_internal(
        &self,
        searcher: &Searcher,
        query: Box<dyn TantivyQuery>,
        params: &SortExecutionParams<'_>,
        facets: Option<PreparedFacetCollector>,
        groups: Option<&Arc<DistinctGroups>>,
    ) -> Result<(Vec<ScoredDocument>, usize, PreparedFacetCounts)> {
        self.execute_exact_field_sort(
            searcher,
            query,
            vec![(params.field.to_string(), params.order.clone())],
            (params.limit, params.offset),
            facets,
            groups,
        )
    }

    /// Rank every matching key while retaining only the requested top window.
    pub(crate) fn execute_exact_field_sort(
        &self,
        searcher: &Searcher,
        query: Box<dyn TantivyQuery>,
        fields: Vec<(String, SortOrder)>,
        (limit, offset): (usize, usize),
        facets: Option<PreparedFacetCollector>,
        groups: Option<&Arc<DistinctGroups>>,
    ) -> Result<(Vec<ScoredDocument>, usize, PreparedFacetCounts)> {
        let prepare_started_at = std::time::Instant::now();
        for (name, _) in &fields {
            let path = if name == "objectID" {
                "_id".to_string()
            } else {
                format!("_json_filter.{name}")
            };
            for segment in searcher.segment_readers() {
                if segment.fast_fields().u64_lenient(&path)?.is_none() {
                    self.set_execution_path(QueryExecutionPath::SortFallback);
                }
            }
        }
        let window = limit.saturating_add(offset);
        let backward_page = self.query_text.trim().is_empty()
            && groups.is_none()
            && matches!(fields.as_slice(), [(name, SortOrder::Desc)] if name == "objectID")
            && super::ranking::is_all_matches(query.as_ref());
        let collector = super::field_sort_collector::FieldSortCollector::new(
            fields,
            window,
            self.tantivy_schema.get_field("_json_filter")?,
        )
        .grouped(groups.cloned());
        self.observe_phase(QueryPhase::Prepare, prepare_started_at);
        let collect_started_at = std::time::Instant::now();
        let counted = group_count(groups, searcher);
        let page = if backward_page {
            super::object_id_page::backward(searcher, window)?
        } else {
            None
        };
        let (records, top_docs, facets, grouped, candidates) = if let Some(page) = page {
            let (records, facets) = match facets {
                Some(facets) => self.search_bounded(searcher, query.as_ref(), &(Count, facets))?,
                None => (searcher.num_docs() as usize, PreparedFacetCounts::default()),
            };
            (records, page.hits, facets, None, page.candidates)
        } else if let Some(facets) = facets {
            let (records, docs, facets, grouped) = self.search_bounded(
                searcher,
                query.as_ref(),
                &(Count, collector, facets, counted),
            )?;
            (records, docs, facets, grouped, records)
        } else {
            let (records, docs, grouped) =
                self.search_bounded(searcher, query.as_ref(), &(Count, collector, counted))?;
            (
                records,
                docs,
                PreparedFacetCounts::default(),
                grouped,
                records,
            )
        };
        self.observe_phase(QueryPhase::Collect, collect_started_at);
        self.set_matched_docs(records);
        self.set_candidates_collected(candidates);
        let total = grouped.unwrap_or(records);
        let rank_started_at = std::time::Instant::now();
        let page = top_docs.into_iter().skip(offset).take(limit).collect();
        self.observe_phase(QueryPhase::Rank, rank_started_at);
        let fetch_started_at = std::time::Instant::now();
        let documents = self.reconstruct_documents(searcher, page)?;
        self.observe_phase(QueryPhase::Fetch, fetch_started_at);
        Ok((documents, total, facets))
    }
}

#[derive(Debug, Clone)]
pub(crate) enum SortValue {
    Integer(i64),
    Unsigned(u64),
    Float(f64),
    Text(String),
    Missing,
}

impl PartialEq for SortValue {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}
impl Eq for SortValue {}

impl PartialOrd for SortValue {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl SortValue {
    pub(super) fn from_json(json: &tantivy::schema::OwnedValue, field_path: &str) -> SortValue {
        let parts: Vec<&str> = field_path.split('.').collect();
        let force_string = field_path == "objectID";
        Self::extract_nested_value(json, &parts, force_string)
    }

    /// Recursively traverse a dot-separated field path through nested JSON objects, returning the final value converted to SortValue. If force_string is true, convert numeric values to text strings.
    fn extract_nested_value(
        value: &tantivy::schema::OwnedValue,
        path: &[&str],
        force_string: bool,
    ) -> SortValue {
        if path.is_empty() {
            return match value {
                tantivy::schema::OwnedValue::I64(i) => {
                    if force_string {
                        SortValue::Text(i.to_string())
                    } else {
                        SortValue::Integer(*i)
                    }
                }
                tantivy::schema::OwnedValue::U64(u) => {
                    if force_string {
                        SortValue::Text(u.to_string())
                    } else {
                        SortValue::Unsigned(*u)
                    }
                }
                tantivy::schema::OwnedValue::F64(f) => SortValue::Float(*f),
                tantivy::schema::OwnedValue::Str(s) => {
                    if force_string {
                        SortValue::Text(s.clone())
                    } else if let Ok(i) = s.parse::<i64>() {
                        SortValue::Integer(i)
                    } else {
                        SortValue::Text(s.clone())
                    }
                }
                tantivy::schema::OwnedValue::Date(dt) => {
                    SortValue::Integer(dt.into_timestamp_secs())
                }
                _ => SortValue::Missing,
            };
        }

        match value {
            tantivy::schema::OwnedValue::Object(pairs) => {
                for (key, val) in pairs {
                    if key == path[0] {
                        return Self::extract_nested_value(val, &path[1..], force_string);
                    }
                }
                SortValue::Missing
            }
            _ => SortValue::Missing,
        }
    }
}

fn compare_integer_float(integer: i64, float: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    if float < i64::MIN as f64 {
        return Ordering::Greater;
    }
    if float >= 9_223_372_036_854_775_808.0 || float.is_nan() {
        return Ordering::Less;
    }
    integer.cmp(&(float as i64)).then_with(|| {
        0.0_f64
            .partial_cmp(&float.fract())
            .unwrap_or(Ordering::Equal)
    })
}
fn compare_unsigned_float(integer: u64, float: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    if float < 0.0 {
        return Ordering::Greater;
    }
    if float >= 18_446_744_073_709_551_616.0 || float.is_nan() {
        return Ordering::Less;
    }
    integer.cmp(&(float as u64)).then_with(|| {
        0.0_f64
            .partial_cmp(&float.fract())
            .unwrap_or(Ordering::Equal)
    })
}
impl Ord for SortValue {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (Self::Missing, Self::Missing) => Ordering::Equal,
            (Self::Missing, _) => Ordering::Less,
            (_, Self::Missing) => Ordering::Greater,
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
            (Self::Text(_), _) => Ordering::Greater,
            (_, Self::Text(_)) => Ordering::Less,
            (Self::Integer(a), Self::Integer(b)) => a.cmp(b),
            (Self::Unsigned(a), Self::Unsigned(b)) => a.cmp(b),
            (Self::Float(a), Self::Float(b)) => a.partial_cmp(b).unwrap_or_else(|| {
                a.is_nan()
                    .cmp(&b.is_nan())
                    .then(a.to_bits().cmp(&b.to_bits()))
            }),
            (Self::Integer(a), Self::Unsigned(b)) => {
                if *a < 0 {
                    Ordering::Less
                } else {
                    (*a as u64).cmp(b)
                }
            }
            (Self::Unsigned(_), Self::Integer(_)) => other.cmp(self).reverse(),
            (Self::Integer(a), Self::Float(b)) => compare_integer_float(*a, *b),
            (Self::Unsigned(a), Self::Float(b)) => compare_unsigned_float(*a, *b),
            (Self::Float(_), _) => other.cmp(self).reverse(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SortValue;
    use std::cmp::Ordering;

    #[test]
    fn numeric_sort_mixed_values_compare_by_magnitude() {
        assert!(SortValue::Integer(2) > SortValue::Float(1.5));
        assert!(SortValue::Integer(1) < SortValue::Float(1.5));
        assert!(
            SortValue::Integer(9_007_199_254_740_993) > SortValue::Float(9_007_199_254_740_992.0)
        );
    }

    // --- SortValue::cmp (Ord) ---

    #[test]
    fn missing_equals_missing() {
        assert_eq!(SortValue::Missing.cmp(&SortValue::Missing), Ordering::Equal);
    }

    #[test]
    fn missing_less_than_anything() {
        assert_eq!(
            SortValue::Missing.cmp(&SortValue::Integer(0)),
            Ordering::Less
        );
        assert_eq!(
            SortValue::Missing.cmp(&SortValue::Float(0.0)),
            Ordering::Less
        );
        assert_eq!(
            SortValue::Missing.cmp(&SortValue::Text("a".into())),
            Ordering::Less
        );
    }

    #[test]
    fn anything_greater_than_missing() {
        assert_eq!(
            SortValue::Integer(0).cmp(&SortValue::Missing),
            Ordering::Greater
        );
        assert_eq!(
            SortValue::Float(0.0).cmp(&SortValue::Missing),
            Ordering::Greater
        );
        assert_eq!(
            SortValue::Text("a".into()).cmp(&SortValue::Missing),
            Ordering::Greater
        );
    }

    /// Verify that integer SortValues compare using standard numeric ordering.
    #[test]
    fn integer_ordering() {
        assert_eq!(
            SortValue::Integer(1).cmp(&SortValue::Integer(2)),
            Ordering::Less
        );
        assert_eq!(
            SortValue::Integer(5).cmp(&SortValue::Integer(5)),
            Ordering::Equal
        );
        assert_eq!(
            SortValue::Integer(10).cmp(&SortValue::Integer(3)),
            Ordering::Greater
        );
        assert_eq!(
            SortValue::Integer(-1).cmp(&SortValue::Integer(0)),
            Ordering::Less
        );
    }

    #[test]
    fn float_ordering() {
        assert_eq!(
            SortValue::Float(1.0).cmp(&SortValue::Float(2.0)),
            Ordering::Less
        );
        assert_eq!(
            SortValue::Float(2.5).cmp(&SortValue::Float(2.5)),
            Ordering::Equal
        );
        assert_eq!(
            SortValue::Float(5.0).cmp(&SortValue::Float(2.0)),
            Ordering::Greater
        );
    }

    #[test]
    fn text_ordering() {
        assert_eq!(
            SortValue::Text("apple".into()).cmp(&SortValue::Text("banana".into())),
            Ordering::Less
        );
        assert_eq!(
            SortValue::Text("z".into()).cmp(&SortValue::Text("a".into())),
            Ordering::Greater
        );
        assert_eq!(
            SortValue::Text("same".into()).cmp(&SortValue::Text("same".into())),
            Ordering::Equal
        );
    }

    /// Numeric variants compare by magnitude; text follows numbers.
    #[test]
    fn cross_type_ordering_uses_numeric_magnitude_before_text() {
        // Integer and float values share one numeric ordering.
        assert_eq!(
            SortValue::Integer(999).cmp(&SortValue::Float(0.0)),
            Ordering::Greater
        );
        assert_eq!(
            SortValue::Integer(999).cmp(&SortValue::Text("a".into())),
            Ordering::Less
        );
        assert_eq!(
            SortValue::Float(999.0).cmp(&SortValue::Text("a".into())),
            Ordering::Less
        );

        assert_eq!(
            SortValue::Float(0.0).cmp(&SortValue::Integer(999)),
            Ordering::Less
        );
        assert_eq!(
            SortValue::Text("a".into()).cmp(&SortValue::Integer(999)),
            Ordering::Greater
        );
        assert_eq!(
            SortValue::Text("a".into()).cmp(&SortValue::Float(999.0)),
            Ordering::Greater
        );
    }

    #[test]
    fn sort_value_partial_eq() {
        assert_eq!(SortValue::Integer(42), SortValue::Integer(42));
        assert_ne!(SortValue::Integer(42), SortValue::Integer(43));
        assert_eq!(SortValue::Text("hi".into()), SortValue::Text("hi".into()));
        assert_eq!(SortValue::Missing, SortValue::Missing);
    }

    /// Verify that Vec::sort respects the Ord implementation, placing Missing first, then Integer, Float, and Text in ascending order within a mixed vector.
    #[test]
    fn vec_sort_uses_ord() {
        let mut v = vec![
            SortValue::Text("b".into()),
            SortValue::Missing,
            SortValue::Integer(5),
            SortValue::Float(1.0),
        ];
        v.sort();
        assert_eq!(
            v,
            vec![
                SortValue::Missing,
                SortValue::Float(1.0),
                SortValue::Integer(5),
                SortValue::Text("b".into()),
            ]
        );
    }
}
