use tantivy::schema::{Field, IndexRecordOption};
use tantivy::Searcher;

/// Check if a token exists as an exact word in any searchable path.
/// Uses `_json_exact` field (not `_json_search` which has edge-ngrams).
fn term_exists(
    searcher: &Searcher,
    json_exact_field: Field,
    searchable_paths: &[String],
    token: &str,
) -> bool {
    for segment_reader in searcher.segment_readers() {
        let inv_index = match segment_reader.inverted_index(json_exact_field) {
            Ok(idx) => idx,
            Err(_) => continue,
        };
        for path in searchable_paths.iter().take(3) {
            let term_text = format!("{}\0s{}", path, token);
            let term = tantivy::Term::from_field_text(json_exact_field, &term_text);
            if let Ok(Some(_)) = inv_index.read_postings(&term, IndexRecordOption::Basic) {
                return true;
            }
        }
    }
    false
}

/// The same bounded candidate halves serve dictionary admission and plural folding.
pub(crate) fn split_candidates(token: &str) -> impl Iterator<Item = (String, String)> {
    let chars: Vec<char> = token.to_lowercase().chars().collect();
    let last = 12.min(chars.len().saturating_sub(2));
    (2..=last).map(move |at| (chars[..at].iter().collect(), chars[at..].iter().collect()))
}

/// Generate split alternatives for a query.
/// For each token >= 4 chars, tries all 2-part splits where both halves >= 2 chars
/// and both exist in the index. Takes the first valid split per token.
fn generate_split_alternatives(
    tokens: &[&str],
    searcher: &Searcher,
    json_exact_field: Field,
    searchable_paths: &[String],
) -> Vec<Alternative> {
    let mut alternatives = Vec::new();

    for (i, token) in tokens.iter().enumerate() {
        for (first, second) in split_candidates(token) {
            if term_exists(searcher, json_exact_field, searchable_paths, &first)
                && term_exists(searcher, json_exact_field, searchable_paths, &second)
            {
                let mut alt_tokens: Vec<String> = Vec::with_capacity(tokens.len() + 1);
                for (j, t) in tokens.iter().enumerate() {
                    if j == i {
                        alt_tokens.push(first.clone());
                        alt_tokens.push(second.clone());
                    } else {
                        alt_tokens.push(t.to_lowercase());
                    }
                }
                let start = alt_tokens[..i]
                    .iter()
                    .map(|token| token.len() + 1)
                    .sum::<usize>();
                let left_end = start + first.len();
                alternatives.push(Alternative {
                    text: alt_tokens.join(" "),
                    join_boundaries: Vec::new(),
                    split: Some(SplitPair {
                        start,
                        left_end,
                        end: left_end + 1 + second.len(),
                    }),
                });
                break;
            }
        }
    }

    alternatives
}

/// Byte boundaries of the two adjacent words in a generated alternative.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SplitPair {
    pub start: usize,
    pub left_end: usize,
    pub end: usize,
}

/// A split or concatenation, retaining its meaning independently of query syntax.
pub(crate) struct Alternative {
    pub text: String,
    pub join_boundaries: Vec<usize>,
    pub split: Option<SplitPair>,
}

/// Generate concatenation alternatives for a query.
/// Bi-gram: concatenate adjacent pairs (first 5 tokens only).
/// All-word: concatenate all tokens if >= 3.
fn generate_concat_candidates(tokens: &[&str]) -> Vec<(String, Vec<usize>)> {
    let mut alternatives = Vec::new();
    if tokens.len() < 2 {
        return alternatives;
    }

    // Bi-gram concatenation for first 5 tokens
    let bigram_limit = tokens.len().min(5);
    for i in 0..bigram_limit.saturating_sub(1) {
        let concat = format!(
            "{}{}",
            tokens[i].to_lowercase(),
            tokens[i + 1].to_lowercase()
        );
        let mut alt_tokens: Vec<String> = Vec::with_capacity(tokens.len());
        for (j, t) in tokens.iter().enumerate() {
            if j == i {
                alt_tokens.push(concat.clone());
            } else if j == i + 1 {
                continue;
            } else {
                alt_tokens.push(t.to_lowercase());
            }
        }
        let boundary = alt_tokens[..i]
            .iter()
            .map(|token| token.len() + 1)
            .sum::<usize>()
            + tokens[i].to_lowercase().len();
        alternatives.push((alt_tokens.join(" "), vec![boundary]));
    }

    // All-word concatenation if >= 3 tokens
    if tokens.len() >= 3 {
        let mut all_concat = String::new();
        let mut boundaries = Vec::with_capacity(tokens.len() - 1);
        for (position, token) in tokens.iter().enumerate() {
            all_concat.push_str(&token.to_lowercase());
            if position + 1 < tokens.len() {
                boundaries.push(all_concat.len());
            }
        }
        alternatives.push((all_concat, boundaries));
    }

    alternatives
}

/// Generate all split and concat alternatives for a query string.
/// Returns alternative query strings (not including the original).
pub(crate) fn generate_alternatives(
    query_text: &str,
    searcher: &Searcher,
    json_exact_field: Field,
    searchable_paths: &[String],
) -> Vec<Alternative> {
    let tokens: Vec<&str> = query_text.split_whitespace().collect();
    if tokens.is_empty() {
        return Vec::new();
    }

    let mut alternatives = Vec::new();
    alternatives.extend(generate_split_alternatives(
        &tokens,
        searcher,
        json_exact_field,
        searchable_paths,
    ));
    alternatives.extend(generate_concat_candidates(&tokens).into_iter().map(
        |(mut text, boundaries)| {
            // A completed last word must not turn into a prefix after joining.
            if query_text.ends_with(' ') {
                text.push(' ');
            }
            Alternative {
                text,
                join_boundaries: boundaries,
                split: None,
            }
        },
    ));
    alternatives
}

#[cfg(test)]
fn generate_concat_alternatives(tokens: &[&str]) -> Vec<String> {
    generate_concat_candidates(tokens)
        .into_iter()
        .map(|(text, _)| text)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concat_two_words() {
        let alts = generate_concat_alternatives(&["blue", "tooth"]);
        assert_eq!(alts, vec!["bluetooth"]);
    }

    #[test]
    fn concat_three_words() {
        let alts = generate_concat_alternatives(&["ice", "cream", "cone"]);
        assert!(alts.contains(&"icecream cone".to_string()));
        assert!(alts.contains(&"ice creamcone".to_string()));
        assert!(alts.contains(&"icecreamcone".to_string()));
    }

    #[test]
    fn concat_respects_5_token_limit() {
        let alts = generate_concat_alternatives(&["a", "b", "c", "d", "e", "f", "g"]);
        // 4 bi-grams (pairs within first 5 tokens) + 1 all-word
        assert_eq!(alts.len(), 5);
    }

    #[test]
    fn concat_single_token() {
        assert!(generate_concat_alternatives(&["hello"]).is_empty());
    }

    #[test]
    fn concat_empty() {
        assert!(generate_concat_alternatives(&[]).is_empty());
    }
}
