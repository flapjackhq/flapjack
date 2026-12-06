//! Utilities for translating between Algolia-style hierarchical facet values and Tantivy facet path representations.
use crate::error::{FlapjackError, Result};
use serde_json::{Map, Value};

/// Longest facet value kept, in characters (Algolia: "Each facet value is
/// truncated to a maximum of 1,000 characters", api-parameters/facets).
pub const MAX_FACET_VALUE_CHARS: usize = 1000;

/// The facet value a string record value is counted and filtered under: its
/// first 1,000 characters. The cut is by characters, never by bytes, so it can
/// never land inside a multi-byte character.
pub fn cut_facet_value(value: &str) -> &str {
    // A string of at most 1,000 bytes has at most 1,000 characters.
    if value.len() <= MAX_FACET_VALUE_CHARS {
        return value;
    }
    match value.char_indices().nth(MAX_FACET_VALUE_CHARS) {
        Some((end, _)) => &value[..end],
        None => value,
    }
}

/// Whether `value` has at least 1,000 characters, so it may be the cut form of
/// a longer record value (or longer than the cut itself).
pub fn reaches_facet_cut(value: &str) -> bool {
    value.len() >= MAX_FACET_VALUE_CHARS && value.chars().nth(MAX_FACET_VALUE_CHARS - 1).is_some()
}

/// The `_facets` path a string value of `field_name` is indexed under. The
/// filter compiler builds its long-value term with this same function, so a
/// filter on the cut value finds exactly what indexing stored.
pub fn facet_value_path(field_name: &str, value: &str) -> String {
    format!("/{}/{}", field_name, cut_facet_value(value))
}

pub fn is_hierarchical_facet(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.keys().any(|k| k.starts_with("lvl")),
        _ => false,
    }
}

pub fn algolia_to_tantivy_path(field_name: &str, algolia_value: &str) -> String {
    let path = algolia_value.replace(" > ", "/");
    format!("/{}/{}", field_name, path)
}

pub fn tantivy_to_algolia_path(tantivy_path: &str) -> String {
    tantivy_path.trim_start_matches('/').replace('/', " > ")
}

/// Return the string value associated with the highest-numbered `lvlN` key in a JSON object map.
///
/// Iterates all keys matching the pattern `lvl<N>` where `N` is a parseable integer, and returns the string value of the key with the largest `N`.
///
/// # Arguments
///
/// * `obj` - A JSON object map expected to contain hierarchical level keys (e.g. `lvl0`, `lvl1`, `lvl2`).
///
/// # Returns
///
/// `Some(value)` for the deepest level found, or `None` if no `lvlN` keys exist or the deepest value is not a string.
pub fn extract_deepest_level(obj: &Map<String, Value>) -> Option<String> {
    let mut max_level = -1;
    let mut deepest = None;

    for (key, val) in obj {
        if let Some(suffix) = key.strip_prefix("lvl") {
            if let Ok(level) = suffix.parse::<i32>() {
                if level > max_level {
                    max_level = level;
                    deepest = val.as_str().map(String::from);
                }
            }
        }
    }

    deepest
}

/// Convert a facet value into Tantivy-style path strings based on its JSON type.
///
/// For objects with hierarchical levels (e.g. `lvl0`, `lvl1`), each key-value pair produces a path like `/<field>.<key>/<value>`. For plain strings, delegates to `algolia_to_tantivy_path`. For arrays, converts each string element independently.
///
/// # Arguments
///
/// * `field_name` - The facet field name used as the path prefix.
/// * `value` - A JSON value that may be an object (hierarchical), string, or array of strings.
///
/// # Returns
///
/// A vector of Tantivy-style facet path strings.
///
/// # Errors
///
/// Returns `FlapjackError::InvalidDocument` if `value` is not an object, string, or array.
pub fn extract_facet_paths(field_name: &str, value: &Value) -> Result<Vec<String>> {
    match value {
        Value::Object(map) => {
            let mut paths = Vec::new();
            let _is_hier = map.keys().any(|k| k.starts_with("lvl"));
            for (key, val) in map {
                if let Some(s) = val.as_str() {
                    let nested_field = format!("{}.{}", field_name, key);
                    // Same cut as every other string facet value: the filter
                    // compiler builds its long-value term with this function.
                    paths.push(facet_value_path(&nested_field, s));
                }
            }
            Ok(paths)
        }
        Value::String(s) => Ok(vec![algolia_to_tantivy_path(field_name, s)]),
        Value::Array(arr) => {
            let mut paths = Vec::new();
            for item in arr {
                if let Some(s) = item.as_str() {
                    paths.push(algolia_to_tantivy_path(field_name, s));
                }
            }
            Ok(paths)
        }
        _ => Err(FlapjackError::InvalidDocument(format!(
            "Invalid facet value type for field {}",
            field_name
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_algolia_to_tantivy() {
        assert_eq!(
            algolia_to_tantivy_path("categories", "Electronics > Computers"),
            "/categories/Electronics/Computers"
        );
    }

    #[test]
    fn test_deepest_level_extraction() {
        let obj = json!({
            "lvl0": "Electronics",
            "lvl1": "Electronics > Computers",
            "lvl2": "Electronics > Computers > Laptops"
        });

        let map = obj.as_object().unwrap();
        let deepest = extract_deepest_level(map).unwrap();
        assert_eq!(deepest, "Electronics > Computers > Laptops");
    }

    #[test]
    fn test_extract_facet_paths() {
        let obj = json!({
            "lvl0": "Electronics",
            "lvl1": "Electronics > Computers"
        });

        let paths = extract_facet_paths("categories", &obj).unwrap();
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&"/categories.lvl0/Electronics".to_string()));
        assert!(paths.contains(&"/categories.lvl1/Electronics > Computers".to_string()));
    }

    fn char_count(s: &str) -> usize {
        s.chars().count()
    }

    #[test]
    fn cut_keeps_values_up_to_1000_characters_whatever_their_bytes() {
        for value in [
            "a".repeat(1000),
            "\u{e9}".repeat(600),
            "\u{e9}".repeat(1000),
            "a".to_string() + &"\u{e9}".repeat(600),
            "a".to_string() + &"\u{1F600}".repeat(400),
        ] {
            assert_eq!(
                cut_facet_value(&value),
                value,
                "{} chars",
                char_count(&value)
            );
        }
    }

    #[test]
    fn cut_drops_everything_after_the_1000th_character() {
        for (value, expected) in [
            ("a".repeat(1001), "a".repeat(1000)),
            ("\u{e9}".repeat(1001), "\u{e9}".repeat(1000)),
            (
                "a".to_string() + &"\u{1F600}".repeat(1200),
                "a".to_string() + &"\u{1F600}".repeat(999),
            ),
        ] {
            assert_eq!(cut_facet_value(&value), expected);
        }
        assert_eq!(
            facet_value_path("brand", &"\u{e9}".repeat(1001)),
            format!("/brand/{}", "\u{e9}".repeat(1000))
        );
    }

    /// Random strings of mixed 1- to 4-byte characters around the limit: the
    /// cut never panics, is a prefix of the input, keeps at most 1,000
    /// characters, and keeps the whole input when it has no more than that.
    #[test]
    fn cut_of_random_mixed_width_strings_is_a_char_prefix_of_at_most_1000() {
        use rand::{Rng, SeedableRng};
        const ALPHABET: [char; 8] = [
            'a',
            'Z',
            '\u{e9}',
            '\u{3a9}',
            '\u{20ac}',
            '\u{4e2d}',
            '\u{1F600}',
            '\u{10348}',
        ];
        let mut rng = rand::rngs::StdRng::seed_from_u64(0x0f0c_e7c0);
        for _ in 0..2000 {
            let len = rng.gen_range(990..=1010);
            let value: String = (0..len)
                .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())])
                .collect();
            let cut = std::panic::catch_unwind(|| cut_facet_value(&value).to_string())
                .unwrap_or_else(|_| {
                    panic!("cut panicked on {} chars / {} bytes", len, value.len())
                });
            assert!(value.starts_with(&cut));
            assert_eq!(char_count(&cut), len.min(MAX_FACET_VALUE_CHARS));
        }
    }
}
