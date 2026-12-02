//! Optional-filter membership from typed columns, with canonical score aggregation.
use super::*;
use tantivy::columnar::{Column, DynamicColumn};
use tantivy::{DocId, SegmentReader};

struct Spec {
    values: Vec<ValueMatches>,
    score: f32,
}

enum ValueMatches {
    Text(Column<u64>, Vec<bool>),
    I64(Column<i64>, String),
    U64(Column<u64>, String),
    F64(Column<f64>, String),
    Bool(Column<bool>, String),
}

impl ValueMatches {
    fn matches(&self, doc: DocId) -> bool {
        match self {
            Self::Text(ordinals, matches) => ordinals
                .values_for_doc(doc)
                .any(|ord| matches[ord as usize]),
            Self::I64(column, value) => column
                .values_for_doc(doc)
                .any(|v| field_value_matches_optional_filter_value(&FieldValue::Integer(v), value)),
            Self::U64(column, value) => column.values_for_doc(doc).any(|v| {
                field_value_matches_optional_filter_value(&FieldValue::Integer(v as i64), value)
            }),
            Self::F64(column, value) => column
                .values_for_doc(doc)
                .any(|v| field_value_matches_optional_filter_value(&FieldValue::Float(v), value)),
            Self::Bool(column, value) => column
                .values_for_doc(doc)
                .any(|v| field_value_matches_optional_filter_value(&FieldValue::Bool(v), value)),
        }
    }
}

pub(super) struct OptionalColumns {
    groups: Vec<Vec<Spec>>,
    sum_mode: bool,
}

impl OptionalColumns {
    pub(super) fn prepare(
        plan: &GlobalRankingPlan,
        reader: &SegmentReader,
        budget: &mut usize,
    ) -> tantivy::Result<Option<Self>> {
        let fast = reader.fast_fields();
        let source_groups = plan.optional_filter_groups.as_deref().unwrap_or(&[]);
        let group_bytes = source_groups
            .len()
            .saturating_mul(std::mem::size_of::<Vec<Spec>>());
        if group_bytes > *budget {
            return Ok(None);
        }
        *budget -= group_bytes;
        let mut groups = Vec::with_capacity(source_groups.len());
        let mut absolute_score_bound = 0.0f64;
        for group in source_groups {
            let spec_bytes = group.len().saturating_mul(std::mem::size_of::<Spec>());
            if spec_bytes > *budget {
                return Ok(None);
            }
            *budget -= spec_bytes;
            let mut specs = Vec::with_capacity(group.len());
            for (field, value, score) in group {
                absolute_score_bound += f64::from(score.abs());
                // Non-finite/overflowing formulas keep the canonical comparator.
                if !score.is_finite() || absolute_score_bound > f64::from(f32::MAX) {
                    return Ok(None);
                }
                if field.split('.').any(str::is_empty) {
                    return Ok(None);
                }
                let name = format!("_json_filter.{field}");
                if !fast.dynamic_subpath_column_handles(&name)?.is_empty() {
                    return Ok(None);
                }
                let handles = fast.dynamic_column_handles(&name)?;
                let bytes = handles.len().saturating_mul(
                    std::mem::size_of::<ValueMatches>().saturating_add(value.len()),
                );
                if bytes > *budget {
                    return Ok(None);
                }
                *budget -= bytes;
                let mut values = Vec::with_capacity(handles.len());
                for handle in handles {
                    let column = handle.open()?;
                    if !numeric_membership_is_exact(&column, value) {
                        return Ok(None);
                    }
                    values.push(match column {
                        DynamicColumn::Str(column) => {
                            let bytes = column.num_terms().saturating_add(32);
                            if bytes > *budget {
                                return Ok(None);
                            }
                            *budget -= bytes;
                            let mut matches = Vec::with_capacity(column.num_terms());
                            super::fast_text::visit_text_values(&column, |text| {
                                matches.push(text.eq_ignore_ascii_case(value));
                                Ok(())
                            })?;
                            ValueMatches::Text(column.ords().clone(), matches)
                        }
                        DynamicColumn::I64(column) => ValueMatches::I64(column, value.clone()),
                        DynamicColumn::U64(column) => ValueMatches::U64(column, value.clone()),
                        DynamicColumn::F64(column) => ValueMatches::F64(column, value.clone()),
                        DynamicColumn::Bool(column) => ValueMatches::Bool(column, value.clone()),
                        _ => return Ok(None),
                    });
                }
                specs.push(Spec {
                    values,
                    score: *score,
                });
            }
            groups.push(specs);
        }
        Ok(Some(Self {
            groups,
            sum_mode: plan.sum_or_filters_scores,
        }))
    }

    pub(super) fn score(&self, doc: DocId) -> f32 {
        sum_matching_optional_scores(&self.groups, self.sum_mode, |spec| {
            spec.values
                .iter()
                .any(|v| v.matches(doc))
                .then_some(spec.score)
        })
    }
}

pub(super) fn descending_score_rank(score: f32) -> u32 {
    // Canonical float comparison treats -0 and +0 as equal.
    let bits = if score == 0.0 { 0 } else { score.to_bits() };
    let ascending = if bits & 0x8000_0000 == 0 {
        bits ^ 0x8000_0000
    } else {
        !bits
    };
    !ascending
}

// Numeric columns may coerce an integer and a whole-valued float into one
// representation. Decimal-only spellings and lossy magnitudes therefore keep
// stored-value matching; ordinary exact integer spellings work for both types.
fn numeric_membership_is_exact(column: &DynamicColumn, expected: &str) -> bool {
    const LIMIT: f64 = ((1u64 << 53) - 2) as f64;
    let bounds = match column {
        DynamicColumn::I64(c) => (c.values.min_value() as f64, c.values.max_value() as f64),
        DynamicColumn::U64(c) => (c.values.min_value() as f64, c.values.max_value() as f64),
        DynamicColumn::F64(c) => (c.values.min_value(), c.values.max_value()),
        _ => return true,
    };
    let Ok(integer) = expected.parse::<i64>() else {
        return expected.parse::<f64>().is_err();
    };
    (integer as f64).abs() <= LIMIT && bounds.0.abs() <= LIMIT && bounds.1.abs() <= LIMIT
}
