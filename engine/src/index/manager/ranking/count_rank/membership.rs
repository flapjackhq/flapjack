//! Outside counted ranges, test the same word lists and supported filters
//! directly. Each round owns forward-only cursors; numeric ranges read columns,
//! never construct a range scorer or rescan a prefix on each round.
use super::TagState;
use super::{ListCursor, SEEK_UNITS};
use crate::types::{FieldValue, Filter};
use std::sync::Arc;
use tantivy::columnar::DynamicColumn;
use tantivy::postings::TermInfo;
use tantivy::query::{AllQuery, BooleanQuery, Occur, Query, RangeQuery, TermQuery};
use tantivy::{DocId, InvertedIndexReader, SegmentReader};

#[cfg(test)]
thread_local! {
    /// Actual scalar membership attempts, including the attempt that exhausts
    /// its allowance. Tests reset this on their query thread.
    pub(crate) static PROBES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[derive(Clone)]
struct List {
    index: Arc<InvertedIndexReader>,
    info: TermInfo,
}
impl List {
    fn cursor(&self) -> ListCursor {
        ListCursor::new(Arc::clone(&self.index), self.info.clone())
    }
}

/// All sample-walk work, including failed membership tests and page fill.
#[derive(Default)]
pub(crate) struct Budget {
    pub limit: u64,
    pub spent: u64,
    pub columns: u64,
    pub ranked: u64,
}
impl Budget {
    pub fn charge(&mut self, units: u64) -> bool {
        if units > self.limit.saturating_sub(self.spent) {
            return false;
        }
        self.spent += units;
        true
    }
}

#[derive(Clone)]
struct Numeric {
    columns: Vec<DynamicColumn>,
    min: Option<(f64, bool)>,
    max: Option<(f64, bool)>,
}
impl Numeric {
    fn scan(
        &self,
        mut values: impl Iterator<Item = f64>,
        floating: bool,
        budget: &mut Budget,
    ) -> Option<bool> {
        loop {
            if !budget.charge(1) {
                return None;
            }
            budget.columns += 1;
            let Some(v) = values.next() else {
                return Some(false);
            };
            // Tantivy's float ranges compare monotonic encoded values. In
            // particular -0 sorts below +0 in a floating column; integer
            // columns use numeric comparison after bound interpolation.
            let cmp = |b: f64| {
                if floating {
                    v.total_cmp(&b)
                } else {
                    v.partial_cmp(&b).expect("finite numeric column")
                }
            };
            if self
                .min
                .is_none_or(|(lo, inc)| cmp(lo).is_gt() || inc && cmp(lo).is_eq())
                && self
                    .max
                    .is_none_or(|(hi, inc)| cmp(hi).is_lt() || inc && cmp(hi).is_eq())
            {
                return Some(true);
            }
        }
    }
    fn matches(&self, doc: DocId, budget: &mut Budget) -> Option<bool> {
        for column in &self.columns {
            let found = match column {
                DynamicColumn::I64(c) => {
                    self.scan(c.values_for_doc(doc).map(|v| v as f64), false, budget)
                }
                DynamicColumn::U64(c) => {
                    self.scan(c.values_for_doc(doc).map(|v| v as f64), false, budget)
                }
                DynamicColumn::F64(c) => self.scan(c.values_for_doc(doc), true, budget),
                _ => Some(false),
            }?;
            if found {
                return Some(true);
            }
        }
        Some(false)
    }
}

pub(crate) struct Membership {
    impossible: bool,
    words: Vec<Vec<List>>,
    terms: Vec<List>,
    numeric: Vec<Numeric>,
}
pub(crate) struct Round {
    impossible: bool,
    words: Vec<Vec<ListCursor>>,
    terms: Vec<ListCursor>,
    numeric: Vec<Numeric>,
}
impl Membership {
    /// Startup allocation for one scalar membership test. Arrays may consume
    /// more reads; the actual budget still charges each value and stops them.
    pub fn probe_work(&self) -> u64 {
        let lists = self.terms.len() + self.words.iter().map(Vec::len).sum::<usize>();
        let columns: usize = self.numeric.iter().map(|n| n.columns.len()).sum();
        lists as u64 * SEEK_UNITS + 2 * columns as u64
    }

    pub fn open(
        states: &[Arc<TagState>],
        reader: &SegmentReader,
        filters: &[&dyn Query],
        raw: Option<&Filter>,
    ) -> tantivy::Result<Option<Self>> {
        let mut ranges = Vec::new();
        if !raw.is_none_or(|f| numeric_specs(f, &mut ranges)) {
            return Ok(None);
        }
        let mut terms = Vec::new();
        let mut range_count = 0;
        for query in filters {
            if !leaves(*query, &mut terms, &mut range_count) {
                return Ok(None);
            }
        }
        if range_count != ranges.len() {
            return Ok(None);
        }
        let mut numeric = Vec::new();
        for (field, min, max) in ranges {
            let fast = reader.fast_fields();
            let name = format!("_json_filter.{field}");
            if !fast.dynamic_subpath_column_handles(&name)?.is_empty() {
                return Ok(None);
            }
            let mut columns = Vec::new();
            for handle in fast.dynamic_column_handles(&name)? {
                let col = handle.open()?;
                const EXACT: f64 = ((1u64 << 53) - 1) as f64;
                let safe = match &col {
                    DynamicColumn::I64(c) => {
                        (c.values.min_value() as f64).abs() <= EXACT
                            && (c.values.max_value() as f64).abs() <= EXACT
                    }
                    DynamicColumn::U64(c) => c.values.max_value() <= ((1u64 << 53) - 1),
                    _ => true,
                };
                if !safe {
                    return Ok(None);
                }
                columns.push(col);
            }
            numeric.push(Numeric { columns, min, max });
        }
        let mut term_lists = Vec::new();
        let mut impossible = false;
        for term in terms {
            let index = reader.inverted_index(term.field())?;
            let Some(info) = index.get_term_info(&term)? else {
                impossible = true;
                continue;
            };
            term_lists.push(List { index, info });
        }
        let mut words = Vec::new();
        for state in states {
            let Some(planned) = state.planned_lists(reader) else {
                return Ok(None);
            };
            let search = reader.inverted_index(state.spec.search_field)?;
            let exact = reader.inverted_index(state.spec.exact_field)?;
            words.push(
                planned
                    .into_iter()
                    .filter(|(_, _, _, label)| !*label)
                    .map(|(on_search, info, _, _)| List {
                        index: Arc::clone(if on_search { &search } else { &exact }),
                        info,
                    })
                    .collect(),
            );
        }
        impossible |= words.iter().any(Vec::is_empty);
        Ok(Some(Self {
            impossible,
            words,
            terms: term_lists,
            numeric,
        }))
    }
    pub fn round(&self) -> Round {
        Round {
            impossible: self.impossible,
            words: self
                .words
                .iter()
                .map(|word| word.iter().map(List::cursor).collect())
                .collect(),
            terms: self.terms.iter().map(List::cursor).collect(),
            numeric: self.numeric.clone(),
        }
    }
}
impl Round {
    pub fn matches(&mut self, doc: DocId, budget: &mut Budget) -> tantivy::Result<Option<bool>> {
        #[cfg(test)]
        PROBES.with(|probes| probes.set(probes.get() + 1));
        if self.impossible {
            return Ok(Some(false));
        }
        // Cheap range rejection precedes posting-list seeks. A reversed static
        // order may walk a large nonmatching prefix of the filter column.
        for range in &self.numeric {
            match range.matches(doc, budget) {
                Some(true) => {}
                other => return Ok(other),
            }
        }
        let mut entries = 0;
        for term in &mut self.terms {
            if !budget.charge(SEEK_UNITS) {
                return Ok(None);
            }
            if !term.contains(doc, &mut entries)? {
                return Ok(Some(false));
            }
        }
        for word in &mut self.words {
            let mut found = false;
            for list in word {
                if !budget.charge(SEEK_UNITS) {
                    return Ok(None);
                }
                if list.contains(doc, &mut entries)? {
                    found = true;
                    break;
                }
            }
            if !found {
                return Ok(Some(false));
            }
        }
        Ok(Some(true))
    }
}

fn leaves(query: &dyn Query, terms: &mut Vec<tantivy::Term>, ranges: &mut usize) -> bool {
    if let Some(term) = query.downcast_ref::<TermQuery>() {
        terms.push(term.term().clone());
        return true;
    }
    if query.is::<RangeQuery>() {
        *ranges += 1;
        return true;
    }
    if query.is::<AllQuery>() {
        return true;
    }
    query.downcast_ref::<BooleanQuery>().is_some_and(|q| {
        q.clauses()
            .iter()
            .all(|(occur, q)| *occur == Occur::Must && leaves(q.as_ref(), terms, ranges))
    })
}

type NumericSpec = (String, Option<(f64, bool)>, Option<(f64, bool)>);
fn number(value: &FieldValue) -> Option<f64> {
    match value {
        FieldValue::Integer(v) if v.unsigned_abs() < (1u64 << 53) => Some(*v as f64),
        FieldValue::Float(v) if v.is_finite() => Some(if *v == 0.0 { 0.0 } else { *v }),
        _ => None,
    }
}
fn numeric_specs(filter: &Filter, ranges: &mut Vec<NumericSpec>) -> bool {
    let spec = match filter {
        Filter::Equals { field, value }
            if matches!(value, FieldValue::Integer(_) | FieldValue::Float(_)) =>
        {
            number(value).map(|v| (field, Some((v, true)), Some((v, true))))
        }
        Filter::Equals { .. } => return true,
        Filter::And(filters) => return filters.iter().all(|f| numeric_specs(f, ranges)),
        Filter::Range { field, min, max } if min.is_finite() && max.is_finite() => Some((
            field,
            Some((if *min == 0.0 { 0.0 } else { *min }, true)),
            Some((if *max == 0.0 { 0.0 } else { *max }, true)),
        )),
        Filter::GreaterThan { field, value } => {
            number(value).map(|v| (field, Some((v, false)), None))
        }
        Filter::GreaterThanOrEqual { field, value } => {
            number(value).map(|v| (field, Some((v, true)), None))
        }
        Filter::LessThan { field, value } => number(value).map(|v| (field, None, Some((v, false)))),
        Filter::LessThanOrEqual { field, value } => {
            number(value).map(|v| (field, None, Some((v, true))))
        }
        _ => return false,
    };
    match spec {
        Some((field, min, max)) => {
            ranges.push((field.clone(), min, max));
            true
        }
        None => false,
    }
}
