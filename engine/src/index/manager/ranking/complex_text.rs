//! Exact multiword keys from raw string dictionaries; every matching row is ranked.
use super::fast_text::{TextColumn, ValueSlots, RANK_MEMO_BYTES, SLOT_BYTES};
use super::*;
use crate::index::document::DocumentConverter;
use crate::types::FieldValue;
use tantivy::DocId;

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

/// Ranks of the values matching records hold in one column, for one query
/// in one segment.
struct ColumnRanks {
    slots: ValueSlots,
    values: RankedValues,
}

/// `typos` and `distances` hold `terms` and `terms - 1` entries per value.
#[derive(Default)]
struct RankedValues {
    ranks: Vec<ValueRank>,
    typos: Vec<u8>,
    distances: Vec<u16>,
}

pub(super) struct ComplexText {
    columns: Vec<TextColumn>,
    terms: usize,
    unique_terms: u64,
}

/// Per query and segment state of [`ComplexText`].
pub(super) struct ComplexRanks {
    columns: Vec<ColumnRanks>,
    memo: TokenMemo,
}

/// A bucket not yet computed for a memoized token.
const UNKNOWN_BUCKET: u8 = u8::MAX;

#[derive(Default)]
struct TokenMemo {
    ranks: HashMap<String, [u8; MAX_TERMS]>,
    bytes: usize,
}

impl TokenMemo {
    /// The typo bucket of `token` for query term `term`, computed at most
    /// once per memoized token and term.
    fn bucket(&mut self, plan: &GlobalRankingPlan, token: &String, term: usize) -> u8 {
        if let Some(ranks) = self.ranks.get_mut(token) {
            if ranks[term] == UNKNOWN_BUCKET {
                ranks[term] = token_bucket(plan, token, term);
            }
            return ranks[term];
        }
        let bucket = token_bucket(plan, token, term);
        // Only memoization is bounded. Uncached tokens are always evaluated.
        let bytes = token.len().saturating_add(96);
        if self.ranks.len() < 4096 && self.bytes.saturating_add(bytes) <= 1024 * 1024 {
            self.bytes += bytes;
            let mut ranks = [UNKNOWN_BUCKET; MAX_TERMS];
            ranks[term] = bucket;
            self.ranks.insert(token.clone(), ranks);
        }
        bucket
    }
}

fn token_bucket(plan: &GlobalRankingPlan, token: &String, term: usize) -> u8 {
    compute_typo_bucket_from_tokens(
        std::slice::from_ref(&plan.query_terms[term]),
        std::slice::from_ref(token),
        &[plan.prefix_eligible.get(term).copied().unwrap_or(false)],
        plan.min_word_size_for_1_typo,
        plan.min_word_size_for_2_typos,
    )
}

impl ComplexText {
    /// Memory is charged per value a matching record holds, as it is ranked,
    /// against [`RANK_MEMO_BYTES`]: dictionary size never forces the exact
    /// collector.
    pub(super) fn prepare(plan: &GlobalRankingPlan, columns: Vec<TextColumn>) -> Option<Self> {
        let terms = plan.query_terms.len();
        if terms > MAX_TERMS || terms == 0 {
            return None;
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
        Some(Self {
            columns,
            terms,
            unique_terms,
        })
    }

    pub(super) fn ranks(&self) -> ComplexRanks {
        ComplexRanks {
            columns: self
                .columns
                .iter()
                .map(|_| ColumnRanks {
                    slots: ValueSlots::default(),
                    values: RankedValues::default(),
                })
                .collect(),
            memo: TokenMemo::default(),
        }
    }

    /// Empties the memo once it holds more than [`RANK_MEMO_BYTES`]. Only
    /// called between records, so no rank position in use is invalidated.
    pub(super) fn bound_memo(&self, state: &mut ComplexRanks, converter: &DocumentConverter) {
        let per_value = SLOT_BYTES
            + std::mem::size_of::<ValueRank>()
            + self.terms
            + (self.terms - 1) * std::mem::size_of::<u16>();
        let values: usize = state.columns.iter().map(|c| c.values.ranks.len()).sum();
        if values * per_value > RANK_MEMO_BYTES {
            converter.note_rank_memo_cleared();
            for column in &mut state.columns {
                column.slots.clear();
                column.values = RankedValues::default();
            }
        }
    }

    pub(super) fn rank_values_of(
        &self,
        state: &mut ComplexRanks,
        docs: &[DocId],
        plan: &GlobalRankingPlan,
        converter: &DocumentConverter,
    ) -> tantivy::Result<()> {
        self.bound_memo(state, converter);
        for (column, ranks) in self.columns.iter().zip(&mut state.columns) {
            let memo = &mut state.memo;
            column.rank_values_of(&mut ranks.slots, docs, |text| {
                converter.note_ranked_dictionary_values(1);
                ranks.values.push(plan, column.path, text, memo)
            })?;
        }
        Ok(())
    }

    pub(super) fn rank(
        &self,
        state: &mut ComplexRanks,
        doc: DocId,
        plan: &GlobalRankingPlan,
        converter: &DocumentConverter,
    ) -> tantivy::Result<TextMetrics> {
        let mut typos = [3; MAX_TERMS];
        let mut distances = [ABSENT_PAIR; MAX_TERMS];
        let (mut exact, mut fallback, mut words) = (0, 0, 0);
        let mut best_attribute = (u32::MAX, usize::MAX);
        let mut nonempty = false;
        let pairs = self.terms - 1;
        for (column, ranks) in self.columns.iter().zip(&mut state.columns) {
            let memo = &mut state.memo;
            let values = &mut ranks.values;
            let Some(position) = column.rank_value(&mut ranks.slots, doc, |text| {
                converter.note_ranked_dictionary_values(1);
                values.push(plan, column.path, text, memo)
            })?
            else {
                continue;
            };
            let rank = &values.ranks[position];
            nonempty |= rank.nonempty;
            exact |= rank.exact;
            fallback |= rank.fallback;
            words |= rank.words;
            if rank.attribute_matched {
                best_attribute = best_attribute.min((rank.attribute_score, column.path));
            }
            for (to, from) in typos
                .iter_mut()
                .zip(&values.typos[position * self.terms..(position + 1) * self.terms])
            {
                *to = (*to).min(*from);
            }
            for (to, from) in distances
                .iter_mut()
                .zip(&values.distances[position * pairs..(position + 1) * pairs])
            {
                *to = (*to).min(*from);
            }
        }
        let proximity = distances[..pairs]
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
        Ok(TextMetrics {
            typo: *typos[..self.terms].iter().max().unwrap(),
            proximity,
            attribute,
            exact: u8::from(fallback & !exact != 0),
            words: (words & self.unique_terms).count_ones(),
            nonempty,
        })
    }
}

impl RankedValues {
    /// Ranks one whole value and returns the position of its ranks.
    fn push(
        &mut self,
        plan: &GlobalRankingPlan,
        path_index: usize,
        text: &str,
        memo: &mut TokenMemo,
    ) -> usize {
        let terms = plan.query_terms.len();
        let path = plan.searchable_paths[path_index].as_str();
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
        for (i, term) in plan.query_terms.iter().enumerate() {
            let prefix = plan.prefix_eligible.get(i).copied().unwrap_or(false);
            for token in &tokens {
                if token == term {
                    words |= 1u64 << i;
                    typos[i] = 0;
                } else if prefix && !term.is_empty() && token.starts_with(term.as_str()) {
                    typos[i] = 0;
                }
            }
            // A token equal to the term, or extending it when prefixes are
            // eligible, is bucket 0 without a distance, exactly as in
            // compute_typo_bucket_from_tokens; only other terms need one.
            if typos[i] != 0 {
                for token in &tokens {
                    typos[i] = typos[i].min(memo.bucket(plan, token, i));
                }
            }
        }
        self.typos.extend_from_slice(&typos[..terms]);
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
            self.distances.push(if distance == u32::MAX {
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
        if !plan.attribute_criteria_computed_by_min_proximity {
            // compute_best_attribute_index on one path matches when any term
            // is within its allowed typos of any token: exactly a memoized
            // bucket below 3. Reusing the buckets avoids one uncached
            // distance per token and term.
            attribute_matched = typos[..terms].iter().any(|typo| *typo < 3);
            attribute_score = 0;
        } else if terms == 1 {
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
        self.ranks.push(ValueRank {
            exact,
            fallback,
            words,
            attribute_score,
            attribute_matched,
            nonempty,
        });
        self.ranks.len() - 1
    }
}
