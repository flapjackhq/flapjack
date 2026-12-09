use super::super::*;

// ── extract_index_name ──

#[test]
fn extract_index_name_valid() {
    assert_eq!(
        extract_index_name("/1/indexes/products/query"),
        Some("products".to_string())
    );
}

#[test]
fn extract_index_name_just_index() {
    assert_eq!(
        extract_index_name("/1/indexes/myindex"),
        Some("myindex".to_string())
    );
}

#[test]
fn extract_index_name_queries_is_literal() {
    assert_eq!(
        extract_index_name("/1/indexes/queries"),
        Some("queries".to_string())
    );
}

#[test]
fn extract_index_name_objects_is_literal() {
    assert_eq!(
        extract_index_name("/1/indexes/objects"),
        Some("objects".to_string())
    );
}

#[test]
fn extract_index_name_star_is_literal() {
    // Extraction does not decide route exemptions. Only the method/full-path
    // allowlist can delegate a multi-index request to its body preflight.
    assert_eq!(
        extract_index_name("/1/indexes/*/queries"),
        Some("*".to_string())
    );
    assert_eq!(extract_index_name("/1/indexes/*"), Some("*".to_string()));
}

#[test]
fn extract_index_name_too_short() {
    assert_eq!(extract_index_name("/1/indexes"), None);
}

#[test]
fn extract_index_name_wrong_prefix() {
    assert_eq!(extract_index_name("/2/indexes/foo"), None);
}
