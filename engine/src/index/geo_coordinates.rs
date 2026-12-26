//! A version posting certifies exact point triples written with the segment.
use crate::error::{FlapjackError, Result};
use crate::index::schema::{GEO_CELLS_FIELD, GEO_POINTS_FIELD};
use tantivy::columnar::Column;
use tantivy::{SegmentReader, Term};

// Cell levels 0..16 occupy at most 33 bits; this can never be a cell.
pub(crate) const PROOF: u64 = u64::MAX;

pub(crate) fn open(reader: &SegmentReader) -> Result<Option<Column<u64>>> {
    let Ok(field) = reader.schema().get_field(GEO_CELLS_FIELD) else {
        return Ok(None);
    };
    if reader
        .inverted_index(field)?
        .doc_freq(&Term::from_field_u64(field, PROOF))?
        != reader.max_doc()
    {
        return Ok(None);
    }
    Ok(Some(
        reader
            .fast_fields()
            .column_opt(GEO_POINTS_FIELD)?
            .unwrap_or_else(|| Column::build_empty_column(reader.max_doc())),
    ))
}

const INVALID_POINTS: &str = "invalid exact geo point triples";
#[cfg(test)]
thread_local! { pub(crate) static POINT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

// The common single-point case never allocates a per-candidate key.
#[derive(Default, Hash, Eq, PartialEq)]
pub(crate) struct Locations {
    first: Option<[u64; 2]>,
    rest: Vec<[u64; 2]>,
}
impl Locations {
    pub(crate) fn read(column: &Column<u64>, doc: u32) -> Result<Self> {
        #[cfg(test)]
        POINT_READS.with(|n| n.set(n.get() + 1));
        let rows = column.index.value_row_ids(doc);
        if !(rows.end - rows.start).is_multiple_of(3) {
            return Err(FlapjackError::Io(INVALID_POINTS.into()));
        }
        let mut key = Self::default();
        for row in (rows.start..rows.end).step_by(3) {
            let point = [
                column.values.get_val(row + 1),
                column.values.get_val(row + 2),
            ];
            if key.first.is_none() {
                key.first = Some(point);
            } else {
                key.rest.push(point);
            }
        }
        Ok(key)
    }
    pub(crate) fn points(&self) -> Result<Vec<(f64, f64)>> {
        self.first
            .iter()
            .chain(&self.rest)
            .map(|p| {
                let (lat, lng) = (f64::from_bits(p[0]), f64::from_bits(p[1]));
                if !crate::query::geo::coordinates_in_range(lat, lng) {
                    return Err(FlapjackError::Io(INVALID_POINTS.into()));
                }
                Ok((lat, lng))
            })
            .collect()
    }
}

const MEMO_BYTES: usize = 1024 * 1024;
#[derive(Default)]
pub(crate) struct Memo<T> {
    values: std::collections::HashMap<Locations, T>,
    charged: usize,
}
impl<T: Copy> Memo<T> {
    pub(crate) fn select(
        &mut self,
        key: Locations,
        select: impl FnOnce(&[(f64, f64)]) -> T,
    ) -> Result<T> {
        if let Some(value) = self.values.get(&key) {
            return Ok(*value);
        }
        let value = select(&key.points()?);
        // Four times the fixed entry size covers table growth/control bytes;
        // variable coordinate buffers are charged at their allocated capacity.
        let bytes = 4 * std::mem::size_of::<(Locations, T)>() + key.rest.capacity() * 16;
        if bytes <= MEMO_BYTES {
            if self.charged + bytes > MEMO_BYTES {
                self.values = Default::default();
                self.charged = 0;
            }
            self.charged += bytes;
            self.values.insert(key, value);
        }
        Ok(value)
    }
}

#[cfg(test)]
#[test]
fn geo_point_triples_refuse_legacy_width() {
    use tantivy::columnar::{column_values::VecColumn, ColumnIndex};
    let legacy = Column {
        index: ColumnIndex::Full,
        values: std::sync::Arc::new(VecColumn::from(vec![0, 0, 0])),
    };
    assert!(Locations::read(&legacy, 0).is_err());
    let empty = Locations::read(&Column::build_empty_column(1), 0).unwrap();
    assert!(empty.points().unwrap().is_empty());
}

#[cfg(test)]
#[test]
fn geo_point_memo_bounds_distinct_keys() {
    let mut memo = Memo::<usize>::default();
    let calls = std::cell::Cell::new(0);
    let key = || Locations {
        first: Some([0, 0]),
        rest: Vec::new(),
    };
    for _ in 0..4 {
        assert_eq!(
            memo.select(key(), |p| {
                calls.set(calls.get() + 1);
                p.len()
            })
            .unwrap(),
            1
        );
    }
    assert_eq!(calls.get(), 1, "repeated point list must reuse geometry");
    for n in 0..10_000 {
        let key = Locations {
            first: Some([((n as f64) * 1e-6).to_bits(), 0]),
            rest: Vec::new(),
        };
        assert_eq!(memo.select(key, <[_]>::len).unwrap(), 1);
        assert!(
            memo.charged <= MEMO_BYTES,
            "distinct keys exceeded memo budget"
        );
    }
}

#[cfg(test)]
#[test]
fn geo_point_memo_does_not_retain_oversized_keys() {
    let mut memo = Memo::<usize>::default();
    let key = Locations {
        first: Some([0, 0]),
        rest: Vec::new(),
    };
    assert_eq!(memo.select(key, <[_]>::len).unwrap(), 1);
    let retained = (memo.charged, memo.values.len());
    let rest = vec![[0, 0]; MEMO_BYTES / 16];
    let count = rest.len() + 1;
    assert_eq!(
        memo.select(
            Locations {
                first: Some([0, 0]),
                rest
            },
            <[_]>::len
        )
        .unwrap(),
        count
    );
    assert_eq!(
        (memo.charged, memo.values.len()),
        retained,
        "oversized key must not be retained"
    );
}
