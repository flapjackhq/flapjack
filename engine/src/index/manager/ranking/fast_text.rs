use super::*;
use crate::types::FieldValue;
use tantivy::columnar::{Cardinality, Column, ColumnType};
use tantivy::SegmentReader;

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

#[derive(Clone)]
pub(super) struct TextColumn {
    ordinals: Column<u64>,
    ranks: Arc<Vec<TextRank>>,
}

impl TextColumn {
    pub(super) fn rank(&self, doc: tantivy::DocId) -> TextRank {
        self.ordinals
            .first(doc)
            .map(|ord| self.ranks[ord as usize])
            .unwrap_or_default()
    }
}

impl GlobalRankingPlan {
    pub(super) fn prepare_text_columns(
        &self,
        reader: &SegmentReader,
    ) -> tantivy::Result<Option<Vec<TextColumn>>> {
        let fast = reader.fast_fields();
        let mut columns = Vec::new();
        let mut guaranteed_nonempty = false;
        for (index, path) in self.searchable_paths.iter().enumerate() {
            let name = format!("_json_filter.{path}");
            // A path may contain both scalar strings and nested objects across
            // records. The canonical tokenizer also visits those descendants.
            if !fast.dynamic_subpath_column_handles(&name)?.is_empty() {
                return Ok(None);
            }
            let handles = fast.dynamic_column_handles(&name)?;
            if handles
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
            let mut ranks = Vec::with_capacity(column.num_terms());
            let mut text = String::new();
            for ordinal in 0..column.num_terms() {
                text.clear();
                if !column.ord_to_str(ordinal as u64, &mut text)? {
                    return Err(tantivy::TantivyError::InvalidArgument(
                        "text ranking ordinal missing".into(),
                    ));
                }
                ranks.push(self.text_rank(index, path, &text));
            }
            guaranteed_nonempty |= column.ords().get_cardinality() == Cardinality::Full
                && ranks.iter().all(|rank| rank.non_empty);
            columns.push(TextColumn {
                ordinals: column.ords().clone(),
                ranks: Arc::new(ranks),
            });
        }
        // Otherwise the canonical ranker can fall back to non-searchable fields.
        // Keep that complete path instead of guessing about sparse documents.
        Ok(guaranteed_nonempty.then_some(columns))
    }

    fn text_rank(&self, index: usize, path: &str, text: &str) -> TextRank {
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
        let typo = compute_typo_bucket_from_tokens(
            &self.query_terms,
            &tokens,
            &self.prefix_eligible,
            self.min_word_size_for_1_typo,
            self.min_word_size_for_2_typos,
        );
        let by_path = [(index, tokens)];
        let attribute = compute_best_attribute_index(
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
        );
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
