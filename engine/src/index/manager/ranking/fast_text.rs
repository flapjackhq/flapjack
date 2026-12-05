use super::*;
use crate::index::document::DocumentConverter;
use crate::types::FieldValue;
use std::collections::HashMap;
use tantivy::columnar::{Cardinality, ColumnType, StrColumn};
use tantivy::{DocId, SegmentReader};

#[derive(Clone, Copy)]
pub(super) struct TextRank {
    pub typo: u8,
    pub attribute: usize,
    pub exact: bool,
    pub fallback: bool,
    pub non_empty: bool,
}

impl Default for TextRank {
    fn default() -> Self {
        Self {
            typo: 3,
            attribute: usize::MAX,
            exact: false,
            fallback: false,
            non_empty: false,
        }
    }
}

/// The raw whole-value column of one searchable path in one segment.
/// Nothing is ranked when it is prepared: see [`ValueSlots`].
#[derive(Clone)]
pub(super) struct TextColumn {
    pub(super) path: usize,
    pub(super) column: StrColumn,
}

/// Ranks of the values one query has met in one segment are kept within this
/// many bytes. Past it, the memo is emptied before the next batch, and values
/// met again are ranked again: memory stays bounded and order is unchanged.
pub(super) const RANK_MEMO_BYTES: usize = if cfg!(test) {
    64 * 1024
} else {
    32 * 1024 * 1024
};

/// Bytes one memoized value costs in [`ValueSlots`], besides its ranks.
pub(super) const SLOT_BYTES: usize = 24;

/// Dictionary ordinals are dense integers: one multiply spreads them.
#[derive(Default)]
pub(super) struct OrdinalHasher(u64);

impl std::hash::Hasher for OrdinalHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3);
        }
    }

    fn write_u64(&mut self, value: u64) {
        let mixed = (value ^ (value >> 29)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = mixed ^ (mixed >> 32);
    }
}

/// Per query and segment: the position of the ranks of each value a matching
/// record holds, keyed by dictionary ordinal. It is sized by the values met,
/// never by the dictionary, so a segment without matches allocates nothing.
#[derive(Default)]
pub(super) struct ValueSlots(HashMap<u64, u32, std::hash::BuildHasherDefault<OrdinalHasher>>);

impl ValueSlots {
    fn get(&self, ord: u64) -> Option<usize> {
        self.0.get(&ord).map(|position| *position as usize)
    }

    fn set(&mut self, ord: u64, position: usize) {
        self.0.insert(ord, position as u32);
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
}

/// A corrupt dictionary block can panic inside the SSTable decoder. Report it
/// as a query error rather than publishing partially prepared ranks.
fn read_dictionary<T>(read: impl FnOnce() -> std::io::Result<T>) -> tantivy::Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(read))
        .map_err(|_| {
            tantivy::TantivyError::InvalidArgument("text dictionary traversal failed".into())
        })?
        .map_err(|e| tantivy::TantivyError::InvalidArgument(e.to_string()))
}

impl TextColumn {
    /// Ranks every not yet ranked value that `docs` hold, in one ordered
    /// dictionary pass, so each SSTable block is decoded at most once.
    /// `rank` stores one value's ranks and returns their position.
    pub(super) fn rank_values_of(
        &self,
        slots: &mut ValueSlots,
        docs: &[DocId],
        mut rank: impl FnMut(&str) -> usize,
    ) -> tantivy::Result<()> {
        let mut ords: Vec<u64> = docs
            .iter()
            .filter_map(|doc| self.column.ords().first(*doc))
            .filter(|ord| slots.get(*ord).is_none())
            .collect();
        ords.sort_unstable();
        ords.dedup();
        let mut next = ords.iter();
        let complete = read_dictionary(|| {
            self.column
                .dictionary()
                .sorted_ords_to_term_cb(ords.iter().copied(), |bytes| {
                    let text = std::str::from_utf8(bytes)
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                    let ord = *next.next().expect("one callback per distinct ordinal");
                    slots.set(ord, rank(text));
                    Ok(())
                })
        })?;
        if !complete {
            return Err(tantivy::TantivyError::InvalidArgument(
                "text dictionary incomplete".into(),
            ));
        }
        Ok(())
    }

    /// The position of `doc`'s value ranks, ranking the value on first sight.
    pub(super) fn rank_value(
        &self,
        slots: &mut ValueSlots,
        doc: DocId,
        rank: impl FnOnce(&str) -> usize,
    ) -> tantivy::Result<Option<usize>> {
        let Some(ord) = self.column.ords().first(doc) else {
            return Ok(None);
        };
        if let Some(position) = slots.get(ord) {
            return Ok(Some(position));
        }
        let mut bytes = Vec::new();
        if !read_dictionary(|| self.column.dictionary().ord_to_term(ord, &mut bytes))? {
            return Err(tantivy::TantivyError::InvalidArgument(
                "text dictionary incomplete".into(),
            ));
        }
        let text = std::str::from_utf8(&bytes)
            .map_err(|e| tantivy::TantivyError::InvalidArgument(e.to_string()))?;
        let position = rank(text);
        slots.set(ord, position);
        Ok(Some(position))
    }
}

impl GlobalRankingPlan {
    /// Scalar string columns for every searchable path present in the
    /// segment, or `None` when a path's shape needs the exact ranker.
    pub(super) fn searchable_text_columns(
        &self,
        reader: &SegmentReader,
    ) -> tantivy::Result<Option<Vec<TextColumn>>> {
        let fast = reader.fast_fields();
        let mut columns = Vec::new();
        for (path, name) in self.searchable_paths.iter().enumerate() {
            let name = format!("_json_filter.{name}");
            // A path may contain both scalar strings and nested objects across
            // records. The canonical tokenizer also visits those descendants.
            if !fast.dynamic_subpath_column_handles(&name)?.is_empty() {
                return Ok(None);
            }
            if fast
                .dynamic_column_handles(&name)?
                .iter()
                .any(|handle| handle.column_type() != ColumnType::Str)
            {
                return Ok(None);
            }
            let Some(column) = fast.str(&name)? else {
                continue;
            };
            if column.ords().get_cardinality() == Cardinality::Multivalued {
                return Ok(None);
            }
            columns.push(TextColumn { path, column });
        }
        Ok(Some(columns))
    }
}

/// Single-word ranks of the values that matching records hold, for one
/// query in one segment.
pub(super) struct BasicRanks {
    values: Vec<(ValueSlots, Vec<TextRank>)>,
    // Repeated words across dictionary values need one distance calculation.
    // The cap bounds memoization only; every uncached word is still evaluated.
    tokens: HashMap<String, u8>,
}

impl BasicRanks {
    pub(super) fn new(columns: &[TextColumn]) -> Self {
        Self {
            values: columns
                .iter()
                .map(|_| (ValueSlots::default(), Vec::new()))
                .collect(),
            tokens: HashMap::new(),
        }
    }

    /// Empties the memo once it holds more than [`RANK_MEMO_BYTES`]. Only
    /// called between records, so no rank position in use is invalidated.
    pub(super) fn bound_memo(&mut self, converter: &DocumentConverter) {
        let bytes: usize = self
            .values
            .iter()
            .map(|(slots, ranks)| {
                slots.len() * SLOT_BYTES + ranks.len() * std::mem::size_of::<TextRank>()
            })
            .sum();
        if bytes > RANK_MEMO_BYTES {
            converter.note_rank_memo_cleared();
            for (slots, ranks) in &mut self.values {
                slots.clear();
                ranks.clear();
            }
        }
    }

    pub(super) fn rank_values_of(
        &mut self,
        plan: &GlobalRankingPlan,
        columns: &[TextColumn],
        docs: &[DocId],
        converter: &DocumentConverter,
    ) -> tantivy::Result<()> {
        self.bound_memo(converter);
        for (column, (slots, ranks)) in columns.iter().zip(&mut self.values) {
            let tokens = &mut self.tokens;
            column.rank_values_of(slots, docs, |text| {
                converter.note_ranked_dictionary_values(1);
                ranks.push(plan.text_rank(column.path, text, tokens));
                ranks.len() - 1
            })?;
        }
        Ok(())
    }

    /// The best rank over the record's searchable values.
    pub(super) fn rank(
        &mut self,
        plan: &GlobalRankingPlan,
        columns: &[TextColumn],
        doc: DocId,
        converter: &DocumentConverter,
    ) -> tantivy::Result<TextRank> {
        let mut text = TextRank::default();
        for (column, (slots, ranks)) in columns.iter().zip(&mut self.values) {
            let tokens = &mut self.tokens;
            let Some(position) = column.rank_value(slots, doc, |value| {
                converter.note_ranked_dictionary_values(1);
                ranks.push(plan.text_rank(column.path, value, tokens));
                ranks.len() - 1
            })?
            else {
                continue;
            };
            let part = ranks[position];
            text.typo = text.typo.min(part.typo);
            text.attribute = text.attribute.min(part.attribute);
            text.exact |= part.exact;
            text.fallback |= part.fallback;
            text.non_empty |= part.non_empty;
        }
        Ok(text)
    }
}

impl GlobalRankingPlan {
    fn text_rank(
        &self,
        index: usize,
        text: &str,
        token_ranks: &mut HashMap<String, u8>,
    ) -> TextRank {
        let path = self.searchable_paths[index].as_str();
        let mut tokens = Vec::new();
        collect_tokens_for_field_value(
            &FieldValue::Text(text.to_owned()),
            &mut tokens,
            &self.keep_diacritics_on_characters,
            &self.custom_normalization,
            &self.camel_case_attributes,
            path,
        );
        let non_empty = !tokens.is_empty();
        // Basic ranks one-term queries. A token equal to the term, or
        // extending it when prefixes are eligible, is bucket 0 without a
        // distance, exactly as in compute_typo_bucket_from_tokens.
        let term = &self.query_terms[0];
        let prefix = self.prefix_eligible.first().copied().unwrap_or(false);
        let mut typo = if tokens.iter().any(|token| {
            token == term || (prefix && !term.is_empty() && token.starts_with(term.as_str()))
        }) {
            0
        } else {
            3
        };
        for token in &tokens {
            if typo == 0 {
                break;
            }
            let bucket = if let Some(bucket) = token_ranks.get(token) {
                *bucket
            } else {
                let bucket = compute_typo_bucket_from_tokens(
                    &self.query_terms,
                    std::slice::from_ref(token),
                    &self.prefix_eligible,
                    self.min_word_size_for_1_typo,
                    self.min_word_size_for_2_typos,
                );
                if token_ranks.len() < 4096 {
                    token_ranks.insert(token.clone(), bucket);
                }
                bucket
            };
            typo = typo.min(bucket);
        }
        let by_path = [(index, tokens)];
        let attribute = if !self.attribute_criterion_enabled {
            0
        } else if !self.attribute_criteria_computed_by_min_proximity {
            if typo < 3 {
                index
            } else {
                usize::MAX
            }
        } else {
            compute_best_attribute_index(
                &self.query_terms,
                &by_path,
                &AttributeRankingConfig {
                    prefix_eligible: &self.prefix_eligible,
                    min_word_size_for_1_typo: self.min_word_size_for_1_typo,
                    min_word_size_for_2_typos: self.min_word_size_for_2_typos,
                    attribute_criteria_computed_by_min_proximity: self
                        .attribute_criteria_computed_by_min_proximity,
                    min_proximity: self.effective_min_proximity,
                    unordered_path_indexes: &self.unordered_path_indexes,
                },
            )
        };
        let (exact, fallback) = single_word_exact_state(
            &self.query_terms,
            &by_path,
            &self.searchable_paths,
            &self.prefix_eligible,
            &self.term_alternatives,
            &self.exact_on_single_word_query,
            &self.disable_exact_on_attributes,
        );
        TextRank {
            typo,
            attribute,
            exact,
            fallback,
            non_empty,
        }
    }
}
/// Traverse the SSTable once. Repeated ordinal seeks restart block decoding.
/// Validate dense ordinals/UTF-8, and convert the stream's internal decode panic
/// into a query error rather than publishing partially prepared rank tables.
pub(super) fn visit_text_values(
    column: &tantivy::columnar::StrColumn,
    mut visit: impl FnMut(&str) -> tantivy::Result<()>,
) -> tantivy::Result<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut stream = column.dictionary().stream()?;
        let mut ordinal = 0u64;
        while stream.advance() {
            if stream.term_ord() != ordinal {
                return Err(tantivy::TantivyError::InvalidArgument(
                    "text dictionary ordinal gap".into(),
                ));
            }
            let text = std::str::from_utf8(stream.key())
                .map_err(|e| tantivy::TantivyError::InvalidArgument(e.to_string()))?;
            visit(text)?;
            ordinal += 1;
        }
        if ordinal != column.num_terms() as u64 {
            return Err(tantivy::TantivyError::InvalidArgument(
                "text dictionary incomplete".into(),
            ));
        }
        Ok(())
    }))
    .map_err(|_| {
        tantivy::TantivyError::InvalidArgument("text dictionary traversal failed".into())
    })?
}
