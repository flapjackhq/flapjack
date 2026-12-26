//! Typed numeric bounds, converted once to each segment's physical column type.
use crate::types::{FieldValue, Filter, NumericOperator, NumericValue};
use std::cmp::Ordering;
use std::ops::Bound;
use tantivy::columnar::ColumnType;
use tantivy::query::{EnableScoring, Explanation, Query, RangeQuery, Scorer, Weight};
use tantivy::schema::{Field, Term};
use tantivy::{DocId, Score, SegmentReader};

#[derive(Clone, Debug)]
pub(crate) struct NumericPredicate {
    lower: Bound<NumericValue>,
    upper: Bound<NumericValue>,
}

impl NumericPredicate {
    pub(crate) fn from_filter(filter: &Filter) -> Option<(&str, Self, bool)> {
        use Bound::{Excluded, Included, Unbounded};
        use NumericOperator::*;
        let number = |value: &FieldValue| match value {
            FieldValue::Integer(value) => Some(NumericValue::I64(*value)),
            FieldValue::Float(value) => Some(NumericValue::F64(*value)),
            _ => None,
        };
        let (field, operator, value) = match filter {
            Filter::NumericInterval { field, min, max } => {
                return Some((
                    field,
                    Self {
                        lower: Included(min.clone()),
                        upper: Included(max.clone()),
                    },
                    false,
                ))
            }
            Filter::Range { field, min, max } => {
                return Some((
                    field,
                    Self {
                        lower: Included(NumericValue::F64(*min)),
                        upper: Included(NumericValue::F64(*max)),
                    },
                    false,
                ))
            }
            Filter::DecimalComparison {
                field,
                operator,
                value,
            } => (field, *operator, NumericValue::Decimal(value.clone())),
            Filter::UnsignedComparison {
                field,
                operator,
                value,
            } => (field, *operator, NumericValue::U64(*value)),
            Filter::Equals { field, value } => (field, Equal, number(value)?),
            Filter::NotEquals { field, value } => (field, NotEqual, number(value)?),
            Filter::GreaterThan { field, value } => (field, Greater, number(value)?),
            Filter::GreaterThanOrEqual { field, value } => (field, GreaterEqual, number(value)?),
            Filter::LessThan { field, value } => (field, Less, number(value)?),
            Filter::LessThanOrEqual { field, value } => (field, LessEqual, number(value)?),
            _ => return None,
        };
        let (lower, upper) = match operator {
            Equal | NotEqual => (Included(value.clone()), Included(value)),
            Greater => (Excluded(value), Unbounded),
            GreaterEqual => (Included(value), Unbounded),
            Less => (Unbounded, Excluded(value)),
            LessEqual => (Unbounded, Included(value)),
        };
        Some((field, Self { lower, upper }, operator == NotEqual))
    }

    pub(crate) fn is_finite(&self) -> bool {
        [&self.lower, &self.upper].iter().all(|bound| match bound {
            Bound::Included(value) | Bound::Excluded(value) => value.is_finite(),
            Bound::Unbounded => true,
        })
    }

    fn integers(&self, min: i128, max: i128) -> Option<(i128, i128)> {
        let floor = |value: &NumericValue| match value {
            NumericValue::I64(value) => *value as i128,
            NumericValue::U64(value) => *value as i128,
            NumericValue::F64(value) => value.floor() as i128,
            NumericValue::Decimal(value) => value.floor,
        };
        let ceil = |value: &NumericValue| match value {
            NumericValue::F64(value) => value.ceil() as i128,
            NumericValue::Decimal(value) => value.ceil,
            other => floor(other),
        };
        // i128 contains both integer domains; saturated decimal casts outside
        // i128 are still strictly outside either physical column's domain.
        let lower = match &self.lower {
            Bound::Included(value) => ceil(value),
            Bound::Excluded(value) => floor(value).saturating_add(1),
            Bound::Unbounded => min,
        }
        .max(min);
        let upper = match &self.upper {
            Bound::Included(value) => floor(value),
            Bound::Excluded(value) => ceil(value).saturating_sub(1),
            Bound::Unbounded => max,
        }
        .min(max);
        (lower <= upper).then_some((lower, upper))
    }

    pub(crate) fn columns(&self) -> ColumnBounds {
        let i64 = self
            .integers(i64::MIN as i128, i64::MAX as i128)
            .map(|(lo, hi)| (lo as i64, hi as i64));
        let u64 = self
            .integers(0, u64::MAX as i128)
            .map(|(lo, hi)| (lo as u64, hi as u64));
        let lo = float_bound(&self.lower, true);
        let hi = float_bound(&self.upper, false);
        let f64 = (lo <= hi).then_some((lo, hi));
        ColumnBounds { i64, u64, f64 }
    }
}

// Compare a representable float with the exact integer, without rounding the
// integer to f64. The integer domains are both strictly inside i128's domain.
fn float_integer_cmp(float: f64, integer: i128) -> Ordering {
    let truncated = float as i128;
    match truncated.cmp(&integer) {
        Ordering::Equal => float.partial_cmp(&(truncated as f64)).unwrap(),
        other => other,
    }
}

fn adjacent(value: f64, up: bool) -> f64 {
    if (up && value == f64::INFINITY) || (!up && value == f64::NEG_INFINITY) {
        return value;
    }
    if value == 0.0 {
        return if up {
            f64::from_bits(1)
        } else {
            -f64::from_bits(1)
        };
    }
    let bits = value.to_bits();
    f64::from_bits(if up == value.is_sign_positive() {
        bits + 1
    } else {
        bits - 1
    })
}

fn float_bound(bound: &Bound<NumericValue>, lower: bool) -> f64 {
    let (value, inclusive) = match bound {
        Bound::Included(value) => (value, true),
        Bound::Excluded(value) => (value, false),
        Bound::Unbounded => {
            return if lower {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            }
        }
    };
    let (candidate, comparison) = match value {
        NumericValue::F64(value) => (*value, Ordering::Equal),
        NumericValue::Decimal(value) => (value.approximate, Ordering::Equal),
        NumericValue::I64(value) => (
            *value as f64,
            float_integer_cmp(*value as f64, *value as i128),
        ),
        NumericValue::U64(value) => (
            *value as f64,
            float_integer_cmp(*value as f64, *value as i128),
        ),
    };
    let adjust = if lower {
        comparison.is_lt() || (!inclusive && comparison.is_eq())
    } else {
        comparison.is_gt() || (!inclusive && comparison.is_eq())
    };
    if adjust {
        return adjacent(candidate, lower);
    }
    // Numeric equality includes both signed representations of zero.
    if candidate == 0.0 && inclusive {
        if lower {
            -0.0
        } else {
            0.0
        }
    } else {
        candidate
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ColumnBounds {
    pub i64: Option<(i64, i64)>,
    pub u64: Option<(u64, u64)>,
    pub f64: Option<(f64, f64)>,
}

#[derive(Clone, Debug)]
pub(crate) struct NumericQuery {
    field: Field,
    path: String,
    bounds: ColumnBounds,
}
impl NumericQuery {
    pub(crate) fn new(field: Field, path: &str, predicate: NumericPredicate) -> Self {
        Self {
            field,
            path: path.to_owned(),
            bounds: predicate.columns(),
        }
    }
    fn typed_weight<T: tantivy::fastfield::FastValue>(
        &self,
        bounds: Option<(T, T)>,
        scoring: EnableScoring<'_>,
    ) -> tantivy::Result<Box<dyn Weight>> {
        let Some((lo, hi)) = bounds else {
            return tantivy::query::EmptyQuery.weight(scoring);
        };
        let term = |value| {
            let mut term = Term::from_field_json_path(self.field, &self.path, false);
            term.append_type_and_fast_value(value);
            Bound::Included(term)
        };
        RangeQuery::new(term(lo), term(hi)).weight(scoring)
    }
}
impl Query for NumericQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(NumericWeight {
            path: format!(
                "{}.{}",
                scoring.schema().get_field_name(self.field),
                self.path
            ),
            i64: self.typed_weight(self.bounds.i64, scoring)?,
            u64: self.typed_weight(self.bounds.u64, scoring)?,
            f64: self.typed_weight(self.bounds.f64, scoring)?,
            empty: tantivy::query::EmptyQuery.weight(scoring)?,
        }))
    }
}
struct NumericWeight {
    path: String,
    i64: Box<dyn Weight>,
    u64: Box<dyn Weight>,
    f64: Box<dyn Weight>,
    empty: Box<dyn Weight>,
}
impl NumericWeight {
    fn selected(&self, reader: &SegmentReader) -> tantivy::Result<&dyn Weight> {
        let column = reader.fast_fields().u64_lenient_for_type(
            Some(&[ColumnType::I64, ColumnType::U64, ColumnType::F64]),
            &self.path,
        )?;
        Ok(match column.map(|(_, kind)| kind) {
            Some(ColumnType::I64) => self.i64.as_ref(),
            Some(ColumnType::U64) => self.u64.as_ref(),
            Some(ColumnType::F64) => self.f64.as_ref(),
            _ => self.empty.as_ref(),
        })
    }
}
impl Weight for NumericWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        self.selected(reader)?.scorer(reader, boost)
    }
    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        self.selected(reader)?.explain(reader, doc)
    }
}
