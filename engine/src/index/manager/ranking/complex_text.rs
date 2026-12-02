//! Exact multiword keys from raw string dictionaries; every matching row is ranked.
use super::*;
use crate::types::FieldValue;
use tantivy::columnar::{Cardinality, Column, ColumnType, StrColumn};
use tantivy::{DocId, SegmentReader};

pub(super) const MAX_TERMS: usize = 32;
const ABSENT_PAIR: u16 = 256;

#[derive(Clone, Copy, Default)]
pub(super) struct TextMetrics {
    pub typo: u8,
    pub proximity: u8,
    pub attribute: u32,
    pub exact: u8,
    pub words: u32,
    pub nonempty: bool,
}

struct ValueRank {
    exact: u64,
    fallback: u64,
    words: u64,
    attribute_score: u32,
    attribute_matched: bool,
    nonempty: bool,
}

struct TextColumn {
    path: usize,
    ordinals: Column<u64>,
    ranks: Vec<ValueRank>,
    typos: Vec<u8>,
    distances: Vec<u16>,
}

pub(super) struct ComplexText {
    columns: Vec<TextColumn>,
    terms: usize,
    unique_terms: u64,
}

#[derive(Default)]
struct TokenMemo {
    ranks: HashMap<String, [u8; MAX_TERMS]>,
    bytes: usize,
}

impl TokenMemo {
    fn rank(&mut self, plan: &GlobalRankingPlan, token: &String) -> [u8; MAX_TERMS] {
        if let Some(rank) = self.ranks.get(token) {
            return *rank;
        }
        let mut ranks = [3; MAX_TERMS];
        for (i, term) in plan.query_terms.iter().enumerate() {
            ranks[i] = compute_typo_bucket_from_tokens(
                std::slice::from_ref(term),
                std::slice::from_ref(token),
                &[plan.prefix_eligible.get(i).copied().unwrap_or(false)],
                plan.min_word_size_for_1_typo,
                plan.min_word_size_for_2_typos,
            );
        }
        // Only memoization is bounded. Uncached tokens are always evaluated.
        let bytes = token.len().saturating_add(96);
        if self.ranks.len() < 4096 && self.bytes.saturating_add(bytes) <= 1024 * 1024 {
            self.bytes += bytes;
            self.ranks.insert(token.clone(), ranks);
        }
        ranks
    }
}

impl ComplexText {
    pub(super) fn prepare(
        plan: &GlobalRankingPlan,
        reader: &SegmentReader,
        budget: &mut usize,
    ) -> tantivy::Result<Option<Self>> {
        let terms = plan.query_terms.len();
        if terms > MAX_TERMS || terms == 0 {
            return Ok(None);
        }
        let fast = reader.fast_fields();
        let mut columns = Vec::new();
        let mut memo = TokenMemo::default();
        for (path_index, path) in plan.searchable_paths.iter().enumerate() {
            let name = format!("_json_filter.{path}");
            if !fast.dynamic_subpath_column_handles(&name)?.is_empty()
                || fast
                    .dynamic_column_handles(&name)?
                    .iter()
                    .any(|h| h.column_type() != ColumnType::Str)
            {
                return Ok(None);
            }
            let Some(column) = fast.str(&name)? else {
                continue;
            };
            if column.ords().get_cardinality() == Cardinality::Multivalued {
                return Ok(None);
            }
            let bytes = column.num_terms().saturating_mul(
                std::mem::size_of::<ValueRank>() + terms + terms.saturating_sub(1) * 2,
            );
            if bytes > *budget {
                return Ok(None);
            }
            *budget -= bytes;
            columns.push(prepare_column(plan, path_index, path, &column, &mut memo)?);
        }
        let mut seen = HashSet::new();
        let unique_terms = plan
            .query_terms
            .iter()
            .enumerate()
            .fold(0, |mask, (i, term)| {
                if seen.insert(term) {
                    mask | (1u64 << i)
                } else {
                    mask
                }
            });
        Ok(Some(Self {
            columns,
            terms,
            unique_terms,
        }))
    }

    pub(super) fn rank(&self, doc: DocId, plan: &GlobalRankingPlan) -> TextMetrics {
        let mut typos = [3; MAX_TERMS];
        let mut distances = [ABSENT_PAIR; MAX_TERMS];
        let (mut exact, mut fallback, mut words) = (0, 0, 0);
        let mut best_attribute = (u32::MAX, usize::MAX);
        let mut nonempty = false;
        for column in &self.columns {
            let Some(ordinal) = column.ordinals.first(doc).map(|n| n as usize) else {
                continue;
            };
            let rank = &column.ranks[ordinal];
            nonempty |= rank.nonempty;
            exact |= rank.exact;
            fallback |= rank.fallback;
            words |= rank.words;
            if rank.attribute_matched {
                best_attribute = best_attribute.min((rank.attribute_score, column.path));
            }
            for (to, from) in typos
                .iter_mut()
                .zip(&column.typos[ordinal * self.terms..(ordinal + 1) * self.terms])
            {
                *to = (*to).min(*from);
            }
            let pairs = self.terms - 1;
            for (to, from) in distances
                .iter_mut()
                .zip(&column.distances[ordinal * pairs..(ordinal + 1) * pairs])
            {
                *to = (*to).min(*from);
            }
        }
        let proximity = distances[..self.terms - 1]
            .iter()
            .map(|distance| {
                if *distance == ABSENT_PAIR {
                    100
                } else {
                    u32::from(*distance).max(plan.effective_min_proximity)
                }
            })
            .fold(0u32, u32::saturating_add)
            .min(255) as u8;
        let attribute = if !plan.attribute_criterion_enabled {
            0
        } else {
            plan.attribute_configs
                .get(best_attribute.1)
                .copied()
                .flatten()
                .map(|(rank, _)| rank as u32)
                .unwrap_or(u32::MAX)
        };
        TextMetrics {
            typo: *typos[..self.terms].iter().max().unwrap(),
            proximity,
            attribute,
            exact: u8::from(fallback & !exact != 0),
            words: (words & self.unique_terms).count_ones(),
            nonempty,
        }
    }
}

fn prepare_column(
    plan: &GlobalRankingPlan,
    path_index: usize,
    path: &str,
    column: &StrColumn,
    memo: &mut TokenMemo,
) -> tantivy::Result<TextColumn> {
    let terms = plan.query_terms.len();
    let mut prepared = TextColumn {
        path: path_index,
        ordinals: column.ords().clone(),
        ranks: Vec::with_capacity(column.num_terms()),
        typos: Vec::with_capacity(column.num_terms() * terms),
        distances: Vec::with_capacity(column.num_terms() * (terms - 1)),
    };
    super::fast_text::visit_text_values(column, |text| {
        let mut tokens = Vec::new();
        collect_tokens_for_field_value(
            &FieldValue::Text(text.to_owned()),
            &mut tokens,
            &plan.keep_diacritics_on_characters,
            &plan.custom_normalization,
            &plan.camel_case_attributes,
            path,
        );
        let mut typos = [3; MAX_TERMS];
        let mut words = 0;
        for token in &tokens {
            let ranks = memo.rank(plan, token);
            for i in 0..terms {
                typos[i] = typos[i].min(ranks[i]);
                if token == &plan.query_terms[i] {
                    words |= 1u64 << i;
                }
            }
        }
        prepared.typos.extend_from_slice(&typos[..terms]);
        let mut attribute_score = 0u32;
        let mut has_pair = false;
        for i in 0..terms - 1 {
            let a = find_term_positions(
                &tokens,
                &plan.query_terms[i],
                plan.prefix_eligible.get(i).copied().unwrap_or(false),
            );
            let b = find_term_positions(
                &tokens,
                &plan.query_terms[i + 1],
                plan.prefix_eligible.get(i + 1).copied().unwrap_or(false),
            );
            let distance = min_distance_sorted(&a, &b);
            prepared.distances.push(if distance == u32::MAX {
                ABSENT_PAIR
            } else {
                distance.min(255) as u16
            });
            if distance != u32::MAX {
                has_pair = true;
                attribute_score = attribute_score.saturating_add(
                    if plan.unordered_path_indexes.contains(&path_index) {
                        plan.effective_min_proximity
                    } else {
                        distance.max(plan.effective_min_proximity)
                    },
                );
            }
        }
        let nonempty = !tokens.is_empty();
        let mut attribute_matched = has_pair;
        let by_path = [(path_index, tokens)];
        if !plan.attribute_criteria_computed_by_min_proximity || terms == 1 {
            let index = compute_best_attribute_index(
                &plan.query_terms,
                &by_path,
                &AttributeRankingConfig {
                    prefix_eligible: &plan.prefix_eligible,
                    min_word_size_for_1_typo: plan.min_word_size_for_1_typo,
                    min_word_size_for_2_typos: plan.min_word_size_for_2_typos,
                    attribute_criteria_computed_by_min_proximity: plan
                        .attribute_criteria_computed_by_min_proximity,
                    min_proximity: plan.effective_min_proximity,
                    unordered_path_indexes: &plan.unordered_path_indexes,
                },
            );
            attribute_matched = index != usize::MAX;
            attribute_score = 0;
        }
        let (mut exact, mut fallback) = (0, 0);
        for i in 0..terms {
            let (is_exact, is_fallback) = single_word_exact_state(
                &plan.query_terms[i..=i],
                &by_path,
                &plan.searchable_paths,
                &[plan.prefix_eligible.get(i).copied().unwrap_or(false)],
                plan.term_alternatives.get(i..=i).unwrap_or(&[]),
                if terms == 1 {
                    &plan.exact_on_single_word_query
                } else {
                    "word"
                },
                &plan.disable_exact_on_attributes,
            );
            if is_exact {
                exact |= 1u64 << i;
            }
            if is_fallback {
                fallback |= 1u64 << i;
            }
        }
        prepared.ranks.push(ValueRank {
            exact,
            fallback,
            words,
            attribute_score,
            attribute_matched,
            nonempty,
        });
        Ok(())
    })?;
    Ok(prepared)
}
