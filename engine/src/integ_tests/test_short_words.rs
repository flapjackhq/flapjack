//! A one- or two-letter word that is still being typed matches every record,
//! in every segment and every searchable attribute, holding a word that starts
//! with it. The expected sets come from a brute-force scan of the records.
//!
//! Index tokens define a match: words of two or more letters are indexed as
//! their edge n-grams from two letters up, and one-letter words (a CJK
//! character, a digit, "c" in "vitamin c") are indexed unchanged. So a
//! two-letter word is its own prefix term, and a one-letter word is the exact
//! one-letter term plus the two-letter terms under it.

use crate::index::settings::IndexSettings;
use crate::index::SearchOptions;
use crate::types::{Document, FacetRequest, FieldValue, Sort, SortOrder};
use crate::IndexManager;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

const TENANT: &str = "short";
/// More searchable attributes than the old expansion's path caps (3 and 5).
const ATTRIBUTES: [&str; 6] = ["title", "subtitle", "brand", "color", "notes", "tags"];
const SEGMENTS: usize = 4;
const RECORDS_PER_SEGMENT: usize = 120;
/// A word no generated word is within one typo of, as a word or a prefix:
/// generated Latin words never contain z, b or r.
const ANCHOR: &str = "zebra";

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

fn latin_word(rng: &mut Rng) -> String {
    const LETTERS: &[char] = &[
        'a', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'k', 'l', 'm', 'n', 'o', 'p', 's', 't', 'u', 'v',
        'w', 'y',
    ];
    match rng.below(20) {
        0 => return "m".into(),
        1 => return rng.pick(&["e", "é"]).into(),
        _ => {}
    }
    let first = match rng.below(10) {
        0..=3 => 'm',
        4 => 'e',
        5 => 'é',
        6 => 'è',
        _ => LETTERS[rng.below(LETTERS.len())],
    };
    let len = 2 + rng.below(7);
    std::iter::once(first)
        .chain((1..len).map(|_| LETTERS[rng.below(LETTERS.len())]))
        .collect()
}

fn digit_word(rng: &mut Rng) -> String {
    let first = if rng.below(2) == 0 {
        '7'
    } else {
        char::from(b'0' + rng.below(10) as u8)
    };
    let len = 1 + rng.below(4);
    std::iter::once(first)
        .chain((1..len).map(|_| char::from(b'0' + rng.below(10) as u8)))
        .collect()
}

fn cjk_word(rng: &mut Rng) -> String {
    let len = 1 + rng.below(3);
    (0..len)
        .map(|_| rng.pick(&["東", "京", "都", "山", "川"]))
        .collect()
}

fn attribute_text(rng: &mut Rng) -> String {
    (0..rng.below(4))
        .map(|_| match rng.below(10) {
            0..=5 => latin_word(rng),
            6 | 7 => digit_word(rng),
            _ => cjk_word(rng),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn record(id: usize, rng: &mut Rng) -> Document {
    let mut fields: HashMap<String, FieldValue> = ATTRIBUTES
        .iter()
        .map(|attribute| (attribute.to_string(), FieldValue::Text(attribute_text(rng))))
        .collect();
    if rng.below(2) == 0 {
        let attribute = ATTRIBUTES[rng.below(ATTRIBUTES.len())];
        let FieldValue::Text(text) = fields.get_mut(attribute).unwrap() else {
            unreachable!()
        };
        text.push_str(&format!(" {ANCHOR}"));
    }
    fields.insert(
        "group".into(),
        FieldValue::Text(format!("g{}", rng.below(5))),
    );
    fields.insert("rank".into(), FieldValue::Integer(id as i64));
    Document {
        id: format!("r{id}"),
        fields,
    }
}

fn fold(text: &str) -> String {
    text.to_lowercase().replace(['é', 'è'], "e")
}

/// Index words of one record: whitespace-separated, folded, and each CJK
/// character a word of its own.
fn words(document: &Document) -> Vec<String> {
    let mut words = Vec::new();
    for attribute in ATTRIBUTES {
        let Some(FieldValue::Text(text)) = document.fields.get(attribute) else {
            continue;
        };
        for word in text.split_whitespace().map(fold) {
            if word.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)) {
                words.extend(word.chars().map(String::from));
            } else {
                words.push(word);
            }
        }
    }
    words
}

fn matches(words: &[String], query_word: &str, prefix: bool) -> bool {
    let query_word = fold(query_word);
    words.iter().any(|word| {
        if prefix {
            word.starts_with(&query_word)
        } else {
            *word == query_word
        }
    })
}

/// Brute-force ids for `query` (the short word alone, or after the anchor).
fn expected(corpus: &[Document], anchor: bool, word: &str, query_type: &str) -> BTreeSet<String> {
    let (anchor_prefix, word_prefix) = match query_type {
        "prefixAll" => (true, true),
        "prefixLast" => (false, true),
        "prefixNone" => (false, false),
        other => panic!("unknown queryType {other}"),
    };
    corpus
        .iter()
        .filter(|document| {
            let words = words(document);
            (!anchor || matches(&words, ANCHOR, anchor_prefix))
                && matches(&words, word, word_prefix)
        })
        .map(|document| document.id.clone())
        .collect()
}

fn ids(result: &crate::types::SearchResult) -> BTreeSet<String> {
    result
        .documents
        .iter()
        .map(|hit| hit.document.id.clone())
        .collect()
}

async fn segmented_corpus(temp: &tempfile::TempDir) -> (Arc<IndexManager>, Vec<Document>) {
    let manager = IndexManager::new(temp.path());
    manager.create_tenant(TENANT).unwrap();
    IndexSettings {
        searchable_attributes: Some(ATTRIBUTES.iter().map(|a| a.to_string()).collect()),
        attributes_for_faceting: vec!["group".into()],
        ..Default::default()
    }
    .save(temp.path().join(TENANT).join("settings.json"))
    .unwrap();
    manager.invalidate_settings_cache(TENANT);

    let mut rng = Rng(0x5eed_0005);
    let mut corpus = Vec::new();
    for segment in 0..SEGMENTS {
        let batch: Vec<Document> = (0..RECORDS_PER_SEGMENT)
            .map(|i| record(segment * RECORDS_PER_SEGMENT + i, &mut rng))
            .collect();
        corpus.extend(batch.iter().cloned());
        manager.add_documents_sync(TENANT, batch).await.unwrap();
    }
    let index = manager.get_or_load(TENANT).unwrap();
    let segments = index.reader().searcher().segment_readers().len();
    assert!(segments >= 3, "{segments} segments");
    (manager, corpus)
}

// Latin, accented, digit and CJK words of one and two letters. A CJK
// "two-letter" query is two one-letter words, so CJK appears as one letter.
const SHORT_WORDS: [&str; 7] = ["m", "mu", "é", "éc", "7", "74", "東"];
const QUERY_TYPES: [&str; 3] = ["prefixLast", "prefixAll", "prefixNone"];

#[tokio::test]
async fn short_words_match_every_segment_and_attribute() {
    let temp = tempfile::TempDir::new().unwrap();
    let (manager, corpus) = segmented_corpus(&temp).await;

    let mut wrong = Vec::new();
    for query_type in QUERY_TYPES {
        for word in SHORT_WORDS {
            for anchor in [false, true] {
                let query = if anchor {
                    format!("{ANCHOR} {word}")
                } else {
                    word.to_string()
                };
                let want = expected(&corpus, anchor, word, query_type);
                assert!(
                    !want.is_empty() || query_type == "prefixNone",
                    "{query:?} has no brute-force match: weak corpus"
                );
                let result = manager
                    .search_with_options(
                        TENANT,
                        &query,
                        &SearchOptions {
                            query_type: Some(query_type),
                            // Short words take no typos. With typos on, the
                            // concatenation "zebram" that the under-page re-run
                            // adds would match "zebra" with one typo.
                            typo_tolerance: Some(false),
                            ..SearchOptions::with_limit(1000)
                        },
                    )
                    .unwrap();
                let got = ids(&result);
                if result.total != want.len() || got != want {
                    wrong.push(format!(
                        "{query_type} {query:?}: total {} want {} (missing {}, extra {})",
                        result.total,
                        want.len(),
                        want.difference(&got).count(),
                        got.difference(&want).count()
                    ));
                }
            }
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
}

/// The facet and sorted-search paths expand the same placeholder.
#[tokio::test]
async fn short_words_count_every_segment_in_facets_and_sorted_search() {
    let temp = tempfile::TempDir::new().unwrap();
    let (manager, corpus) = segmented_corpus(&temp).await;
    let facets = [FacetRequest {
        field: "group".into(),
        path: "/group".into(),
        value_query: None,
    }];
    let sort = Sort::ByField {
        field: "rank".into(),
        order: SortOrder::Desc,
    };

    let mut wrong = Vec::new();
    for word in SHORT_WORDS {
        let want = expected(&corpus, false, word, "prefixLast");
        let mut want_groups: HashMap<String, u64> = HashMap::new();
        for document in corpus.iter().filter(|d| want.contains(&d.id)) {
            let Some(FieldValue::Text(group)) = document.fields.get("group") else {
                unreachable!()
            };
            *want_groups.entry(group.clone()).or_default() += 1;
        }

        let faceted = manager
            .search_with_options(
                TENANT,
                word,
                &SearchOptions {
                    facets: Some(&facets),
                    ..SearchOptions::with_limit(10)
                },
            )
            .unwrap();
        let got_groups: HashMap<String, u64> = faceted
            .facets
            .get("group")
            .into_iter()
            .flatten()
            .map(|count| (count.path.clone(), count.count))
            .collect();
        if faceted.total != want.len() || got_groups != want_groups {
            wrong.push(format!(
                "facets {word:?}: total {} want {}, groups {got_groups:?} want {want_groups:?}",
                faceted.total,
                want.len()
            ));
        }

        let sorted = manager
            .search_with_options(
                TENANT,
                word,
                &SearchOptions {
                    sort: Some(&sort),
                    ..SearchOptions::with_limit(1000)
                },
            )
            .unwrap();
        if sorted.total != want.len() || ids(&sorted) != want {
            wrong.push(format!(
                "sorted {word:?}: total {} want {}",
                sorted.total,
                want.len()
            ));
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
}
