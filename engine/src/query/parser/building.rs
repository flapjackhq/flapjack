use super::*;

impl QueryParser {
    /// Map raw join boundaries through the same normalization and tokenization
    /// as parse_alternative. Normalization is character-local, so normalizing a
    /// prefix preserves its tokens up to the boundary. A real join extends the
    /// prefix's last token; punctuation/CJK boundaries that do not merge a token
    /// are not joins. A whole-query concatenation may join several tokens.
    pub(crate) fn joined_token_positions(&self, text: &str, boundaries: &[usize]) -> Vec<usize> {
        let normalize = |text: &str| {
            normalize_for_search(
                text,
                &self.keep_diacritics_on_characters,
                &self.custom_normalization,
            )
        };
        let normalized = normalize(text);
        let tokens = split_cjk_aware_with_indexed_separators(
            normalized.trim_end_matches('*'),
            &self.indexed_separators,
        );
        let mut positions = Vec::new();
        for boundary in boundaries {
            let Some(prefix) = text.get(..*boundary) else {
                continue;
            };
            let prefix = normalize(prefix);
            let before = split_cjk_aware_with_indexed_separators(&prefix, &self.indexed_separators);
            let Some(last) = before.last() else { continue };
            let position = before.len() - 1;
            if tokens
                .get(position)
                .is_some_and(|token| token.starts_with(last) && token.len() > last.len())
            {
                positions.push(position);
            }
        }
        positions.sort_unstable();
        positions.dedup();
        positions
    }

    /// Admit every actual joined token using only exact/prefix dictionary seeks.
    pub(crate) fn joined_positions_in_index(
        &self,
        text: &str,
        boundaries: &[usize],
        searcher: &tantivy::Searcher,
    ) -> Result<Vec<usize>> {
        let positions = self.joined_token_positions(text, boundaries);
        for position in &positions {
            if !self.joined_token_exists(text, *position, searcher)? {
                return Ok(Vec::new());
            }
        }
        Ok(positions)
    }

    /// Dictionary lookups only: no fuzzy automaton or first-letter fallback.
    pub(crate) fn joined_token_exists(
        &self,
        query_text: &str,
        position: usize,
        searcher: &tantivy::Searcher,
    ) -> Result<bool> {
        let normalized = normalize_for_search(
            query_text,
            &self.keep_diacritics_on_characters,
            &self.custom_normalization,
        );
        let tokens = split_cjk_aware_with_indexed_separators(
            normalized.trim_end_matches('*'),
            &self.indexed_separators,
        );
        let Some(token) = tokens.get(position) else {
            return Ok(false);
        };
        let prefix = position + 1 == tokens.len()
            && self.is_prefix_token(position, tokens.len() - 1, normalized.ends_with(' '));
        let field = if prefix {
            self.fields[0]
        } else {
            self.json_exact_field.unwrap_or(self.fields[0])
        };
        let forms = std::iter::once(token.clone()).chain(self.plural_forms_for_token(token));
        let terms: Vec<_> = forms
            .flat_map(|form| {
                let form = if prefix {
                    form
                } else {
                    self.stem_token(&form).into_owned()
                };
                self.searchable_paths.iter().map(move |path| {
                    tantivy::Term::from_field_text(field, &format!("{path}\0s{form}"))
                })
            })
            .collect();
        for segment in searcher.segment_readers() {
            let inverted = segment.inverted_index(field)?;
            for term in &terms {
                if inverted
                    .read_postings(term, tantivy::schema::IndexRecordOption::Basic)?
                    .is_some()
                {
                    return Ok(true);
                }
            }
        }
        // Longer prefixes are not stored as edge n-grams. Match the same
        // exact stem or raw dictionary prefix the parser supports, seeking
        // straight to that prefix rather than walking an edit-distance DFA.
        if prefix && token.chars().count() > crate::index::MAX_INDEXED_PREFIX_CHARS {
            let exact_field = self.json_exact_field.unwrap_or(field);
            for segment in searcher.segment_readers() {
                let inverted = segment.inverted_index(exact_field)?;
                for path in &self.searchable_paths {
                    let stemmed = self.stem_token(token);
                    let term = Self::json_path_term(exact_field, path, &stemmed);
                    if inverted
                        .read_postings(&term, tantivy::schema::IndexRecordOption::Basic)?
                        .is_some()
                    {
                        return Ok(true);
                    }
                    let raw = Self::json_path_term(exact_field, path, token);
                    let bytes = raw.serialized_value_bytes();
                    let mut stream = inverted.terms().range().ge(bytes).into_stream()?;
                    if stream.advance() && stream.key().starts_with(bytes) {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }
    /// If advanced syntax is enabled, attempt to parse the query as a quoted phrase
    /// or field-qualified expression; returns `None` if not applicable.
    pub(super) fn try_parse_advanced_syntax(
        &self,
        normalized_query_text: &str,
    ) -> Option<Result<Box<dyn TantivyQuery>>> {
        if !self.advanced_syntax {
            return None;
        }

        let (effective_phrases, effective_exclusions, effective_remaining) =
            self.enabled_syntax_parts(normalized_query_text);

        if effective_phrases.is_empty() && effective_exclusions.is_empty() {
            None
        } else {
            Some(self.parse_with_advanced_syntax(
                &effective_remaining,
                &effective_phrases,
                &effective_exclusions,
                normalized_query_text.ends_with(' '),
            ))
        }
    }

    fn enabled_syntax_parts(
        &self,
        normalized_query_text: &str,
    ) -> (Vec<String>, Vec<String>, String) {
        let (phrases, exclusions, remaining) =
            Self::preprocess_advanced_syntax(normalized_query_text);
        let effective_phrases = if self.is_advanced_feature_enabled("exactPhrase") {
            phrases
        } else {
            Vec::new()
        };
        let effective_exclusions = if self.is_advanced_feature_enabled("excludeWords") {
            exclusions
        } else {
            Vec::new()
        };
        let effective_remaining = if !self.is_advanced_feature_enabled("exactPhrase")
            || !self.is_advanced_feature_enabled("excludeWords")
        {
            self.rebuild_query_for_enabled_features(normalized_query_text)
        } else {
            remaining
        };

        (effective_phrases, effective_exclusions, effective_remaining)
    }

    /// Splits are positional queries, never manufactured quote syntax. Several
    /// source variants may produce the same text with different split pairs.
    pub(crate) fn parse_split_alternative(
        &self,
        query: &Query,
        pairs: &[crate::query::splitting::SplitPair],
    ) -> Result<Box<dyn TantivyQuery>> {
        let queries = pairs
            .iter()
            .map(|pair| self.parse_split_pair(&query.text, *pair))
            .collect::<Result<Vec<_>>>()?;
        Ok(Box::new(tantivy::query::BooleanQuery::union(queries)))
    }

    fn parse_split_pair(
        &self,
        text: &str,
        pair: crate::query::splitting::SplitPair,
    ) -> Result<Box<dyn TantivyQuery>> {
        let invalid =
            || crate::error::FlapjackError::InvalidQuery("Invalid split boundaries".into());
        let left = text.get(pair.start..pair.left_end).ok_or_else(invalid)?;
        let right = text.get(pair.left_end + 1..pair.end).ok_or_else(invalid)?;
        let normalize = |text: &str| {
            normalize_for_search(
                text,
                &self.keep_diacritics_on_characters,
                &self.custom_normalization,
            )
        };
        let halves = [left, right].map(|half| {
            split_cjk_aware_with_indexed_separators(&normalize(half), &self.indexed_separators)
        });
        if halves.iter().any(Vec::is_empty) {
            return Ok(Box::new(tantivy::query::EmptyQuery));
        }
        let mut phrases = vec![Vec::new()];
        for token in halves.into_iter().flatten() {
            let mut forms: Vec<_> = std::iter::once(token.clone())
                .chain(self.plural_forms_for_token(&token))
                .map(|form| self.stem_token(&form).into_owned())
                .collect();
            forms.sort_unstable();
            forms.dedup();
            phrases = phrases
                .into_iter()
                .flat_map(|prefix| {
                    forms.iter().map(move |form| {
                        let mut phrase = prefix.clone();
                        phrase.push(form.clone());
                        phrase
                    })
                })
                .collect();
        }
        let field = self.json_exact_field.unwrap_or(self.fields[0]);
        let mut changed_phrases = Vec::new();
        let phrase = tantivy::query::BooleanQuery::union(
            self.searchable_paths
                .iter()
                .enumerate()
                .map(|(position, path)| {
                    let queries = phrases
                        .iter()
                        .map(|tokens| {
                            let terms = tokens
                                .iter()
                                .map(|token| Self::json_path_term(field, path, token))
                                .collect();
                            Box::new(tantivy::query::PhraseQuery::new(terms))
                                as Box<dyn TantivyQuery>
                        })
                        .collect();
                    let clause: Box<dyn TantivyQuery> =
                        Box::new(tantivy::query::BooleanQuery::union(queries));
                    if self.variant_profile.is_some() {
                        changed_phrases.push(clause.box_clone());
                    }
                    self.apply_query_weight(position, clause)
                })
                .collect(),
        );
        let occur = if self.all_optional {
            tantivy::query::Occur::Should
        } else {
            tantivy::query::Occur::Must
        };
        if let Some(profile) = &self.variant_profile {
            profile.changed(occur, &tantivy::query::BooleanQuery::union(changed_phrases));
        }
        let changed = Box::new(phrase.clone());
        let mut normal: Vec<QueryClause> = vec![(occur, Box::new(phrase))];
        let after = &text[pair.end..];
        let raw_remaining = format!("{} {}", &text[..pair.start], after);
        let normalized_remaining = normalize(&raw_remaining);
        let (phrases, exclusions, remaining) = if self.advanced_syntax {
            self.enabled_syntax_parts(&normalized_remaining)
        } else {
            (Vec::new(), Vec::new(), String::new())
        };
        let has_syntax = !phrases.is_empty() || !exclusions.is_empty();
        let mut parser = self.clone_parser();
        parser.advanced_syntax = false;
        // Removing a final pair must not turn the preceding ordinary word
        // into a prefix. Excluded/quoted tail text is not an ordinary last word.
        let tail = normalize(after);
        let tail = if self.advanced_syntax {
            self.enabled_syntax_parts(&tail).2
        } else {
            tail
        };
        if self.query_type == "prefixLast"
            && split_cjk_aware_with_indexed_separators(&tail, &self.indexed_separators).is_empty()
        {
            parser.query_type = "prefixNone".into();
        }
        // Keep the existing parser's treatment of the other words, including
        // its advanced-syntax normalization and plural/typo policy.
        let other_text = if has_syntax { remaining } else { raw_remaining };
        if !other_text.trim().is_empty() {
            let other = parser.parse_fragment(&Query { text: other_text })?;
            if !other.as_any().is::<tantivy::query::AllQuery>() {
                normal.push((occur, other));
            }
        }
        let mut clauses: Vec<QueryClause> = vec![(
            tantivy::query::Occur::Must,
            Box::new(tantivy::query::BooleanQuery::new(normal)),
        )];
        // Quoted clauses stay mandatory and exclusions stay outside the
        // optional word group. Their existing matching is unchanged.
        if has_syntax {
            let syntax = self.parse_with_advanced_syntax("", &phrases, &exclusions, false)?;
            if let Some(boolean) = syntax
                .as_any()
                .downcast_ref::<tantivy::query::BooleanQuery>()
            {
                clauses.extend(
                    boolean
                        .clauses()
                        .iter()
                        .map(|(occur, query)| (*occur, query.box_clone())),
                );
            }
        }
        use crate::query::variant_gate::Reason;
        let fallback = if self.variant_optional_words || self.all_optional {
            Some(Reason::OptionalWords)
        } else if self.advanced_syntax {
            Some(Reason::AdvancedSyntax)
        } else {
            self.disable_variant_early_stop.then_some(Reason::Disabled)
        };
        Ok(crate::query::variant_gate::wrap(
            Box::new(tantivy::query::BooleanQuery::new(clauses)),
            changed,
            occur,
            fallback,
        ))
    }

    /// For single-token queries without a trailing space, emit a `ShortQueryPlaceholder`
    /// that defers expansion until a searcher is available for term enumeration.
    pub(super) fn try_parse_short_query(
        &self,
        tokens: &[String],
        has_trailing_space: bool,
    ) -> Option<Box<dyn TantivyQuery>> {
        if tokens.len() != 1 || tokens[0].chars().count() > 2 {
            return None;
        }

        tracing::trace!(
            "[PARSER] Short query detected: token={}, char_count={}, has_trailing_space={}",
            tokens[0],
            tokens[0].chars().count(),
            has_trailing_space
        );

        // A finished word, or any word under prefixNone, matches only itself.
        if has_trailing_space || !self.is_prefix_token(0, 0, false) {
            return Some(self.build_exact_short_query(&tokens[0]));
        }

        let marker = self.build_short_query_marker(&tokens[0]);
        tracing::trace!(
            "[PARSER] Creating placeholder with {} paths",
            self.searchable_paths.len()
        );
        Some(Box::new(ShortQueryPlaceholder { marker }))
    }

    fn build_short_query_marker(&self, token: &str) -> ShortQueryMarker {
        ShortQueryMarker {
            token: token.to_string(),
            paths: self.searchable_paths.clone(),
            weights: self.weights.clone(),
            field: self.fields[0],
        }
    }

    /// Build an exact-match query for a single token across all searchable paths
    /// using the JSON exact field (or primary field as fallback).
    fn build_exact_short_query(&self, token: &str) -> Box<dyn TantivyQuery> {
        let target_field = self.json_exact_field.unwrap_or(self.fields[0]);
        let field_queries: Vec<QueryClause> = self
            .searchable_paths
            .iter()
            .enumerate()
            .map(|(path_idx, path)| {
                let term_text = format!("{}\0s{}", path, token);
                let term = tantivy::Term::from_field_text(target_field, &term_text);
                let token_query: Box<dyn TantivyQuery> = Box::new(tantivy::query::TermQuery::new(
                    term,
                    tantivy::schema::IndexRecordOption::WithFreqsAndPositions,
                ));
                (
                    tantivy::query::Occur::Should,
                    self.apply_query_weight(path_idx, token_query),
                )
            })
            .collect();
        Box::new(tantivy::query::BooleanQuery::new(field_queries))
    }

    /// Build a boolean query from multiple tokens, applying per-token prefix/exact
    /// mode, word splitting, and optional-word semantics when `all_optional` is set.
    pub(super) fn build_multi_token_query(
        &self,
        normalized_query_text: &str,
        raw_query_text: &str,
        tokens: &[String],
        has_trailing_space: bool,
        joined_tokens: Option<&[usize]>,
    ) -> Box<dyn TantivyQuery> {
        tracing::trace!(
            "QueryParser: query='{}', searchable_paths={:?}, weights={:?}, tokens={:?}",
            raw_query_text,
            self.searchable_paths,
            self.weights,
            tokens
        );

        let json_search_field = self.fields[0];
        let last_idx = tokens.len() - 1;
        let word_queries: Vec<QueryClause> = tokens
            .iter()
            .enumerate()
            .map(|(token_idx, token)| {
                self.build_word_query(
                    token,
                    token_idx,
                    last_idx,
                    has_trailing_space,
                    json_search_field,
                    joined_tokens.is_some_and(|positions| positions.contains(&token_idx)),
                )
            })
            .collect();

        tracing::trace!(
            "[PARSER] multi-token parse built {} clauses for '{}'",
            word_queries.len(),
            normalized_query_text
        );
        Box::new(tantivy::query::BooleanQuery::new(word_queries))
    }

    /// Build the query clause for a single token, choosing prefix vs exact mode based
    /// on position (last token + no trailing space = prefix), and applying word splitting.
    fn build_word_query(
        &self,
        token: &str,
        token_idx: usize,
        last_idx: usize,
        has_trailing_space: bool,
        json_search_field: tantivy::schema::Field,
        joined: bool,
    ) -> QueryClause {
        let is_prefix = (!joined || token_idx == last_idx)
            && self.is_prefix_token(token_idx, last_idx, has_trailing_space);
        tracing::trace!(
            "[PARSER] token='{}' len={} is_last={} is_prefix={} query_type={}",
            token,
            token.len(),
            token_idx == last_idx,
            is_prefix,
            self.query_type
        );

        if token.chars().count() <= 2 && is_prefix {
            let marker = self.build_short_query_marker(token);
            return (
                tantivy::query::Occur::Must,
                Box::new(ShortQueryPlaceholder { marker }),
            );
        }

        let target_field = if is_prefix {
            json_search_field
        } else {
            self.json_exact_field.unwrap_or(json_search_field)
        };
        let token_lc = token.to_lowercase();
        let plural_forms = self.plural_forms_for_token(token);
        let mut changed_fields = Vec::new();
        let field_queries: Vec<QueryClause> = self
            .searchable_paths
            .iter()
            .enumerate()
            .map(|(path_idx, path)| {
                let unweighted = self.build_field_query(FieldQueryContext {
                    token,
                    token_lc: &token_lc,
                    path,
                    is_prefix,
                    target_field,
                    json_search_field,
                    plural_forms: &plural_forms,
                    joined,
                });
                if joined && self.variant_profile.is_some() {
                    changed_fields.push(unweighted.box_clone());
                }
                (
                    tantivy::query::Occur::Should,
                    self.apply_query_weight(path_idx, unweighted),
                )
            })
            .collect();

        let occur = if self.all_optional {
            tantivy::query::Occur::Should
        } else {
            tantivy::query::Occur::Must
        };
        let clause = Box::new(tantivy::query::BooleanQuery::new(field_queries));
        if joined {
            if let Some(profile) = &self.variant_profile {
                profile.changed(occur, &tantivy::query::BooleanQuery::union(changed_fields));
            }
        }
        (occur, clause)
    }

    fn is_prefix_token(&self, token_idx: usize, last_idx: usize, has_trailing_space: bool) -> bool {
        match self.query_type.as_str() {
            "prefixAll" => true,
            "prefixNone" => false,
            _ => token_idx == last_idx && !has_trailing_space,
        }
    }

    fn plural_forms_for_token(&self, token: &str) -> Vec<String> {
        self.plural_map
            .as_ref()
            .and_then(|map| map.get(token))
            .map(|forms| {
                forms
                    .iter()
                    .filter(|form| form.as_str() != token)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Build a field-level query for a single token against one searchable path,
    /// applying stemming, typo tolerance, and plural wrapping as configured.
    fn build_field_query(&self, context: FieldQueryContext<'_>) -> Box<dyn TantivyQuery> {
        let effective_token: std::borrow::Cow<str> = if context.is_prefix {
            std::borrow::Cow::Borrowed(context.token)
        } else {
            self.stem_token(context.token)
        };
        let term_text = format!("{}\0s{}", context.path, effective_token);
        let term = tantivy::Term::from_field_text(context.target_field, &term_text);
        let distance = self.typo_distance_for_path(&context);
        tracing::trace!(
            "[PARSER] token='{}' path='{}' is_prefix={} field={:?}",
            context.token,
            context.path,
            context.is_prefix,
            if context.is_prefix { "search" } else { "exact" }
        );

        let token_query = self.build_term_query(&context, term, distance);
        let token_query: Box<dyn TantivyQuery> = if context.is_prefix
            && context.token.chars().count() > crate::index::MAX_INDEXED_PREFIX_CHARS
        {
            // Existing indexes store edge prefixes only through the fixed maximum.
            // Keep exact recall independent of typo tolerance and attribute order;
            // the exact tokenizer stems, while prefix query tokens do not.
            let exact_field = self.json_exact_field.unwrap_or(context.target_field);
            let exact_token = self.stem_token(context.token);
            let exact_term = tantivy::Term::from_field_text(
                exact_field,
                &format!("{}\0s{}", context.path, exact_token),
            );
            let raw_term = Self::json_path_term(exact_field, context.path, context.token);
            Box::new(tantivy::query::BooleanQuery::new(vec![
                (tantivy::query::Occur::Should, token_query),
                (
                    tantivy::query::Occur::Should,
                    Box::new(tantivy::query::TermQuery::new(
                        exact_term,
                        tantivy::schema::IndexRecordOption::WithFreqsAndPositions,
                    )),
                ),
                // Zero edit distance enumerates true prefixes in the existing term
                // dictionary, on every segment, without changing stored n-grams.
                (
                    tantivy::query::Occur::Should,
                    Box::new(crate::query::typo_terms::CachedFuzzyTermQuery::new_prefix(
                        raw_term, 0, true,
                    )),
                ),
            ]))
        } else {
            token_query
        };
        self.wrap_plural_forms(token_query, &context)
    }

    /// Compute the allowed Levenshtein distance for a token on a given path,
    /// respecting disabled-typo attributes/words and min-word-size thresholds.
    fn typo_distance_for_path(&self, context: &FieldQueryContext<'_>) -> u8 {
        if context.joined
            || !self.typo_tolerance
            || self.disabled_typo_attrs.contains(context.path)
            || self.disabled_typo_words.contains(context.token_lc)
        {
            return 0;
        }

        if context.token.len() >= self.min_word_size_for_2_typos {
            2
        } else if context.token.len() >= self.min_word_size_for_1_typo {
            1
        } else {
            0
        }
    }

    /// A typed JSON term constrains fuzzy enumeration to this exact path.
    /// Treating path bytes as ordinary text permits typos in the field name,
    /// which can search an excluded or typo-disabled sibling attribute.
    fn json_path_term(field: tantivy::schema::Field, path: &str, token: &str) -> tantivy::Term {
        // Paths came from the dictionary: preserve literal dots/backslashes and
        // its nested U+0001 separators when passing through the public term API.
        let escaped = path.replace('\\', "\\\\").replace('.', "\\.");
        let mut term = tantivy::Term::from_field_json_path(field, &escaped, false);
        term.append_type_and_str(token);
        term
    }

    /// Build a fuzzy or exact term query for a token, adding a stripped-first-character
    /// fallback term query for short-prefix resilience when fuzzy matching is enabled.
    fn build_term_query(
        &self,
        context: &FieldQueryContext<'_>,
        term: tantivy::Term,
        distance: u8,
    ) -> Box<dyn TantivyQuery> {
        if distance == 0 {
            return Box::new(tantivy::query::TermQuery::new(
                term,
                tantivy::schema::IndexRecordOption::WithFreqsAndPositions,
            ));
        }

        let exact = Box::new(tantivy::query::TermQuery::new(
            term.clone(),
            tantivy::schema::IndexRecordOption::WithFreqsAndPositions,
        ));
        let fuzzy_field = self.json_exact_field.unwrap_or(context.target_field);
        let fuzzy_token = if context.is_prefix {
            std::borrow::Cow::Borrowed(context.token)
        } else {
            self.stem_token(context.token)
        };
        let fuzzy_term = Self::json_path_term(fuzzy_field, context.path, &fuzzy_token);
        let fuzzy = Box::new(crate::query::typo_terms::CachedFuzzyTermQuery::new(
            fuzzy_term, distance, true,
        ));
        let mut clauses: Vec<QueryClause> = vec![
            (
                tantivy::query::Occur::Should,
                exact as Box<dyn TantivyQuery>,
            ),
            (
                tantivy::query::Occur::Should,
                fuzzy as Box<dyn TantivyQuery>,
            ),
        ];
        if let Some(stripped_query) = self.build_first_character_fallback(
            context.token,
            context.path,
            context.json_search_field,
            context.is_prefix,
        ) {
            clauses.push((tantivy::query::Occur::Should, stripped_query));
        }
        Box::new(tantivy::query::BooleanQuery::new(clauses))
    }

    /// Build a fallback query that drops the first character from the token and searches
    /// the search field for the remaining suffix, helping prefix queries survive a typo
    /// or omission in the first character.
    fn build_first_character_fallback(
        &self,
        token: &str,
        path: &str,
        json_search_field: tantivy::schema::Field,
        is_prefix: bool,
    ) -> Option<Box<dyn TantivyQuery>> {
        if !is_prefix || token.len() < 4 {
            return None;
        }

        let stripped = &token[token
            .char_indices()
            .nth(1)
            .map(|(index, _)| index)
            .unwrap_or(1)..];
        if stripped.len() < 3 {
            return None;
        }

        let stripped_term_text = format!("{}\0s{}", path, stripped);
        let stripped_term = tantivy::Term::from_field_text(json_search_field, &stripped_term_text);
        Some(Box::new(tantivy::query::TermQuery::new(
            stripped_term,
            tantivy::schema::IndexRecordOption::WithFreqsAndPositions,
        )))
    }

    /// Wrap a token query with OR-combined plural/singular alternatives from the
    /// plural map, so both "shoe" and "shoes" match regardless of query form.
    fn wrap_plural_forms(
        &self,
        token_query: Box<dyn TantivyQuery>,
        context: &FieldQueryContext<'_>,
    ) -> Box<dyn TantivyQuery> {
        if context.plural_forms.is_empty() {
            return token_query;
        }

        let mut plural_clauses: Vec<QueryClause> =
            vec![(tantivy::query::Occur::Should, token_query)];
        for plural in context.plural_forms {
            let effective_plural: std::borrow::Cow<'_, str> = if context.is_prefix {
                std::borrow::Cow::Borrowed(plural.as_str())
            } else {
                self.stem_token(plural)
            };
            let plural_term_text = format!("{}\0s{}", context.path, effective_plural);
            let plural_term =
                tantivy::Term::from_field_text(context.target_field, &plural_term_text);
            let plural_query: Box<dyn TantivyQuery> = Box::new(tantivy::query::TermQuery::new(
                plural_term,
                tantivy::schema::IndexRecordOption::WithFreqsAndPositions,
            ));
            plural_clauses.push((tantivy::query::Occur::Should, plural_query));
        }

        Box::new(tantivy::query::BooleanQuery::new(plural_clauses))
    }

    fn apply_query_weight(
        &self,
        path_idx: usize,
        token_query: Box<dyn TantivyQuery>,
    ) -> Box<dyn TantivyQuery> {
        let weight = self.weights.get(path_idx).copied().unwrap_or(1.0);
        if weight == 1.0 {
            token_query
        } else {
            Box::new(tantivy::query::BoostQuery::new(token_query, weight))
        }
    }

    /// Rebuild query text treating disabled advanced syntax features as regular text.
    fn rebuild_query_for_enabled_features(&self, text: &str) -> String {
        let exact_phrase_enabled = self.is_advanced_feature_enabled("exactPhrase");
        let exclude_words_enabled = self.is_advanced_feature_enabled("excludeWords");

        let mut remaining = String::new();
        let mut chars = text.chars().peekable();
        while let Some(&c) = chars.peek() {
            if c == '"' {
                if exact_phrase_enabled {
                    chars.next();
                    while let Some(&nc) = chars.peek() {
                        if nc == '"' {
                            chars.next();
                            break;
                        }
                        chars.next();
                    }
                } else {
                    chars.next();
                    while let Some(&nc) = chars.peek() {
                        if nc == '"' {
                            chars.next();
                            break;
                        }
                        remaining.push(nc);
                        chars.next();
                    }
                }
            } else if c == '-' && (remaining.is_empty() || remaining.ends_with(' ')) {
                if exclude_words_enabled {
                    chars.next();
                    while let Some(&nc) = chars.peek() {
                        if nc.is_whitespace() {
                            break;
                        }
                        chars.next();
                    }
                } else {
                    chars.next();
                    while let Some(&nc) = chars.peek() {
                        if nc.is_whitespace() {
                            break;
                        }
                        remaining.push(nc);
                        chars.next();
                    }
                }
            } else {
                remaining.push(c);
                chars.next();
            }
        }
        remaining.trim().to_string()
    }

    pub fn fields(&self) -> &[tantivy::schema::Field] {
        &self.fields
    }

    pub fn extract_terms(&self, query: &Query) -> Vec<String> {
        split_cjk_aware_with_indexed_separators(
            &normalize_for_search(
                &query.text,
                &self.keep_diacritics_on_characters,
                &self.custom_normalization,
            ),
            &self.indexed_separators,
        )
        .into_iter()
        .map(|s| s.trim_matches(|c: char| !c.is_alphanumeric()).to_string())
        .filter(|s| !s.is_empty())
        .collect()
    }

    /// Extract "quoted phrases" and -exclusion terms from query text.
    pub(super) fn preprocess_advanced_syntax(text: &str) -> (Vec<String>, Vec<String>, String) {
        let mut phrases = Vec::new();
        let mut exclusions = Vec::new();
        let mut remaining = String::new();

        let mut chars = text.chars().peekable();
        while let Some(&c) = chars.peek() {
            if c == '"' {
                chars.next();
                let mut phrase = String::new();
                while let Some(&nc) = chars.peek() {
                    if nc == '"' {
                        chars.next();
                        break;
                    }
                    phrase.push(nc);
                    chars.next();
                }
                let trimmed = phrase.trim().to_string();
                if !trimmed.is_empty() {
                    phrases.push(trimmed);
                }
            } else if c == '-' && (remaining.is_empty() || remaining.ends_with(' ')) {
                chars.next();
                let mut word = String::new();
                while let Some(&nc) = chars.peek() {
                    if nc.is_whitespace() {
                        break;
                    }
                    word.push(nc);
                    chars.next();
                }
                if !word.is_empty() {
                    exclusions.push(word);
                }
            } else {
                remaining.push(c);
                chars.next();
            }
        }
        (phrases, exclusions, remaining.trim().to_string())
    }

    /// Build a query combining phrases (Must), exclusions (MustNot), and remaining text.
    fn parse_with_advanced_syntax(
        &self,
        remaining_text: &str,
        phrases: &[String],
        exclusions: &[String],
        _has_trailing_space: bool,
    ) -> Result<Box<dyn TantivyQuery>> {
        let json_search_field = self.fields[0];
        let exact_field = self.json_exact_field.unwrap_or(json_search_field);

        let mut clauses: Vec<(tantivy::query::Occur, Box<dyn TantivyQuery>)> = Vec::new();

        // Parse remaining text as a normal query
        if !remaining_text.trim().is_empty() {
            let sub_query = Query {
                text: remaining_text.to_string(),
            };
            let normal_parser = QueryParser {
                advanced_syntax: false,
                ..self.clone_parser()
            };
            if let Ok(q) = normal_parser.parse(&sub_query) {
                clauses.push((tantivy::query::Occur::Must, q));
            }
        }

        // Phrase queries: all words in the phrase must match (exact, on same field paths)
        for phrase in phrases {
            let words: Vec<String> = phrase
                .to_lowercase()
                .split_whitespace()
                .map(|s| s.to_string())
                .collect();
            if words.is_empty() {
                continue;
            }
            let mut phrase_clauses: Vec<(tantivy::query::Occur, Box<dyn TantivyQuery>)> =
                Vec::new();
            for word in &words {
                let mut field_queries: Vec<(tantivy::query::Occur, Box<dyn TantivyQuery>)> =
                    Vec::new();
                for (path_idx, path) in self.searchable_paths.iter().enumerate() {
                    let term_text = format!("{}\0s{}", path, word);
                    let term = tantivy::Term::from_field_text(exact_field, &term_text);
                    let tq: Box<dyn TantivyQuery> = Box::new(tantivy::query::TermQuery::new(
                        term,
                        tantivy::schema::IndexRecordOption::WithFreqs,
                    ));
                    let weight = self.weights.get(path_idx).copied().unwrap_or(1.0);
                    field_queries.push((
                        tantivy::query::Occur::Should,
                        Box::new(tantivy::query::BoostQuery::new(tq, weight)),
                    ));
                }
                phrase_clauses.push((
                    tantivy::query::Occur::Must,
                    Box::new(tantivy::query::BooleanQuery::new(field_queries)),
                ));
            }
            clauses.push((
                tantivy::query::Occur::Must,
                Box::new(tantivy::query::BooleanQuery::new(phrase_clauses)),
            ));
        }

        // Exclusion queries: MustNot for each excluded term
        for exclusion in exclusions {
            let word = exclusion.to_lowercase();
            let mut field_queries: Vec<(tantivy::query::Occur, Box<dyn TantivyQuery>)> = Vec::new();
            for path in &self.searchable_paths {
                let term_text = format!("{}\0s{}", path, word);
                let term = tantivy::Term::from_field_text(exact_field, &term_text);
                let tq: Box<dyn TantivyQuery> = Box::new(tantivy::query::TermQuery::new(
                    term,
                    tantivy::schema::IndexRecordOption::WithFreqs,
                ));
                field_queries.push((tantivy::query::Occur::Should, tq));
            }
            clauses.push((
                tantivy::query::Occur::MustNot,
                Box::new(tantivy::query::BooleanQuery::new(field_queries)),
            ));
        }

        if clauses.is_empty() {
            return Ok(Box::new(tantivy::query::AllQuery));
        }

        Ok(Box::new(tantivy::query::BooleanQuery::new(clauses)))
    }

    /// Clone parser fields without the Clone trait (for recursion avoidance)
    pub(crate) fn profiled(
        &self,
        profile: std::sync::Arc<crate::query::diagnostics::Variant>,
    ) -> QueryParser {
        let mut parser = self.clone_parser();
        parser.variant_profile = Some(profile);
        parser
    }

    fn clone_parser(&self) -> QueryParser {
        QueryParser {
            variant_profile: self.variant_profile.clone(),
            fields: self.fields.clone(),
            json_exact_field: self.json_exact_field,
            weights: self.weights.clone(),
            searchable_paths: self.searchable_paths.clone(),
            query_type: self.query_type.clone(),
            plural_map: self.plural_map.clone(),
            indexed_separators: self.indexed_separators.clone(),
            keep_diacritics_on_characters: self.keep_diacritics_on_characters.clone(),
            custom_normalization: self.custom_normalization.clone(),
            disabled_typo_words: self.disabled_typo_words.clone(),
            disabled_typo_attrs: self.disabled_typo_attrs.clone(),
            typo_tolerance: self.typo_tolerance,
            min_word_size_for_1_typo: self.min_word_size_for_1_typo,
            min_word_size_for_2_typos: self.min_word_size_for_2_typos,
            all_optional: self.all_optional,
            variant_optional_words: self.variant_optional_words,
            disable_variant_early_stop: self.disable_variant_early_stop,
            advanced_syntax: self.advanced_syntax,
            advanced_syntax_features: self.advanced_syntax_features.clone(),
            stemmer_language: self.stemmer_language,
        }
    }
}

/// The parser's view of one execution for the tag route.
pub(crate) struct ParserRouteFacts {
    pub tokens: Vec<String>,
    pub has_trailing_space: bool,
    /// Each token's prefix flag, as `build_word_query` sets it.
    pub prefixes: Vec<bool>,
    pub query_type: String,
    pub plural_forms: bool,
    pub stemmer: bool,
    pub all_optional: bool,
    pub typo_tolerance: bool,
    pub typo_disabled: bool,
    pub tokenization_changed: bool,
    pub advanced_syntax: bool,
}

impl QueryParser {
    /// The parser's view of `text` for the tag route: tokens, trailing space
    /// and prefix flags exactly as `parse` computes them, and the parser
    /// settings the route reads.
    pub(crate) fn route_facts(&self, text: &str) -> ParserRouteFacts {
        let normalized = normalize_for_search(
            text,
            &self.keep_diacritics_on_characters,
            &self.custom_normalization,
        );
        let has_trailing_space = normalized.ends_with(' ');
        let trimmed = normalized.trim_end_matches('*').to_string();
        let tokens = split_cjk_aware_with_indexed_separators(&trimmed, &self.indexed_separators);
        let last = tokens.len().saturating_sub(1);
        let prefixes = (0..tokens.len())
            .map(|at| self.is_prefix_token(at, last, has_trailing_space))
            .collect();
        let plural_forms = tokens
            .iter()
            .any(|token| !self.plural_forms_for_token(token).is_empty());
        ParserRouteFacts {
            tokens,
            has_trailing_space,
            prefixes,
            query_type: self.query_type.clone(),
            plural_forms,
            stemmer: self.stemmer_language.is_some(),
            all_optional: self.all_optional,
            typo_tolerance: self.typo_tolerance,
            typo_disabled: !self.disabled_typo_words.is_empty()
                || !self.disabled_typo_attrs.is_empty(),
            tokenization_changed: !self.indexed_separators.is_empty()
                || !self.keep_diacritics_on_characters.is_empty()
                || !self.custom_normalization.is_empty(),
            advanced_syntax: self.advanced_syntax,
        }
    }

    /// The clauses `parse` would build for one plain word, as data: per path
    /// the typo distance `typo_distance_for_path` gives it. `alone`: the word
    /// is the whole query, so a 1-2 letter word is a short query (no typos)
    /// whatever its prefix flag; among several words only a prefix one is.
    pub(crate) fn tag_spec(
        &self,
        token: &str,
        prefix: bool,
        alone: bool,
    ) -> Option<crate::index::manager::tagged_word::WordSpec> {
        let exact_field = self.json_exact_field?;
        let search_field = self.fields[0];
        let token_lc = token.to_lowercase();
        let short = token.chars().count() <= 2;
        let paths = self
            .searchable_paths
            .iter()
            .map(|path| {
                let distance = if short && (prefix || alone) {
                    0
                } else {
                    self.typo_distance_for_path(&FieldQueryContext {
                        token,
                        token_lc: &token_lc,
                        path,
                        is_prefix: prefix,
                        target_field: search_field,
                        json_search_field: search_field,
                        plural_forms: &[],
                        joined: false,
                    })
                };
                (path.clone(), distance)
            })
            .collect();
        Some(crate::index::manager::tagged_word::WordSpec {
            word: token.to_string(),
            prefix,
            short: short && prefix,
            search_field,
            exact_field,
            paths,
            min1: self.min_word_size_for_1_typo,
            min2: self.min_word_size_for_2_typos,
        })
    }
}
