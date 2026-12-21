//! Query-local numeric range cursor over public Tantivy column metadata.
use std::ops::RangeInclusive;
use tantivy::columnar::{
    column_index::{ColumnIndex, Set},
    Column,
};
use tantivy::query::{ConstScorer, EmptyScorer, Scorer};
use tantivy::{DocId, DocSet, Score, TERMINATED};
#[cfg(debug_assertions)]
thread_local! { pub(crate) static RANGE_PRESENCE_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
struct Cursor {
    column: Column<u64>,
    range: RangeInclusive<u64>,
    full: bool,
    docs: Vec<u32>,
    pos: usize,
    next: u32,
    horizon: u32,
    last: Option<u32>,
}
pub fn range_scorer_for_column(
    column: Column<u64>,
    range: RangeInclusive<u64>,
    boost: Score,
) -> Box<dyn Scorer> {
    if range.is_empty()
        || column.values.num_vals() == 0
        || *range.start() > column.max_value()
        || *range.end() < column.min_value()
    {
        return Box::new(EmptyScorer);
    }
    let full = range.contains(&column.min_value()) && range.contains(&column.max_value());
    let mut cursor = Cursor {
        column,
        range,
        full,
        docs: Vec::with_capacity(128),
        pos: 0,
        next: 0,
        horizon: 128,
        last: None,
    };
    cursor.fill();
    Box::new(ConstScorer::new(cursor, boost))
}
fn presence(column: &Column<u64>, doc: u32) -> bool {
    #[cfg(debug_assertions)]
    RANGE_PRESENCE_LOOKUPS.with(|n| n.set(n.get() + 1));
    column.index.has_value(doc)
}
impl Cursor {
    fn fill(&mut self) {
        self.docs.clear();
        self.pos = 0;
        while self.docs.is_empty() && self.next < self.column.num_docs() {
            let mut end = self
                .next
                .saturating_add(self.horizon)
                .min(self.column.num_docs());
            if self.full && matches!(self.column.index, ColumnIndex::Optional(_)) {
                end = end.min((self.next / 65_536 * 65_536).saturating_add(65_536));
            }
            if self.full {
                let rows = self.column.index.docid_range_to_rowids(self.next..end);
                let dense = match &self.column.index {
                    ColumnIndex::Full => true,
                    // columnar 0.7's u16 frames use dense bits above 5,120 values.
                    ColumnIndex::Optional(index) => {
                        let start = self.next / 65_536 * 65_536;
                        index.rank(start.saturating_add(65_536).min(index.num_docs()))
                            - index.rank(start)
                            >= 8_192
                    }
                    _ => false,
                };
                if dense && rows.len() >= ((end - self.next) as usize).div_ceil(2) {
                    self.docs
                        .extend((self.next..end).filter(|doc| presence(&self.column, *doc)));
                } else {
                    self.docs.extend(rows);
                    self.column
                        .index
                        .select_batch_in_place(self.next, &mut self.docs);
                }
            } else {
                self.column.get_docids_for_value_range(
                    self.range.clone(),
                    self.next..end,
                    &mut self.docs,
                );
            }
            self.next = end;
            self.horizon = (self.horizon * 2).min(100_000);
        }
    }
}
impl DocSet for Cursor {
    fn doc(&self) -> DocId {
        self.docs.get(self.pos).copied().unwrap_or(TERMINATED)
    }
    fn advance(&mut self) -> DocId {
        self.pos += 1;
        if self.pos >= self.docs.len() {
            self.fill();
        }
        self.doc()
    }
    fn seek(&mut self, target: DocId) -> DocId {
        if target <= self.doc() {
            return self.doc();
        }
        let distant = self.last.is_none_or(|last| target - last >= 128);
        if distant {
            self.horizon = 128;
        }
        if distant
            && target >= self.next
            && target < self.column.num_docs()
            && if self.full {
                presence(&self.column, target)
            } else {
                self.column
                    .values_for_doc(target)
                    .any(|v| self.range.contains(&v))
            }
        {
            self.docs.clear();
            self.docs.push(target);
            self.pos = 0;
            self.next = target + 1;
            self.last = Some(target);
            return target;
        }
        if target >= self.next {
            self.next = target;
            self.docs.clear();
            self.pos = 0;
            self.fill();
        }
        while self.doc() < target {
            self.advance();
        }
        self.last = Some(target);
        self.doc()
    }
    fn size_hint(&self) -> u32 {
        self.column.num_docs() / 10
    }
    fn cost(&self) -> u64 {
        (self.column.num_docs() as f64 * 0.8) as u64
    }
}
#[cfg(test)]
#[path = "numeric_cursor_tests.rs"]
mod tests;
