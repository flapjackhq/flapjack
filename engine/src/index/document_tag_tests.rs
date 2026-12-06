//! Facts about integer terms in the text-indexed `_json_exact` field that the
//! one-word marker and the segment stamp rely on. These tests write the
//! integer object by hand, so they check Tantivy and today's readers, not the
//! production writer.
use crate::index::settings::IndexSettings;
use crate::index::{Index, SearchOptions};
use crate::types::Document;
use crate::IndexManager;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
use tantivy::schema::OwnedValue;
use tantivy::Term;

/// Records with one-word, multi-word, nested, array, empty and punctuation
/// values, and attributes named like the marker and stamp keys.
fn corpus() -> Vec<serde_json::Value> {
    let mut records = Vec::new();
    let words = [
        "anchor",
        "harbor",
        "lighthouse",
        "seaside",
        "sea",
        "side",
        "marine",
    ];
    for i in 0..60usize {
        let a = words[i % words.len()];
        let b = words[(i * 3 + 1) % words.len()];
        let mut record = json!({
            "objectID": format!("r{i:03}"),
            "title": if i % 3 == 0 { a.to_string() } else { format!("{a} {b}") },
            "body": format!("{b} {a} {b}"),
            "brand": {"name": if i % 2 == 0 { b } else { "-- ++" }},
            "tags": if i % 4 == 0 { json!([a]) } else { json!([a, b]) },
            "price": i,
        });
        if i % 5 == 0 {
            record["\u{2}tags"] = json!(format!("{a}"));
            record["\u{2}alone"] = json!({"title": format!("{b}")});
        }
        if i % 7 == 0 {
            record["title"] = json!("");
        }
        records.push(record);
    }
    records
}

/// The integer object a stamped writer adds: a stamp and, per one-word leaf,
/// an integer standing for the token.
fn integer_object(record: &serde_json::Value) -> BTreeMap<String, OwnedValue> {
    let mut object = BTreeMap::new();
    object.insert("\u{2}tags".to_string(), OwnedValue::I64(1));
    if let Some(title) = record["title"].as_str() {
        if !title.is_empty() && !title.contains(' ') {
            object.insert(
                "\u{2}alone".to_string(),
                OwnedValue::Object(vec![(
                    "title".to_string(),
                    OwnedValue::I64(fake_hash(title)),
                )]),
            );
        }
    }
    object
}

/// Any value whose serialized first byte is a UTF-8 continuation byte.
fn fake_hash(token: &str) -> i64 {
    (token
        .bytes()
        .fold(7u64, |h, b| h.wrapping_mul(31).wrapping_add(b as u64))
        & 0x3FFF_FFFF_FFFF_FFFF) as i64
}

fn build(manager: &IndexManager, tenant: &str, with_integers: bool) -> Arc<Index> {
    manager.create_tenant(tenant).unwrap();
    let index = manager.get_or_load(tenant).unwrap();
    let exact = index.inner().schema().get_field("_json_exact").unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 31_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    let settings = IndexSettings::default();
    for (i, record) in corpus().into_iter().enumerate() {
        let doc = Document::from_json(&record).unwrap();
        let mut converted = index
            .converter()
            .to_tantivy_unstamped(&doc, Some(&settings))
            .unwrap();
        if with_integers {
            converted.add_object(exact, integer_object(&record));
        }
        writer.add_document(converted).unwrap();
        if i % 25 == 24 {
            writer.commit().unwrap();
        }
    }
    writer.commit().unwrap();
    drop(writer);
    index.reload().unwrap().build();
    index.invalidate_searchable_paths_cache();
    index
}

fn integer_key(exact: tantivy::schema::Field, segments: &[&str], value: i64) -> Vec<u8> {
    let escaped: Vec<String> = segments
        .iter()
        .map(|s| s.replace('\\', "\\\\").replace('.', "\\."))
        .collect();
    let mut term = Term::from_field_json_path(exact, &escaped.join("."), false);
    term.append_type_and_fast_value(value);
    term.serialized_value_bytes().to_vec()
}

#[tokio::test]
async fn integer_terms_in_the_exact_field_are_written_read_back_and_invisible() {
    let temp = tempfile::TempDir::new().unwrap();
    let manager = IndexManager::new(temp.path());
    let plain = build(&manager, "plain", false);
    let tagged = build(&manager, "tagged", true);

    // Written and read back: the stamp on every record of every segment, the
    // marker on exactly the one-word titles.
    let searcher = tagged.reader().searcher();
    assert!(searcher.segment_readers().len() > 1);
    let exact = tagged.inner().schema().get_field("_json_exact").unwrap();
    let stamp = integer_key(exact, &["\u{2}tags"], 1);
    let mut marked = 0;
    for reader in searcher.segment_readers() {
        let terms = reader.inverted_index(exact).unwrap();
        let info = terms.terms().get(&stamp).unwrap().expect("stamp term");
        assert_eq!(info.doc_freq, reader.max_doc());
        for word in [
            "anchor",
            "harbor",
            "lighthouse",
            "seaside",
            "sea",
            "side",
            "marine",
        ] {
            let key = integer_key(exact, &["\u{2}alone", "title"], fake_hash(word));
            if let Some(info) = terms.terms().get(&key).unwrap() {
                marked += info.doc_freq;
            }
        }
    }
    let one_word_titles = corpus()
        .iter()
        .filter(|r| {
            r["title"]
                .as_str()
                .is_some_and(|t| !t.is_empty() && !t.contains(' '))
        })
        .count();
    assert_eq!(marked as usize, one_word_titles);

    // Invisible to discovery.
    assert_eq!(plain.searchable_paths(), tagged.searchable_paths());
    assert!(tagged
        .searchable_paths()
        .iter()
        .all(|p| !p.contains("\u{2}tags\u{1}")));

    // No per-record length for a JSON field, so BM25's length term is constant
    // per index; integer terms only raise the total token count (D5).
    let plain_searcher = plain.reader().searcher();
    for (a, b) in plain_searcher
        .segment_readers()
        .iter()
        .zip(searcher.segment_readers())
    {
        assert!(a.fieldnorms_readers().get_field(exact).unwrap().is_none());
        assert!(b.fieldnorms_readers().get_field(exact).unwrap().is_none());
        let extra = b.inverted_index(exact).unwrap().total_num_tokens()
            - a.inverted_index(exact).unwrap().total_num_tokens();
        assert!(extra >= u64::from(b.max_doc()), "stamps count as tokens");
    }

    // Invisible to every reader of today's path: whole word, prefix, typo
    // walk, first letter dropped, short-word expansion, over twenty letters,
    // split words, advanced syntax, and the attributes named like the keys.
    let queries = [
        "anchor",
        "anch",
        "anchr",
        "ancor ",
        "nchor",
        "a",
        "an",
        "an ",
        "se",
        "sea ",
        "seaside",
        "lighthousekeeperstation",
        "lighthose",
        "\"sea side\"",
        "-anchor sea",
        "harbour",
        "marin",
        "1",
        "tags",
        "alone",
        "seasid",
    ];
    for query_type in ["prefixLast", "prefixAll", "prefixNone"] {
        for query in queries {
            // Today's readers: the hand-written stamp would otherwise route
            // the tagged tenant, whose fake marker hash is not the real one.
            let opts = SearchOptions {
                limit: 100,
                query_type: Some(query_type),
                advanced_syntax: Some(query.contains('"') || query.starts_with('-')),
                requires_todays_ranking: true,
                ..Default::default()
            };
            let a = manager.search_with_options("plain", query, &opts).unwrap();
            let b = manager.search_with_options("tagged", query, &opts).unwrap();
            let ids = |r: &crate::types::SearchResult| {
                r.documents
                    .iter()
                    .map(|d| d.document.id.clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(a.total, b.total, "query={query:?} type={query_type}");
            assert_eq!(ids(&a), ids(&b), "query={query:?} type={query_type}");
        }
    }

    // A fuzzy scan under a path that holds both string and integer terms
    // never accepts the integer: its payload starts with a continuation byte.
    for (path, token, distance) in [("\u{2}tags", "anchor", 2u8), ("\u{2}tags", "1", 1)] {
        let mut term = Term::from_field_json_path(exact, path, false);
        term.append_type_and_str(token);
        let query = tantivy::query::FuzzyTermQuery::new(term, distance, true);
        let count = |s: &tantivy::Searcher| s.search(&query, &tantivy::collector::Count).unwrap();
        assert_eq!(
            count(&plain_searcher),
            count(&searcher),
            "path={path:?} token={token}"
        );
    }
}
