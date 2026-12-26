//! Outside counted ranges, test the same word lists and supported filters
//! directly. Each round owns forward-only cursors; numeric ranges read columns,
//! never construct a range scorer or rescan a prefix on each round.
use super::TagState;
use super::{ListCursor, SEEK_UNITS};
use crate::query::numeric_filter::{ColumnBounds, NumericPredicate, NumericQuery};
use crate::types::Filter;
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
    bounds: ColumnBounds,
}
impl Numeric {
    fn scan<T: PartialOrd>(
        mut values: impl Iterator<Item = T>,
        bounds: Option<(T, T)>,
        budget: &mut Budget,
    ) -> Option<bool> {
        let Some((lo, hi)) = bounds else {
            return Some(false);
        };
        loop {
            if !budget.charge(1) {
                return None;
            }
            budget.columns += 1;
            let Some(value) = values.next() else {
                return Some(false);
            };
            if lo <= value && value <= hi {
                return Some(true);
            }
        }
    }

    fn matches(&self, doc: DocId, budget: &mut Budget) -> Option<bool> {
        for column in &self.columns {
            let found = match column {
                DynamicColumn::I64(c) => Self::scan(c.values_for_doc(doc), self.bounds.i64, budget),
                DynamicColumn::U64(c) => Self::scan(c.values_for_doc(doc), self.bounds.u64, budget),
                DynamicColumn::F64(c) => Self::scan(c.values_for_doc(doc), self.bounds.f64, budget),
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
        for (field, predicate) in ranges {
            let fast = reader.fast_fields();
            let name = format!("_json_filter.{field}");
            if !fast.dynamic_subpath_column_handles(&name)?.is_empty() {
                return Ok(None);
            }
            let mut columns = Vec::new();
            for handle in fast.dynamic_column_handles(&name)? {
                let col = handle.open()?;
                columns.push(col);
            }
            numeric.push(Numeric {
                columns,
                bounds: predicate.columns(),
            });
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
    if query.is::<RangeQuery>() || query.is::<NumericQuery>() {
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

type NumericSpec = (String, NumericPredicate);
fn numeric_specs(filter: &Filter, ranges: &mut Vec<NumericSpec>) -> bool {
    match filter {
        Filter::And(filters) => filters.iter().all(|f| numeric_specs(f, ranges)),
        _ => {
            if let Some((field, predicate, negative)) = NumericPredicate::from_filter(filter) {
                if negative || !predicate.is_finite() {
                    return false;
                }
                ranges.push((field.to_owned(), predicate));
                true
            } else {
                matches!(filter, Filter::Equals { .. })
            }
        }
    }
}
