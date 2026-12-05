//! Opt-in timing harness for ranked text queries on unique natural-looking
//! values. It is ignored by default; run it with an optimized build:
//!
//! FLAPJACK_TEXT_RANK_BENCH_DIR=<dir> FLAPJACK_TEXT_RANK_BENCH_RECORDS=100000 \
//!   cargo test --release --lib -- --ignored text_rank_cost_at_size --nocapture
//!
//! The corpus is deterministic for a record count, so one fixture directory is
//! built once and reused by later runs (and by other builds of the engine).
use crate::index::settings::IndexSettings;
use crate::index::SearchOptions;
use crate::types::Document;
use crate::IndexManager;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde_json::json;
use std::collections::HashSet;
use std::time::Instant;

const VOCABULARY: usize = 50_000;
const FIELDS: [(&str, usize, usize); 3] = [("title", 5, 12), ("subtitle", 8, 20), ("body", 20, 40)];

fn vocabulary(rng: &mut StdRng) -> Vec<String> {
    const CONSONANTS: &[u8] = b"bcdfghjklmnprstvwz";
    const VOWELS: &[u8] = b"aeiou";
    let mut seen = HashSet::new();
    let mut words = Vec::with_capacity(VOCABULARY);
    while words.len() < VOCABULARY {
        let syllables = rng.gen_range(1..=4);
        let mut word = String::new();
        for _ in 0..syllables {
            word.push(CONSONANTS[rng.gen_range(0..CONSONANTS.len())] as char);
            word.push(VOWELS[rng.gen_range(0..VOWELS.len())] as char);
            if rng.gen_bool(0.3) {
                word.push(CONSONANTS[rng.gen_range(0..CONSONANTS.len())] as char);
            }
        }
        if word.len() >= 2 && seen.insert(word.clone()) {
            words.push(word);
        }
    }
    words
}

/// Deterministic records: Zipf(1.0) word choice, mostly unique whole values.
fn corpus(records: usize) -> (Vec<String>, Vec<Vec<Vec<usize>>>) {
    let mut rng = StdRng::seed_from_u64(0x7e47_2a4b);
    let words = vocabulary(&mut rng);
    let mut cdf = Vec::with_capacity(VOCABULARY);
    let mut total = 0.0;
    for rank in 1..=VOCABULARY {
        total += 1.0 / rank as f64;
        cdf.push(total);
    }
    let bodies = (0..records)
        .map(|_| {
            FIELDS
                .iter()
                .map(|(_, low, high)| {
                    (0..rng.gen_range(*low..=*high))
                        .map(|_| {
                            let x = rng.gen::<f64>() * total;
                            cdf.partition_point(|c| *c < x).min(VOCABULARY - 1)
                        })
                        .collect()
                })
                .collect()
        })
        .collect();
    (words, bodies)
}

fn build(dir: &std::path::Path, records: usize, segments: usize) -> std::sync::Arc<IndexManager> {
    let manager = IndexManager::new(dir);
    if dir.join("bench/settings.json").exists() {
        return manager;
    }
    let (words, bodies) = corpus(records);
    manager.create_tenant("bench").unwrap();
    let settings = IndexSettings {
        searchable_attributes: Some(FIELDS.iter().map(|(f, _, _)| f.to_string()).collect()),
        ..Default::default()
    };
    settings.save(dir.join("bench/settings.json")).unwrap();
    manager.invalidate_settings_cache("bench");
    let index = manager.get_or_load("bench").unwrap();
    let mut writer = index
        .inner()
        .writer_with_num_threads(1, 1_000_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    let per_segment = records.div_ceil(segments);
    for (i, body) in bodies.iter().enumerate() {
        let mut value = json!({"objectID": format!("r{i:07}")});
        for ((field, _, _), ids) in FIELDS.iter().zip(body) {
            let text: Vec<_> = ids.iter().map(|id| words[*id].as_str()).collect();
            value[*field] = json!(text.join(" "));
        }
        let doc = Document::from_json(&value).unwrap();
        writer
            .add_document(index.converter().to_tantivy(&doc, Some(&settings)).unwrap())
            .unwrap();
        if i % per_segment == per_segment - 1 {
            writer.commit().unwrap();
        }
    }
    writer.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    manager
}

#[tokio::test]
#[ignore = "timing harness; needs FLAPJACK_TEXT_RANK_BENCH_DIR and an optimized build"]
async fn text_rank_cost_at_size() {
    let dir = std::path::PathBuf::from(std::env::var("FLAPJACK_TEXT_RANK_BENCH_DIR").unwrap());
    let records: usize = std::env::var("FLAPJACK_TEXT_RANK_BENCH_RECORDS")
        .map(|v| v.parse().unwrap())
        .unwrap_or(100_000);
    let segments = (records / 10_000).clamp(1, 18);
    let started = Instant::now();
    let manager = build(&dir, records, segments);
    eprintln!("fixture ready in {:?}", started.elapsed());
    let index = manager.get_or_load("bench").unwrap();
    index.reader().reload().unwrap();
    eprintln!(
        "segments={} docs={}",
        index.reader().searcher().segment_readers().len(),
        index.reader().searcher().num_docs()
    );

    let (words, bodies) = corpus(records);
    let mut frequency = vec![0usize; VOCABULARY];
    for body in &bodies {
        let unique: HashSet<_> = body.iter().flatten().copied().collect();
        for word in unique {
            frequency[word] += 1;
        }
    }
    let vocabulary: HashSet<&str> = words.iter().map(String::as_str).collect();
    // A word another vocabulary word extends would broaden under prefix search.
    let mut sorted: Vec<&str> = words.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    let extended: HashSet<&str> = sorted
        .windows(2)
        .filter(|pair| pair[1].starts_with(pair[0]))
        .map(|pair| pair[0])
        .collect();
    let near = |target: usize, skip: usize, min_len: usize| -> Vec<String> {
        let mut found: Vec<_> = (0..VOCABULARY)
            .filter(|w| words[*w].len() >= min_len && !extended.contains(words[*w].as_str()))
            .collect();
        found.sort_by_key(|w| frequency[*w].abs_diff(target));
        found
            .into_iter()
            .skip(skip)
            .take(6)
            .map(|w| words[w].clone())
            .collect()
    };
    let narrow = near(100 * records / 100_000, 0, 4);
    let five = near(records / 20, 0, 3);
    let most = near(records, 0, 2);
    let typo_base = near(300 * records / 100_000, 0, 6);
    let typos: Vec<String> = typo_base
        .iter()
        .filter_map(|word| {
            let mut bytes = word.clone().into_bytes();
            for replacement in b"xqy" {
                bytes[2] = *replacement;
                let candidate = String::from_utf8(bytes.clone()).unwrap();
                if !vocabulary.iter().any(|v| v.starts_with(&candidate)) {
                    return Some(candidate);
                }
            }
            None
        })
        .collect();
    let mut shapes: Vec<(&str, Vec<String>)> = vec![
        ("one word ~100", narrow[..3].to_vec()),
        ("one word ~5%", five[..3].to_vec()),
        ("one word, most records", most[..3].to_vec()),
        ("1-letter prefix", vec!["s".into(), "m".into(), "k".into()]),
        (
            "2-letter prefix",
            vec!["ma".into(), "ko".into(), "ti".into()],
        ),
        (
            "two words",
            vec![
                format!("{} {}", five[0], narrow[3]),
                format!("{} {}", five[1], narrow[4]),
                format!("{} {}", five[2], narrow[5]),
            ],
        ),
        ("one typo", typos[..3].to_vec()),
        ("empty", vec![String::new(); 3]),
    ];
    let opts = SearchOptions {
        limit: 20,
        ..Default::default()
    };
    let first = Instant::now();
    let result = manager
        .search_with_options("bench", &narrow[5], &opts)
        .unwrap();
    eprintln!(
        "cold first query {:?}: {} matches in {:.1} ms",
        narrow[5],
        result.total,
        first.elapsed().as_secs_f64() * 1000.0
    );
    for (shape, queries) in shapes.drain(..) {
        for query in queries {
            let started = Instant::now();
            let result = manager.search_with_options("bench", &query, &opts).unwrap();
            let ms = started.elapsed().as_secs_f64() * 1000.0;
            eprintln!(
                "BENCH shape={shape:?} query={query:?} matches={} ms={ms:.1} per_match_us={:.2}",
                result.total,
                ms * 1000.0 / result.total.max(1) as f64
            );
        }
    }
}
