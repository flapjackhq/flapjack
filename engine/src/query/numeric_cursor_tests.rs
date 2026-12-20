use super::range_scorer_for_column;
#[cfg(debug_assertions)]
use super::RANGE_PRESENCE_LOOKUPS;
use std::ops::{Range, RangeInclusive};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tantivy::columnar::{Column, ColumnValues};
use tantivy::query::Scorer;
#[derive(Default)]
struct Reads {
    blocks: AtomicUsize,
    scalars: AtomicUsize,
}
struct Counted {
    inner: Arc<dyn ColumnValues<u64>>,
    reads: Arc<Reads>,
}
impl ColumnValues<u64> for Counted {
    fn get_val(&self, row: u32) -> u64 {
        self.reads.scalars.fetch_add(1, Ordering::Relaxed);
        self.inner.get_val(row)
    }
    fn get_row_ids_for_value_range(
        &self,
        range: RangeInclusive<u64>,
        rows: Range<u32>,
        hits: &mut Vec<u32>,
    ) {
        self.reads.blocks.fetch_add(1, Ordering::Relaxed);
        self.inner.get_row_ids_for_value_range(range, rows, hits);
    }
    fn min_value(&self) -> u64 {
        self.inner.min_value()
    }
    fn max_value(&self) -> u64 {
        self.inner.max_value()
    }
    fn num_vals(&self) -> u32 {
        self.inner.num_vals()
    }
}
fn column_where(multi: bool, present: impl Fn(u32) -> bool) -> (Column<u64>, Arc<Reads>) {
    let mut schema = tantivy::schema::Schema::builder();
    let number = schema.add_u64_field("number", tantivy::schema::FAST);
    let index = tantivy::Index::create_in_ram(schema.build());
    let mut writer = index.writer_with_num_threads(1, 15_000_000).unwrap();
    for id in 0_u32..1024 {
        let mut doc = tantivy::TantivyDocument::default();
        if present(id) {
            doc.add_u64(number, u64::from(id));
            if multi && id.is_multiple_of(7) {
                doc.add_u64(number, 1000 + u64::from(id));
            }
        }
        writer.add_document(doc).unwrap();
    }
    writer.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    let reader = index.reader().unwrap();
    let mut column = reader
        .searcher()
        .segment_reader(0)
        .fast_fields()
        .u64("number")
        .unwrap();
    let reads = Arc::new(Reads::default());
    column.values = Arc::new(Counted {
        inner: Arc::clone(&column.values),
        reads: Arc::clone(&reads),
    });
    (column, reads)
}
fn collect(mut scorer: Box<dyn Scorer>) -> Vec<u32> {
    let mut docs = Vec::new();
    while scorer.doc() != tantivy::TERMINATED {
        assert_eq!(scorer.score(), 2.0);
        docs.push(scorer.doc());
        scorer.advance();
    }
    assert_eq!(scorer.seek(tantivy::TERMINATED), tantivy::TERMINATED);
    docs
}
#[test]
fn full_optional_ranges_use_presence_without_numeric_decoding() {
    for multi in [false, true] {
        let (column, reads) = column_where(multi, |id| !id.is_multiple_of(5));
        let scorer = range_scorer_for_column(column, 0..=4096, 2.0);
        let expected: Vec<_> = (0_u32..1024).filter(|n| !n.is_multiple_of(5)).collect();
        assert_eq!(collect(scorer), expected);
        assert_eq!(reads.blocks.load(Ordering::Relaxed), 0, "full-range blocks");
        assert_eq!(reads.scalars.load(Ordering::Relaxed), 0);
    }
}
#[test]
fn partial_range_matching_seek_does_not_decode_a_block() {
    for multi in [false, true] {
        let (column, reads) = column_where(multi, |id| !id.is_multiple_of(5));
        let mut scorer = range_scorer_for_column(column, 10..=900, 2.0);
        reads.blocks.store(0, Ordering::Relaxed);
        reads.scalars.store(0, Ordering::Relaxed);
        assert_eq!(scorer.seek(201), 201);
        let blocks = reads.blocks.load(Ordering::Relaxed);
        assert_eq!(blocks, 0, "matching-seek blocks");
        assert_eq!(reads.scalars.load(Ordering::Relaxed), 1);
        let expected: Vec<_> = (201_u32..=900).filter(|n| !n.is_multiple_of(5)).collect();
        assert_eq!(collect(scorer), expected);
    }
}
#[test]
fn numeric_cursor_matches_exhaustive_values_across_holes_and_seeks() {
    for multi in [false, true] {
        let (column, _) = column_where(multi, |id| !id.is_multiple_of(5));
        for range in [0..=4096, 10..=900, 1000..=1050, 1030..=1500, 5000..=6000] {
            let expected: Vec<_> = (0_u32..1024)
                .filter(|id| {
                    !id.is_multiple_of(5)
                        && (range.contains(&u64::from(*id))
                            || (multi
                                && id.is_multiple_of(7)
                                && range.contains(&(1000 + u64::from(*id)))))
                })
                .collect();
            assert_eq!(
                collect(range_scorer_for_column(column.clone(), range.clone(), 2.0)),
                expected
            );
            let mut scorer = range_scorer_for_column(column.clone(), range, 2.0);
            for target in (0..1024).step_by(17) {
                if scorer.doc() >= target {
                    continue;
                }
                let next = expected
                    .iter()
                    .copied()
                    .find(|id| *id >= target)
                    .unwrap_or(tantivy::TERMINATED);
                assert_eq!(scorer.seek(target), next);
            }
            assert_eq!(scorer.seek(tantivy::TERMINATED), tantivy::TERMINATED);
        }
    }
}
#[test]
fn sparse_full_range_does_not_probe_every_document() {
    let (column, reads) = column_where(false, |id| id.is_multiple_of(20));
    #[cfg(debug_assertions)]
    RANGE_PRESENCE_LOOKUPS.with(|n| n.set(0));
    let docs = collect(range_scorer_for_column(column, 0..=4096, 2.0));
    assert_eq!(docs, (0..1024).step_by(20).collect::<Vec<_>>());
    assert_eq!(reads.blocks.load(Ordering::Relaxed), 0);
    #[cfg(debug_assertions)]
    RANGE_PRESENCE_LOOKUPS.with(|n| {
        assert_eq!(
            n.get(),
            0,
            "sparse presence must enumerate rows, not point-probe documents"
        )
    });
}
#[test]
fn mixed_presence_blocks_never_point_probe_the_sparse_block() {
    struct Values(u32);
    impl ColumnValues<u64> for Values {
        fn get_val(&self, _: u32) -> u64 {
            panic!("presence must not decode numeric values")
        }
        fn min_value(&self) -> u64 {
            1
        }
        fn max_value(&self) -> u64 {
            1
        }
        fn num_vals(&self) -> u32 {
            self.0
        }
    }
    for clustered in [false, true] {
        let docs: Vec<u32> = (0_u32..131_072)
            .filter(|id| {
                if *id < 65_536 {
                    id.is_multiple_of(1000)
                } else if clustered {
                    *id < 73_728
                } else {
                    id.is_multiple_of(2)
                }
            })
            .collect();
        let column = Column {
            index: tantivy::columnar::column_index::OptionalIndex::for_test(131_072, &docs).into(),
            values: Arc::new(Values(docs.len() as u32)),
        };
        #[cfg(debug_assertions)]
        RANGE_PRESENCE_LOOKUPS.with(|n| n.set(0));
        assert_eq!(
            collect(range_scorer_for_column(column, 0..=4096, 2.0)),
            docs
        );
        #[cfg(debug_assertions)]
        RANGE_PRESENCE_LOOKUPS.with(|n| {
            let bound = if clustered { 16_384 } else { 65_536 };
            assert!(
                n.get() <= bound,
                "sparse block must not be point-probed: {}",
                n.get()
            )
        });
    }
}
#[test]
fn consecutive_range_seeks_keep_batched_numeric_decoding() {
    let (column, reads) = column_where(false, |_| true);
    let mut scorer = range_scorer_for_column(column, 10..=900, 2.0);
    let mut docs = vec![scorer.doc()];
    while scorer.doc() < 900 {
        let next = scorer.seek(scorer.doc() + 1);
        if next == tantivy::TERMINATED {
            break;
        }
        docs.push(next);
    }
    assert_eq!(docs, (10_u32..=900).collect::<Vec<_>>());
    assert_eq!(
        reads.scalars.load(Ordering::Relaxed),
        0,
        "consecutive seeks must not scalar-decode each candidate"
    );
}
#[test]
fn empty_numeric_range_refuses_work_and_terminates() {
    let (column, reads) = column_where(false, |id| !id.is_multiple_of(5));
    let mut scorer = range_scorer_for_column(column, RangeInclusive::new(10, 1), 2.0);
    assert_eq!(scorer.doc(), tantivy::TERMINATED);
    assert_eq!(scorer.seek(tantivy::TERMINATED), tantivy::TERMINATED);
    assert_eq!(reads.blocks.load(Ordering::Relaxed), 0);
    assert_eq!(reads.scalars.load(Ordering::Relaxed), 0);
}
