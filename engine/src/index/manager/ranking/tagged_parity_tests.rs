//! Tests 2 and 3: the tag route answers as today's path through
//! `IndexManager::search_with_options`, except the pinned, labelled cases,
//! for one word and for several. Every routed record's values are also
//! checked against today's ranker run over the record's indexed tokens.
use super::performance_tests::{random_query, random_record};
use super::tagged_route_tests::{fixture, ids, routed};
use crate::index::settings::IndexSettings;
use crate::index::SearchOptions;
use crate::types::{FacetRequest, FieldValue, Filter, SearchResult};
use crate::IndexManager;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Named differences a pin may carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Label {
    /// D1: today's ranker counts a token whose first letters are within the
    /// typo allowance; no clause reads that token. Proven per case: removing
    /// such tokens from a record's indexed tokens gives the tag exactly.
    PrefixTypo,
    /// D6: words joined by punctuation; the index holds the joined token.
    /// For several words the joined token also takes its own position, so a
    /// pair spanning it is one further apart than today (`red t-shirt
    /// cotton`: `red cotton` is 4 on tags, 3 today).
    /// (D7, an object leaf ranked by its own text, changed no answer here;
    /// its tag values are checked record by record below.)
    JoinedWords,
    /// D8: today's ranker counts a token within the allowance by unrestricted
    /// Damerau distance that the automaton's transposition distance puts
    /// outside it. Proven per case as D1 is.
    Damerau,
    /// D9: a symbol folded into a word (`Sony™` is `sonytm` to today's
    /// ranker); the index splits it off. The routed answer is kept.
    SymbolText,
    /// Several words: each CJK character in a record takes its own position
    /// in the index, while today's ranker keeps a CJK run as one token, so a
    /// pair spanning one is further apart on tags (`Samsung 갤럭시 Galaxy`:
    /// 4, today 2). CJK glued to Latin (`Samsung갤럭시`) is one token today
    /// (typo 3 for `samsung`), two words in the index (typo 0). The routed
    /// answer is the index's.
    CjkText,
    /// D7 for several words on an index with a two-element array: today's
    /// stored-record collector finds no text under a sub-object's leaves;
    /// the tags read them. The routed answer is what an index without
    /// arrays answers today.
    ObjectLeaves,
    /// D10 for several words: the index drops an array's object elements,
    /// today's ranker reads them. The routed answer is the index's.
    ObjectArrays,
}

/// One reviewed difference: the case, its label, and the routed answer
/// (`ids` in order, space-separated).
pub(super) struct Pin {
    pub(super) case: &'static str,
    pub(super) label: Label,
    pub(super) total: usize,
    pub(super) ids: &'static str,
}

/// Every case where the routed answer differs from today's. Listed from this
/// test's first run and reviewed once; a pin that stops differing fails.
const PINS: &[Pin] = &[
    // Without a nonexistent concatenation forcing a stored second run,
    // these controls expose the existing, per-record-proven D1 difference.
    Pin {
        case: "seed=8 q=\"sea cobalt anch\" limit=106 filter=false",
        label: Label::PrefixTypo,
        total: 12,
        ids: "r078 r011 r066 r079 r098 r023 r100 r090 r071 r031 r007 r032",
    },
    Pin {
        case: "seed=8 q=\"sea cobalt anch\" limit=106 filter=true",
        label: Label::PrefixTypo,
        total: 6,
        ids: "r078 r079 r090 r071 r007 r032",
    },
    Pin {
        case: "seed=8 q=\"sea cobalt anch\" limit=7 filter=true",
        label: Label::PrefixTypo,
        total: 6,
        ids: "r078 r079 r090 r071 r007 r032",
    },
    Pin {
        case: "group=joined q=\"tshir\" limit=23",
        label: Label::JoinedWords,
        total: 5,
        ids: "j3 j1 j0 j4 j2",
    },
    Pin {
        case: "group=joined q=\"tshir\" limit=7",
        label: Label::JoinedWords,
        total: 5,
        ids: "j3 j1 j0 j4 j2",
    },
    Pin {
        case: "group=joined q=\"tshirt\" limit=23",
        label: Label::JoinedWords,
        total: 5,
        ids: "j1 j3 j0 j4 j2",
    },
    Pin {
        case: "group=joined q=\"tshirt\" limit=7",
        label: Label::JoinedWords,
        total: 5,
        ids: "j1 j3 j0 j4 j2",
    },
    Pin {
        case: "group=joined_positions q=\"red cott\" limit=23",
        label: Label::JoinedWords,
        total: 61,
        ids: "jf59 jf58 jf57 jf56 jf55 jf54 jf53 jf52 jf51 jf50 jf49 jf48 jf47 jf46 jf45 jf44 jf43 jf42 jf41 jf40 jf39 jf38 jf37",
    },
    Pin {
        case: "group=joined_positions q=\"red cott\" limit=7",
        label: Label::JoinedWords,
        total: 61,
        ids: "jf59 jf58 jf57 jf56 jf55 jf54 jf53",
    },
    Pin {
        case: "group=joined_positions q=\"red cotton\" limit=23",
        label: Label::JoinedWords,
        total: 61,
        ids: "jf59 jf58 jf57 jf56 jf55 jf54 jf53 jf52 jf51 jf50 jf49 jf48 jf47 jf46 jf45 jf44 jf43 jf42 jf41 jf40 jf39 jf38 jf37",
    },
    Pin {
        case: "group=joined_positions q=\"red cotton\" limit=7",
        label: Label::JoinedWords,
        total: 61,
        ids: "jf59 jf58 jf57 jf56 jf55 jf54 jf53",
    },
    Pin {
        case: "group=cjk_positions q=\"samsung gal\" limit=23",
        label: Label::CjkText,
        total: 61,
        ids: "cf59 cf58 cf57 cf56 cf55 cf54 cf53 cf52 cf51 cf50 cf49 cf48 cf47 cf46 cf45 cf44 cf43 cf42 cf41 cf40 cf39 cf38 cf37",
    },
    Pin {
        case: "group=cjk_positions q=\"samsung gal\" limit=7",
        label: Label::CjkText,
        total: 61,
        ids: "cf59 cf58 cf57 cf56 cf55 cf54 cf53",
    },
    Pin {
        case: "group=cjk_positions q=\"samsung galaxy\" limit=23",
        label: Label::CjkText,
        total: 61,
        ids: "cf59 cf58 cf57 cf56 cf55 cf54 cf53 cf52 cf51 cf50 cf49 cf48 cf47 cf46 cf45 cf44 cf43 cf42 cf41 cf40 cf39 cf38 cf37",
    },
    Pin {
        case: "group=cjk_positions q=\"samsung galaxy\" limit=7",
        label: Label::CjkText,
        total: 61,
        ids: "cf59 cf58 cf57 cf56 cf55 cf54 cf53",
    },
    Pin {
        case: "group=damerau q=\"xxxxxxca \" limit=23",
        label: Label::Damerau,
        total: 4,
        ids: "d3 d2 d1 d0",
    },
    Pin {
        case: "group=damerau q=\"xxxxxxca \" limit=7",
        label: Label::Damerau,
        total: 4,
        ids: "d3 d2 d1 d0",
    },
    Pin {
        case: "group=damerau q=\"xxxxxxca\" limit=23",
        label: Label::Damerau,
        total: 4,
        ids: "d3 d2 d1 d0",
    },
    Pin {
        case: "group=damerau q=\"xxxxxxca\" limit=7",
        label: Label::Damerau,
        total: 4,
        ids: "d3 d2 d1 d0",
    },
    Pin {
        case: "group=symbols q=\"sony \" limit=23",
        label: Label::SymbolText,
        total: 3,
        ids: "y0 y2 y1",
    },
    Pin {
        case: "group=symbols q=\"sony \" limit=7",
        label: Label::SymbolText,
        total: 3,
        ids: "y0 y2 y1",
    },
    Pin {
        case: "seed=0 q=\"ocexn\" limit=123 filter=false",
        label: Label::PrefixTypo,
        total: 41,
        ids: "r119 r114 r108 r101 r096 r085 r084 r079 r073 r071 r048 r040 r022 r015 r014 r013 r001 r090 r087 r086 r081 r067 r057 r053 r049 r037 r034 r006 r000 r113 r103 r100 r099 r093 r066 r064 r062 r020 r018 r009 r008",
    },
    Pin {
        case: "seed=0 q=\"ocexn\" limit=123 filter=true",
        label: Label::PrefixTypo,
        total: 8,
        ids: "r114 r108 r022 r015 r037 r103 r099 r062",
    },
    Pin {
        case: "seed=0 q=\"ocexn\" limit=7 filter=true",
        label: Label::PrefixTypo,
        total: 8,
        ids: "r114 r108 r022 r015 r037 r103 r099",
    },
    Pin {
        case: "seed=0 q=\"tidx\" limit=123 filter=false",
        label: Label::PrefixTypo,
        total: 35,
        ids: "r106 r100 r088 r084 r082 r075 r045 r028 r018 r099 r094 r091 r085 r081 r078 r071 r065 r061 r036 r019 r015 r012 r009 r116 r115 r107 r068 r054 r046 r042 r041 r035 r026 r024 r020",
    },
    Pin {
        case: "seed=0 q=\"tidx\" limit=123 filter=true",
        label: Label::PrefixTypo,
        total: 6,
        ids: "r106 r099 r094 r015 r012 r035",
    },
    Pin {
        case: "seed=0 q=\"tidx\" limit=7 filter=false",
        label: Label::PrefixTypo,
        total: 35,
        ids: "r106 r100 r088 r084 r082 r075 r045",
    },
    Pin {
        case: "seed=0 q=\"tidx\" limit=7 filter=true",
        label: Label::PrefixTypo,
        total: 6,
        ids: "r106 r099 r094 r015 r012 r035",
    },
    Pin {
        case: "seed=2 q=\"cobaxt\" limit=51 filter=false",
        label: Label::PrefixTypo,
        total: 11,
        ids: "r033 r032 r008 r005 r001 r027 r036 r031 r028 r006 r003",
    },
    Pin {
        case: "seed=2 q=\"cobaxt\" limit=7 filter=false",
        label: Label::PrefixTypo,
        total: 11,
        ids: "r033 r032 r008 r005 r001 r027 r036",
    },
    Pin {
        case: "seed=2 q=\"ocexn\" limit=51 filter=false",
        label: Label::PrefixTypo,
        total: 15,
        ids: "r038 r034 r032 r029 r015 r001 r037 r005 r040 r039 r018 r016 r012 r009 r003",
    },
    Pin {
        case: "seed=2 q=\"ocexn\" limit=7 filter=false",
        label: Label::PrefixTypo,
        total: 15,
        ids: "r038 r034 r032 r029 r015 r001 r037",
    },
    Pin {
        case: "group=object_arrays q=\"reading lam\" limit=23",
        label: Label::ObjectArrays,
        total: 62,
        ids: "pf59 pf58 pf57 pf56 pf55 pf54 pf53 pf52 pf51 pf50 pf49 pf48 pf47 pf46 pf45 pf44 pf43 pf42 pf41 pf40 pf39 pf38 pf37",
    },
    Pin {
        case: "group=object_arrays q=\"reading lam\" limit=7",
        label: Label::ObjectArrays,
        total: 62,
        ids: "pf59 pf58 pf57 pf56 pf55 pf54 pf53",
    },
    Pin {
        case: "group=object_arrays q=\"reading lamp\" limit=23",
        label: Label::ObjectArrays,
        total: 62,
        ids: "pf59 pf58 pf57 pf56 pf55 pf54 pf53 pf52 pf51 pf50 pf49 pf48 pf47 pf46 pf45 pf44 pf43 pf42 pf41 pf40 pf39 pf38 pf37",
    },
    Pin {
        case: "group=object_arrays q=\"reading lamp\" limit=7",
        label: Label::ObjectArrays,
        total: 62,
        ids: "pf59 pf58 pf57 pf56 pf55 pf54 pf53",
    },
    Pin {
        case: "group=symbols_half q=\"glass cu\" limit=23",
        label: Label::SymbolText,
        total: 61,
        ids: "hs0 hf59 hf58 hf57 hf56 hf55 hf54 hf53 hf52 hf51 hf50 hf49 hf48 hf47 hf46 hf45 hf44 hf43 hf42 hf41 hf40 hf39 hf38",
    },
    Pin {
        case: "group=symbols_half q=\"glass cu\" limit=7",
        label: Label::SymbolText,
        total: 61,
        ids: "hs0 hf59 hf58 hf57 hf56 hf55 hf54",
    },
    Pin {
        case: "group=symbols_half q=\"glass cup\" limit=23",
        label: Label::SymbolText,
        total: 61,
        ids: "hs0 hf59 hf58 hf57 hf56 hf55 hf54 hf53 hf52 hf51 hf50 hf49 hf48 hf47 hf46 hf45 hf44 hf43 hf42 hf41 hf40 hf39 hf38",
    },
    Pin {
        case: "group=symbols_half q=\"glass cup\" limit=7",
        label: Label::SymbolText,
        total: 61,
        ids: "hs0 hf59 hf58 hf57 hf56 hf55 hf54",
    },
    Pin {
        case: "group=symbols_tm q=\"sony head\" limit=23",
        label: Label::SymbolText,
        total: 61,
        ids: "ys0 yf59 yf58 yf57 yf56 yf55 yf54 yf53 yf52 yf51 yf50 yf49 yf48 yf47 yf46 yf45 yf44 yf43 yf42 yf41 yf40 yf39 yf38",
    },
    Pin {
        case: "group=symbols_tm q=\"sony head\" limit=7",
        label: Label::SymbolText,
        total: 61,
        ids: "ys0 yf59 yf58 yf57 yf56 yf55 yf54",
    },
    Pin {
        case: "group=symbols_tm q=\"sony headphones\" limit=23",
        label: Label::SymbolText,
        total: 61,
        ids: "ys0 yf59 yf58 yf57 yf56 yf55 yf54 yf53 yf52 yf51 yf50 yf49 yf48 yf47 yf46 yf45 yf44 yf43 yf42 yf41 yf40 yf39 yf38",
    },
    Pin {
        case: "group=symbols_tm q=\"sony headphones\" limit=7",
        label: Label::SymbolText,
        total: 61,
        ids: "ys0 yf59 yf58 yf57 yf56 yf55 yf54",
    },
    Pin {
        case: "group=cjk_glued q=\"samsung gal\" limit=23",
        label: Label::CjkText,
        total: 61,
        ids: "gs0 gf59 gf58 gf57 gf56 gf55 gf54 gf53 gf52 gf51 gf50 gf49 gf48 gf47 gf46 gf45 gf44 gf43 gf42 gf41 gf40 gf39 gf38",
    },
    Pin {
        case: "group=cjk_glued q=\"samsung gal\" limit=7",
        label: Label::CjkText,
        total: 61,
        ids: "gs0 gf59 gf58 gf57 gf56 gf55 gf54",
    },
    Pin {
        case: "group=cjk_glued q=\"samsung galaxy\" limit=23",
        label: Label::CjkText,
        total: 61,
        ids: "gs0 gf59 gf58 gf57 gf56 gf55 gf54 gf53 gf52 gf51 gf50 gf49 gf48 gf47 gf46 gf45 gf44 gf43 gf42 gf41 gf40 gf39 gf38",
    },
    Pin {
        case: "group=cjk_glued q=\"samsung galaxy\" limit=7",
        label: Label::CjkText,
        total: 61,
        ids: "gs0 gf59 gf58 gf57 gf56 gf55 gf54",
    },
    Pin {
        case: "group=object_leaves q=\"acme la\" limit=23",
        label: Label::ObjectLeaves,
        total: 61,
        ids: "ls0 lf59 lf58 lf57 lf56 lf55 lf54 lf53 lf52 lf51 lf50 lf49 lf48 lf47 lf46 lf45 lf44 lf43 lf42 lf41 lf40 lf39 lf38",
    },
    Pin {
        case: "group=object_leaves q=\"acme la\" limit=7",
        label: Label::ObjectLeaves,
        total: 61,
        ids: "ls0 lf59 lf58 lf57 lf56 lf55 lf54",
    },
    Pin {
        case: "group=object_leaves q=\"acme lamp\" limit=23",
        label: Label::ObjectLeaves,
        total: 61,
        ids: "ls0 lf59 lf58 lf57 lf56 lf55 lf54 lf53 lf52 lf51 lf50 lf49 lf48 lf47 lf46 lf45 lf44 lf43 lf42 lf41 lf40 lf39 lf38",
    },
    Pin {
        case: "group=object_leaves q=\"acme lamp\" limit=7",
        label: Label::ObjectLeaves,
        total: 61,
        ids: "ls0 lf59 lf58 lf57 lf56 lf55 lf54",
    },
];

/// A label must fit its case: D1 and D8 only for the same total in another
/// order, with every changed record explained by tokens of that kind; D6 and
/// D9 only in their groups. A 1-2 letter prefix word (D3 before short words
/// were matched in every segment) has no label: it must answer as today.
fn label_fits(label: Label, case: &str, difference: &Difference) -> bool {
    let cause = difference.cause;
    let same_total = difference.total == difference.old_total;
    let explained = !cause.unexplained && !cause.tokenization;
    match label {
        Label::PrefixTypo => same_total && explained && cause.prefix_typo,
        Label::Damerau => same_total && explained && cause.damerau,
        Label::JoinedWords => case.starts_with("group=joined"),
        Label::SymbolText => case.starts_with("group=symbols"),
        Label::CjkText => case.starts_with("group=cjk_"),
        Label::ObjectLeaves => case.starts_with("group=object_leaves"),
        Label::ObjectArrays => case.starts_with("group=object_arrays"),
    }
}

pub(super) struct Run<'a> {
    manager: &'a IndexManager,
    differences: Differences,
    routed: usize,
    /// Cases with a routed execution of several words, checked record by
    /// record. A low-hit query keeps that execution when no alternative is
    /// added; otherwise its final answer comes from the un-routed second run.
    routed_words: usize,
    cases: usize,
    max_values: usize,
    /// Routed records whose values the indexed tokens do not explain.
    unexplained: Vec<String>,
}

impl<'a> Run<'a> {
    pub(super) fn new(manager: &'a IndexManager) -> Self {
        Run {
            manager,
            differences: BTreeMap::new(),
            routed: 0,
            routed_words: 0,
            cases: 0,
            max_values: 100,
            unexplained: Vec::new(),
        }
    }
}

impl Run<'_> {
    pub(super) fn case(&mut self, key: String, query: &str, opts: SearchOptions<'_>, facets: bool) {
        use super::tagged_route::CAPTURE;
        let requests = [FacetRequest {
            field: "boost".into(),
            path: "/boost".into(),
            value_query: None,
        }];
        // A new maxValuesPerFacet per run: the 5 s facet cache cannot answer.
        self.max_values += 1;
        let opts = SearchOptions {
            facets: facets.then_some(&requests[..]),
            max_values_per_facet: facets.then_some(self.max_values),
            ..opts
        };
        CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
        let new = self.manager.search_with_options("t", query, &opts).unwrap();
        let captured = CAPTURE.with(|capture| capture.borrow_mut().take()).unwrap();
        self.max_values += 1;
        let today_opts = SearchOptions {
            requires_todays_ranking: true,
            max_values_per_facet: facets.then_some(self.max_values),
            ..opts
        };
        let old = self
            .manager
            .search_with_options("t", query, &today_opts)
            .unwrap();
        self.cases += 1;
        self.routed += usize::from(routed(&new));
        let records = match captured.as_slice() {
            [(states, plan)] => {
                self.routed_words += usize::from(states.len() > 1);
                routed_records(self.manager, states, plan)
            }
            _ => Vec::new(),
        };
        // Every routed record: the tags and positions give today's ranker
        // over the record's indexed tokens, less the tokens no clause reads.
        for record in &records {
            // With no unread token, removing none changes nothing: the
            // oracle's two values must agree before either is trusted.
            if record.kinds.is_empty() && record.filtered != record.indexed {
                self.unexplained.push(format!(
                    "{key} id={}: no unread token, yet filtered {:?} != indexed {:?}",
                    record.id, record.filtered, record.indexed
                ));
            }
            if record.routed != record.filtered {
                self.unexplained.push(format!(
                    "{key} id={}: routed {:?}, indexed tokens give {:?}",
                    record.id, record.routed, record.filtered
                ));
            }
        }
        // Facet counts follow the total: a difference here is a difference
        // of the case, pinned like any other.
        if (new.total, ids(&new), counts(&new)) != (old.total, ids(&old), counts(&old)) {
            let cause = cause(&records);
            self.differences.insert(
                key,
                Difference {
                    total: new.total,
                    ids: ids(&new),
                    old_total: old.total,
                    old_ids: ids(&old),
                    cause,
                },
            );
        }
    }
}

/// Why a routed case's records rank differently from today's, record by
/// record. A record counts when its tag values differ from today's.
#[derive(Debug, Default, Clone, Copy)]
struct Cause {
    /// Removing its D1 tokens from its indexed tokens gives the tag.
    prefix_typo: bool,
    /// Removing its D8 tokens from its indexed tokens gives the tag.
    damerau: bool,
    /// The ranker over its indexed tokens is not today's value (D6, D7, D9,
    /// and their positions).
    tokenization: bool,
    /// Nothing above gives the tag: a defect, never pinned.
    unexplained: bool,
}

/// A token today's ranker counts for one query word that no routed clause
/// reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unread {
    /// D1: only a prefix of the token is within the typo allowance.
    PrefixTypo,
    /// D8: within the allowance by unrestricted Damerau distance, outside it
    /// by the automaton's (transpositions of adjacent letters only).
    Damerau,
}

fn unread(plan: &super::GlobalRankingPlan, word: usize, token: &str) -> Option<Unread> {
    let term = plan.query_terms[word].as_str();
    let prefix = plan.prefix_eligible.get(word).copied().unwrap_or(false);
    let length = term.chars().count();
    let allowed = super::max_allowed_typos_for_term_len(
        length,
        plan.min_word_size_for_1_typo,
        plan.min_word_size_for_2_typos,
    );
    if token == term || (prefix && token.starts_with(term)) {
        return None;
    }
    if strsim::damerau_levenshtein(term, token) <= allowed {
        return (strsim::osa_distance(term, token) > allowed).then_some(Unread::Damerau);
    }
    let head = super::str_prefix_by_chars(token, length);
    (prefix
        && token.chars().count() >= length
        && strsim::damerau_levenshtein(term, &head) <= allowed)
        .then_some(Unread::PrefixTypo)
}

/// Typo tier, attribute rank, exact tier and proximity of one record.
type Values = (u8, u32, u8, u8);

/// One routed record: its values from the tags and positions, from today's
/// ranker, from today's ranker over its indexed tokens, and over those less
/// the tokens no clause of their word reads; and the kinds of those tokens.
struct Record {
    id: String,
    routed: Values,
    today: Values,
    indexed: Values,
    filtered: Values,
    kinds: Vec<Unread>,
}

/// Every record a routed execution matched, with its values.
fn routed_records(
    manager: &IndexManager,
    states: &[std::sync::Arc<super::tagged_word::TagState>],
    plan: &super::GlobalRankingPlan,
) -> Vec<Record> {
    let index = manager.get_or_load("t").unwrap();
    let mut analyzer = index.inner().tokenizers().get("simple").unwrap();
    let schema = index.inner().schema();
    let searcher = index.reader().searcher();
    let mut records = Vec::new();
    for (ord, reader) in searcher.segment_readers().iter().enumerate() {
        let tags: Vec<_> = states
            .iter()
            .map(|state| state.segment(reader).unwrap())
            .collect();
        let mut positions = super::tagged_proximity::TagPositions::open(
            states,
            reader,
            plan.effective_min_proximity,
            None,
        )
        .unwrap();
        for doc in reader.doc_ids_alive() {
            let tag: Vec<u32> = tags.iter().map(|tags| tags.get(doc)).collect();
            if tag.contains(&0) {
                continue;
            }
            let stored: tantivy::TantivyDocument = searcher
                .doc(tantivy::DocAddress::new(ord as u32, doc))
                .unwrap();
            let document = index
                .converter()
                .from_tantivy(stored, &schema, String::new())
                .unwrap();
            let by_path = indexed_tokens_by_path(&document, &plan.searchable_paths, &mut analyzer);
            let text = super::tagged_word::text_from_tags(plan, &tag);
            let proximity = if states.len() > 1 {
                positions.proximity(doc, None).unwrap()
            } else {
                0
            };
            let mut kinds = Vec::new();
            let filtered = word_values(plan, &by_path, |word, token| {
                match unread(plan, word, token) {
                    Some(kind) => {
                        kinds.push(kind);
                        false
                    }
                    None => true,
                }
            });
            records.push(Record {
                id: document.id.clone(),
                routed: (text.typo, text.attribute, text.exact, proximity),
                indexed: ranker_values(plan, &by_path),
                today: today_values(plan, document),
                filtered,
                kinds,
            });
        }
    }
    records
}

fn cause(records: &[Record]) -> Cause {
    let mut cause = Cause::default();
    for record in records {
        if record.routed == record.today {
            continue;
        }
        if record.indexed != record.today {
            cause.tokenization = true;
            continue;
        }
        if record.kinds.is_empty() || record.filtered != record.routed {
            cause.unexplained = true;
            continue;
        }
        cause.prefix_typo |= record.kinds.contains(&Unread::PrefixTypo);
        cause.damerau |= record.kinds.contains(&Unread::Damerau);
    }
    cause
}

/// Today's typo tier, attribute rank, exact tier and proximity for a stored
/// record.
fn today_values(plan: &super::GlobalRankingPlan, document: crate::types::Document) -> Values {
    let key = plan.key(crate::types::ScoredDocument {
        document,
        score: 0.0,
    });
    (
        key.typo_bucket,
        key.best_attribute_index as u32,
        key.exact_vs_prefix,
        key.proximity_bucket,
    )
}

fn counts(result: &SearchResult) -> BTreeMap<String, Vec<(String, u64)>> {
    result
        .facets
        .iter()
        .map(|(field, values)| {
            let mut values: Vec<_> = values.iter().map(|v| (v.path.clone(), v.count)).collect();
            values.sort();
            (field.clone(), values)
        })
        .collect()
}

/// Non-default exact and attribute settings on every third seed (1, 4, 7,
/// 10): `disableExactOnAttributes` on a flat attribute, a parent of nested
/// leaves and a dotted nested name, `exactOnSingleWordQuery` "word" and
/// "none", `attributeCriteriaComputedByMinProximity` and `unordered()`.
/// Seed 7 builds object leaves (`title\u{1}inner`), like every `% 4 == 3` seed.
pub(super) fn exact_and_attribute_settings(seed: u64) -> IndexSettings {
    let names = |names: &[&str]| Some(names.iter().map(|n| n.to_string()).collect());
    let searchable = |names: &[&str]| Some(names.iter().map(|n| n.to_string()).collect());
    match seed {
        1 => IndexSettings {
            disable_exact_on_attributes: names(&["title"]),
            exact_on_single_word_query: "word".into(),
            attribute_criteria_computed_by_min_proximity: Some(true),
            ..Default::default()
        },
        4 => IndexSettings {
            searchable_attributes: searchable(&["unordered(title)", "subtitle", "unordered(body)"]),
            exact_on_single_word_query: "none".into(),
            ..Default::default()
        },
        7 => IndexSettings {
            searchable_attributes: searchable(&["title", "unordered(subtitle)", "body", "other"]),
            disable_exact_on_attributes: names(&["title", "body.inner"]),
            exact_on_single_word_query: "word".into(),
            ..Default::default()
        },
        10 => IndexSettings {
            searchable_attributes: searchable(&["title", "unordered(subtitle)", "body"]),
            disable_exact_on_attributes: names(&["subtitle"]),
            attribute_criteria_computed_by_min_proximity: Some(true),
            ..Default::default()
        },
        _ => IndexSettings::default(),
    }
}

async fn random_tenant(
    seed: u64,
    rng: &mut StdRng,
) -> (tempfile::TempDir, std::sync::Arc<IndexManager>, usize) {
    let base = exact_and_attribute_settings(seed);
    let settings = IndexSettings {
        searchable_attributes: base.searchable_attributes.clone().or_else(|| {
            seed.is_multiple_of(2)
                .then(|| vec!["title".into(), "subtitle".into(), "body".into()])
        }),
        attributes_for_faceting: vec!["boost".into()],
        ..base
    };
    let shapes = seed % 4 == 3;
    let records: Vec<Value> = (0..rng.gen_range(40..140))
        .map(|i| random_record(rng, &format!("r{i:03}"), shapes))
        .collect();
    let count = records.len();
    let (temp, manager) = fixture(settings, records[..count / 2].to_vec()).await;
    let docs = records[count / 2..]
        .iter()
        .map(|record| crate::types::Document::from_json(record).unwrap())
        .collect();
    manager.add_documents_sync("t", docs).await.unwrap();
    (temp, manager, count)
}

/// What the runs of one test found, every tenant together.
#[derive(Default)]
pub(super) struct Totals {
    differences: Differences,
    routed: usize,
    routed_words: usize,
    cases: usize,
    unexplained: Vec<String>,
}

impl Totals {
    pub(super) fn add(&mut self, mut run: Run<'_>) {
        self.routed += run.routed;
        self.routed_words += run.routed_words;
        self.cases += run.cases;
        self.differences.append(&mut run.differences);
        self.unexplained.append(&mut run.unexplained);
    }

    /// Enough cases routed, of one word and of several; every routed record
    /// explained; every difference pinned with a label that fits.
    pub(super) fn check(&self, pins: &[Pin]) {
        assert!(
            self.routed > self.cases / 10 && self.routed_words > self.cases / 20,
            "too few routed: {} ({} of several words) of {}",
            self.routed,
            self.routed_words,
            self.cases
        );
        assert!(
            self.unexplained.is_empty(),
            "{} routed records differ from the ranker over their indexed tokens:\n{}",
            self.unexplained.len(),
            self.unexplained[..self.unexplained.len().min(40)].join("\n")
        );
        check_pins(&self.differences, pins);
    }
}

/// Tests 2 and 3 over the generator's 480 queries (one word and several)
/// and the named groups.
#[tokio::test]
async fn tagged_word_matches_todays_path() {
    let filter = Filter::Equals {
        field: "tie".into(),
        value: FieldValue::Integer(1),
    };
    let mut totals = Totals::default();
    for seed in 0..12u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let (_temp, manager, records) = random_tenant(seed, &mut rng).await;
        let mut run = Run::new(&manager);
        for n in 0..40 {
            let query = random_query(&mut rng);
            for limit in [records + 3, 7] {
                for filtered in [false, true] {
                    let key = format!("seed={seed} q={query:?} limit={limit} filter={filtered}");
                    let opts = SearchOptions {
                        limit,
                        filter: filtered.then_some(&filter),
                        ..Default::default()
                    };
                    run.case(key, &query, opts, n % 3 == 0);
                }
            }
        }
        totals.add(run);
    }
    let several: Vec<&str> = word_groups().iter().map(|group| group.0).collect();
    for (name, settings, records, queries) in groups() {
        let (_temp, manager) = fixture(settings, records).await;
        let mut run = Run::new(&manager);
        // A several-word group's every case is one routed execution (50 or
        // more hits: no split-and-join second run), checked record by record.
        let cases = 2 * queries.len();
        for query in queries {
            for limit in [23, 7] {
                let key = format!("group={name} q={query:?} limit={limit}");
                run.case(
                    key,
                    query,
                    SearchOptions {
                        limit,
                        ..Default::default()
                    },
                    false,
                );
            }
        }
        if several.contains(&name) {
            assert_eq!(run.routed_words, cases, "group {name}");
        }
        totals.add(run);
    }
    totals.check(PINS);
}

/// One case's routed total and ids, today's total and ids, and its cause.
struct Difference {
    total: usize,
    ids: Vec<String>,
    old_total: usize,
    old_ids: Vec<String>,
    cause: Cause,
}

type Differences = BTreeMap<String, Difference>;

/// Every difference is pinned with its routed answer and a label that fits
/// it; every pin still differs.
fn check_pins(differences: &Differences, pins: &[Pin]) {
    let mut unpinned = Vec::new();
    for (case, difference) in differences {
        let Difference {
            total,
            ids,
            old_total,
            old_ids,
            cause,
        } = difference;
        match pins.iter().find(|pin| pin.case == case) {
            Some(pin) => {
                assert_eq!(
                    (pin.total, pin.ids.split(' ').collect::<Vec<_>>()),
                    (*total, ids.iter().map(String::as_str).collect::<Vec<_>>()),
                    "{case}: pinned answer changed ({:?})",
                    pin.label
                );
                assert!(
                    label_fits(pin.label, case, difference),
                    "{case}: label {:?} does not fit {cause:?} (today {old_total} {old_ids:?})",
                    pin.label
                );
            }
            None => unpinned.push(format!(
                "    Pin {{ case: {case:?}, label: Label::?, total: {total}, ids: {:?} }}, // {cause:?} today: {old_total} {old_ids:?}",
                ids.join(" ")
            )),
        }
    }
    let stale: Vec<String> = pins
        .iter()
        .filter(|pin| !differences.contains_key(pin.case))
        .map(|pin| format!("    {} ({:?})", pin.case, pin.label))
        .collect();
    assert!(
        stale.is_empty() && unpinned.is_empty(),
        "pins that no longer differ:\n{}\nunpinned differences:\n{}",
        stale.join("\n"),
        unpinned.join("\n")
    );
}

/// The record's indexed tokens per searchable path: the leaf the path names
/// (`\u{1}` between object keys), tokenized by the exact field's analyzer.
fn indexed_tokens_by_path(
    document: &crate::types::Document,
    paths: &[String],
    analyzer: &mut tantivy::tokenizer::TextAnalyzer,
) -> Vec<(usize, Vec<String>)> {
    fn collect(
        value: &FieldValue,
        analyzer: &mut tantivy::tokenizer::TextAnalyzer,
        out: &mut Vec<String>,
    ) {
        match value {
            FieldValue::Text(text) | FieldValue::Facet(text) => {
                let mut stream = analyzer.token_stream(text);
                while stream.advance() {
                    out.push(stream.token().text.clone());
                }
            }
            FieldValue::Array(items) => items.iter().for_each(|item| collect(item, analyzer, out)),
            _ => {}
        }
    }
    paths
        .iter()
        .enumerate()
        .filter_map(|(i, path)| {
            let mut keys = path.split('\u{1}');
            let mut value = document.fields.get(keys.next()?)?;
            for key in keys {
                let FieldValue::Object(map) = value else {
                    return None;
                };
                value = map.get(key)?;
            }
            let mut tokens = Vec::new();
            collect(value, analyzer, &mut tokens);
            (!tokens.is_empty()).then_some((i, tokens))
        })
        .collect()
}

fn rank_of(plan: &super::GlobalRankingPlan, path: usize) -> u32 {
    if !plan.attribute_criterion_enabled {
        return 0;
    }
    plan.attribute_configs
        .get(path)
        .copied()
        .flatten()
        .map(|(rank, _)| rank as u32)
        .unwrap_or(u32::MAX)
}

fn proximity_of(plan: &super::GlobalRankingPlan, by_path: &[(usize, Vec<String>)]) -> u8 {
    super::compute_proximity_score(
        &plan.query_terms,
        by_path,
        &plan.prefix_eligible,
        plan.effective_min_proximity,
        &plan.unordered_path_indexes,
    )
    .min(255) as u8
}

/// Today's ranker's own functions over `by_path`.
fn ranker_values(plan: &super::GlobalRankingPlan, by_path: &[(usize, Vec<String>)]) -> Values {
    let all: Vec<String> = by_path
        .iter()
        .flat_map(|(_, tokens)| tokens.iter().cloned())
        .collect();
    let typo = super::compute_typo_bucket_from_tokens(
        &plan.query_terms,
        &all,
        &plan.prefix_eligible,
        plan.min_word_size_for_1_typo,
        plan.min_word_size_for_2_typos,
    );
    let exact = super::compute_exact_vs_prefix_bucket(
        &plan.query_terms,
        by_path,
        &plan.searchable_paths,
        &plan.prefix_eligible,
        &plan.term_alternatives,
        &plan.exact_on_single_word_query,
        &plan.disable_exact_on_attributes,
    );
    let at = super::compute_best_attribute_index(
        &plan.query_terms,
        by_path,
        &attribute_config(plan, &plan.prefix_eligible),
    );
    (typo, rank_of(plan, at), exact, proximity_of(plan, by_path))
}

fn attribute_config<'a>(
    plan: &'a super::GlobalRankingPlan,
    prefix_eligible: &'a [bool],
) -> super::AttributeRankingConfig<'a> {
    super::AttributeRankingConfig {
        prefix_eligible,
        min_word_size_for_1_typo: plan.min_word_size_for_1_typo,
        min_word_size_for_2_typos: plan.min_word_size_for_2_typos,
        attribute_criteria_computed_by_min_proximity: plan
            .attribute_criteria_computed_by_min_proximity,
        min_proximity: plan.effective_min_proximity,
        unordered_path_indexes: &plan.unordered_path_indexes,
    }
}

/// Today's ranker per query word over the tokens `keep` keeps for that word,
/// combined as it combines words (worst typo, lowest path, exact unless a
/// prefix word is only a prefix); proximity over every indexed token, since
/// only exact and prefix tokens have positions. Equal to `ranker_values`
/// when `keep` keeps every token.
fn word_values(
    plan: &super::GlobalRankingPlan,
    by_path: &[(usize, Vec<String>)],
    mut keep: impl FnMut(usize, &str) -> bool,
) -> Values {
    let mode = if plan.query_terms.len() > 1 {
        "word"
    } else {
        plan.exact_on_single_word_query.as_str()
    };
    let (mut typo, mut path, mut exact) = (0u8, usize::MAX, 0u8);
    for word in 0..plan.query_terms.len() {
        let kept: Vec<(usize, Vec<String>)> = by_path
            .iter()
            .map(|(path, tokens)| {
                let tokens = tokens.iter().filter(|t| keep(word, t)).cloned().collect();
                (*path, tokens)
            })
            .filter(|(_, tokens): &(usize, Vec<String>)| !tokens.is_empty())
            .collect();
        let all: Vec<String> = kept.iter().flat_map(|(_, t)| t.iter().cloned()).collect();
        let term = &plan.query_terms[word..=word];
        let prefix = [plan.prefix_eligible.get(word).copied().unwrap_or(false)];
        typo = typo.max(super::compute_typo_bucket_from_tokens(
            term,
            &all,
            &prefix,
            plan.min_word_size_for_1_typo,
            plan.min_word_size_for_2_typos,
        ));
        path = path.min(super::compute_best_attribute_index(
            term,
            &kept,
            &attribute_config(plan, &prefix),
        ));
        let (is_exact, fallback) = super::criteria::single_word_exact_state(
            term,
            &kept,
            &plan.searchable_paths,
            &prefix,
            plan.term_alternatives.get(word..=word).unwrap_or(&[]),
            mode,
            &plan.disable_exact_on_attributes,
        );
        exact |= u8::from(!is_exact && fallback);
    }
    (
        typo,
        rank_of(plan, path),
        exact,
        proximity_of(plan, by_path),
    )
}

/// W4: in the joined-words (D6) and object-leaf (D7) groups a pin's label
/// could hide a tag bug, so every routed record's tag values must equal the
/// ranker's own functions run over the record's indexed tokens (the parity
/// run checks this for every routed record too). Each group must also show
/// its named difference: today's values differ for some record.
#[tokio::test]
async fn joined_and_object_tags_equal_the_ranker_over_indexed_tokens() {
    use super::tagged_route::CAPTURE;
    for (name, settings, records, queries) in groups() {
        if name != "joined" && !name.starts_with("object") {
            continue;
        }
        let (_temp, manager) = fixture(settings, records).await;
        let (mut checked, mut differs_from_today) = (0, 0);
        for query in queries {
            CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
            let opts = SearchOptions {
                limit: 23,
                ..Default::default()
            };
            let result = manager.search_with_options("t", query, &opts).unwrap();
            let captured = CAPTURE.with(|capture| capture.borrow_mut().take()).unwrap();
            if !routed(&result) {
                continue;
            }
            let [(states, plan)] = captured.as_slice() else {
                panic!(
                    "group={name} q={query:?}: {} routed executions",
                    captured.len()
                );
            };
            for record in routed_records(&manager, states, plan) {
                assert_eq!(
                    record.routed, record.indexed,
                    "group={name} q={query:?} id={}",
                    record.id
                );
                differs_from_today += usize::from(record.today != record.indexed);
                checked += 1;
            }
        }
        assert!(checked > 0, "{name}: no routed record checked");
        // The settings variants of the object group check values only.
        assert!(
            differs_from_today > 0 || name != "joined" && name != "object",
            "{name}: the named difference never showed"
        );
    }
}

/// One named group: its index settings, records and queries.
pub(super) type Group = (&'static str, IndexSettings, Vec<Value>, Vec<&'static str>);

/// Named groups: joined words, an object attribute on every record (with
/// default settings, its parent named in `disableExactOnAttributes`, and its
/// dotted nested name there), one-element arrays, numbers and booleans in a
/// searchable attribute, CJK, D8 token pairs and D9 symbols.
pub(super) fn groups() -> Vec<Group> {
    let joined: Vec<Value> = [
        "t-shirt",
        "tshirt",
        "t shirt",
        "red t-shirt",
        "shirt",
        "e-mail",
        "email",
    ]
    .iter()
    .enumerate()
    .map(|(i, title)| json!({"objectID": format!("j{i}"), "title": title}))
    .collect();
    let object: Vec<Value> = (0..12)
        .map(|i| {
            let name = ["acme", "acme lamp", "lamp", "zeta"][i % 4];
            let title = ["item", "acmeco tools", "acmeco", "lamp item"][i % 4];
            json!({"objectID": format!("o{i:02}"), "brand": {"name": name, "code": "x1"}, "title": title, "pop": i})
        })
        .collect();
    let arrays: Vec<Value> = (0..12)
        .map(|i| {
            let tag = ["lamp", "shade", "lamps", "lamp shade"][i % 4];
            json!({"objectID": format!("a{i:02}"), "tags": [tag], "title": format!("thing {i}")})
        })
        .collect();
    let scalars: Vec<Value> = (0..12)
        .map(|i| json!({"objectID": format!("s{i:02}"), "title": format!("lamp {i}"), "count": i, "flag": i % 2 == 0}))
        .collect();
    let cjk: Vec<Value> = ["東京 lamp", "東京", "lamp 京都", "lamp"]
        .iter()
        .enumerate()
        .map(|(i, title)| json!({"objectID": format!("c{i}"), "title": title}))
        .collect();
    // D8: `xxxxxxabc` is 2 from `xxxxxxca` by unrestricted Damerau, 3 by the
    // automaton's distance: today it puts d0's match in its title.
    let damerau: Vec<Value> = [
        ("xxxxxxabc", "xxxxxxzz"),
        ("other", "xxxxxxzz"),
        ("xxxxxxabc", "xxxxxxca"),
        ("other", "xxxxxxca"),
    ]
    .iter()
    .enumerate()
    .map(|(i, (title, body))| json!({"objectID": format!("d{i}"), "title": title, "body": body, "pop": i}))
    .collect();
    // D9: today's ranker folds `Sony™` into `sonytm`; the index splits it.
    let symbols: Vec<Value> = ["Sony™ headphones", "sony", "Sony TM", "sonytm", "tm"]
        .iter()
        .enumerate()
        .map(|(i, title)| json!({"objectID": format!("y{i}"), "title": title, "pop": if i == 0 { 10 } else { i }}))
        .collect();
    let with = |searchable: &[&str], disabled: &[&str]| IndexSettings {
        searchable_attributes: Some(searchable.iter().map(|s| s.to_string()).collect()),
        disable_exact_on_attributes: Some(disabled.iter().map(|s| s.to_string()).collect()),
        custom_ranking: Some(vec!["desc(pop)".into()]),
        ..Default::default()
    };
    let popular = IndexSettings {
        custom_ranking: Some(vec!["desc(pop)".into()]),
        ..Default::default()
    };
    let object_queries = vec!["acme", "lamp", "zeta", "acm", "x1"];
    vec![
        (
            "joined",
            IndexSettings::default(),
            joined,
            vec!["tshirt", "shirt", "t", "email", "mail", "tshir"],
        ),
        (
            "object",
            IndexSettings::default(),
            object.clone(),
            object_queries.clone(),
        ),
        (
            "object_parent_disabled",
            with(&["title", "brand"], &["brand"]),
            object.clone(),
            object_queries.clone(),
        ),
        (
            "object_nested_disabled",
            with(&["title", "brand"], &["brand.name"]),
            object,
            object_queries,
        ),
        (
            "arrays",
            IndexSettings::default(),
            arrays,
            vec!["lamp", "shade", "lam", "lamps"],
        ),
        (
            "scalars",
            IndexSettings::default(),
            scalars,
            vec!["lamp", "3", "true", "lam"],
        ),
        (
            "cjk",
            IndexSettings::default(),
            cjk,
            vec!["東京", "lamp", "京"],
        ),
        (
            "damerau",
            with(&["title", "body"], &[]),
            damerau,
            vec!["xxxxxxca", "xxxxxxca "],
        ),
        (
            "symbols",
            popular,
            symbols,
            vec!["sony", "sony ", "sonytm", "tm"],
        ),
    ]
    .into_iter()
    .chain(word_groups())
    .collect()
}

/// Several-word groups: each special record (popularity 0 or 100) among 60
/// fillers that hold the query's words a fixed distance apart, so a
/// position difference moves the special record across them. Over 50 hits,
/// the routed answer is the one returned (under 50 the split-and-join
/// second run answers, on today's path).
fn word_groups() -> Vec<Group> {
    let padded = |prefix: &str, special: Vec<Value>, filler: &dyn Fn(usize) -> Value| {
        let mut records: Vec<Value> = special
            .into_iter()
            .enumerate()
            .map(|(i, mut record)| {
                record["objectID"] = json!(format!("{prefix}s{i}"));
                record
            })
            .collect();
        records.extend((0..60).map(|i| {
            let mut record = filler(i);
            record["objectID"] = json!(format!("{prefix}f{i:02}"));
            record["pop"] = json!(i + 1);
            record
        }));
        records
    };
    let popular = |searchable: Option<&[&str]>| IndexSettings {
        searchable_attributes: searchable.map(|s| s.iter().map(|s| s.to_string()).collect()),
        custom_ranking: Some(vec!["desc(pop)".into()]),
        ..Default::default()
    };
    vec![
        (
            // D6: the joined token `tshirt` takes its own position.
            "joined_positions",
            popular(None),
            padded(
                "j",
                vec![json!({"title": "red t-shirt cotton", "pop": 100})],
                &|_| json!({"title": "red big blue cotton"}),
            ),
            vec!["red cotton", "red cott"],
        ),
        (
            // D9a: each CJK character takes its own position.
            "cjk_positions",
            popular(None),
            padded(
                "c",
                vec![json!({"title": "Samsung 갤럭시 Galaxy", "pop": 100})],
                &|_| json!({"title": "samsung big new galaxy"}),
            ),
            vec!["samsung galaxy", "samsung gal"],
        ),
        (
            // CJK glued to Latin: one token today (typo 3), two words in the
            // index; the fillers' distance 4 equals the record's on tags.
            "cjk_glued",
            popular(None),
            padded(
                "g",
                vec![json!({"title": "Samsung갤럭시 Galaxy", "pop": 100})],
                &|_| json!({"title": "samsung big new red galaxy"}),
            ),
            vec!["samsung galaxy", "samsung gal"],
        ),
        (
            // D9b: `Sony™` is `sonytm` today, `sony` in the index.
            "symbols_tm",
            popular(None),
            padded(
                "y",
                vec![json!({"title": "Sony™ headphones", "pop": 0})],
                &|_| json!({"title": "sony big headphones"}),
            ),
            vec!["sony headphones", "sony head"],
        ),
        (
            // D9c: `½` is two tokens today (distance 3), one in the index
            // (distance 2).
            "symbols_half",
            popular(None),
            padded(
                "h",
                vec![json!({"title": "glass ½ cup", "pop": 100})],
                &|_| json!({"title": "glass big cup"}),
            ),
            vec!["glass cup", "glass cu"],
        ),
        (
            // D7 for several words: the words under one object leaf.
            "object_words",
            popular(None),
            padded(
                "o",
                vec![
                    json!({"title": "item", "brand": {"name": "acme lamp", "code": "x1"}, "pop": 0}),
                ],
                &|_| json!({"title": "acme big lamp", "brand": {"name": "zeta", "code": "x2"}}),
            ),
            vec!["acme lamp", "acme la"],
        ),
        (
            // D7 on an index that also holds a two-element array (every
            // `tags`), so today's path is the stored-record collector.
            "object_leaves",
            popular(None),
            padded(
                "l",
                vec![
                    json!({"title": "item", "brand": {"name": "acme lamp"}, "tags": ["x", "y"], "pop": 0}),
                ],
                &|_| json!({"title": "acme big lamp", "brand": {"name": "zeta"}, "tags": ["x", "y"]}),
            ),
            vec!["acme lamp", "acme la"],
        ),
        (
            // String arrays: the elements' positions in the index.
            "arrays_words",
            popular(None),
            padded(
                "a",
                vec![json!({"tags": ["reading", "lamp"], "title": "thing", "pop": 0})],
                &|_| json!({"tags": ["reading big lamp"], "title": "thing"}),
            ),
            vec!["reading lamp", "reading la"],
        ),
        (
            // D10: the index drops an array's object elements.
            "object_arrays",
            popular(Some(&["title", "parts"])),
            padded(
                "p",
                vec![
                    json!({"title": "reading desk lamp", "parts": [{"name": "reading lamp"}], "pop": 0}),
                    // `parts` as text elsewhere makes it a searchable path.
                    json!({"title": "desk", "parts": "reading big lamp", "pop": 0}),
                ],
                &|_| json!({"title": "reading desk lamp"}),
            ),
            vec!["reading lamp", "reading lam"],
        ),
    ]
}

/// P1: each several-word group's routed answer against today's answer on
/// the same records with every array replaced by its element or its texts
/// joined (an index without arrays). Prints the three answers per query.
#[tokio::test]
async fn word_groups_against_an_index_without_arrays() {
    let flat = |record: &Value| -> Value {
        let mut record = record.clone();
        for value in record.as_object_mut().unwrap().values_mut() {
            match value.as_array().map(Vec::as_slice) {
                Some([only]) => *value = only.clone(),
                Some(texts) => {
                    let texts: Vec<_> = texts.iter().filter_map(Value::as_str).collect();
                    *value = json!(texts.join(" "));
                }
                None => {}
            }
        }
        record
    };
    let (mut lines, mut differ) = (Vec::new(), BTreeSet::new());
    for (name, settings, records, queries) in word_groups() {
        let without: Vec<Value> = records.iter().map(flat).collect();
        let (_a, arrays) = fixture(settings.clone(), records).await;
        let (_b, plain) = fixture(settings, without).await;
        for query in queries {
            let opts = SearchOptions {
                limit: 7,
                ..Default::default()
            };
            let today = || SearchOptions {
                requires_todays_ranking: true,
                ..opts
            };
            let new = arrays.search_with_options("t", query, &opts).unwrap();
            let old = arrays.search_with_options("t", query, &today()).unwrap();
            let flat = plain.search_with_options("t", query, &today()).unwrap();
            assert!(routed(&new) && new.total >= 50, "{name} {query}");
            lines.push(format!(
                "{name} {query:?}: today {:?} routed {:?} without arrays {:?}",
                ids(&old),
                ids(&new),
                ids(&flat)
            ));
            if ids(&new) != ids(&flat) {
                differ.insert(name);
            }
        }
    }
    eprintln!("{}", lines.join("\n"));
    // The index's own tokens: joined words, CJK characters (apart or glued
    // to Latin), `™` and `½` (design D8, D9a-c), and #352's D10.
    // Sub-objects (D7) and string arrays route as the index without arrays
    // answers today.
    let tokenization = [
        "cjk_glued",
        "cjk_positions",
        "joined_positions",
        "object_arrays",
        "symbols_half",
        "symbols_tm",
    ];
    assert_eq!(differ, BTreeSet::from(tokenization));
}

/// B1: a nested leaf under an attribute named in the request's
/// `disableExactOnAttributes` ranks as today: the ranker compares the raw
/// path (`brand\u{1}name`), so `brand` does not disable the nested leaf.
#[tokio::test]
async fn nested_leaf_under_a_disabled_parent_ranks_as_today() {
    let settings = IndexSettings {
        searchable_attributes: Some(vec!["title".into(), "brand".into()]),
        custom_ranking: Some(vec!["desc(pop)".into()]),
        ..Default::default()
    };
    let records = vec![
        json!({"objectID": "R1", "title": "acmeco tools", "brand": {"name": "acme"}, "pop": 1}),
        json!({"objectID": "R2", "title": "acmeco", "brand": {"name": "x"}, "pop": 2}),
    ];
    let (_temp, manager) = fixture(settings, records).await;
    let disabled = ["brand".to_string()];
    let opts = SearchOptions {
        limit: 10,
        disable_exact_on_attributes: Some(&disabled),
        ..Default::default()
    };
    let new = manager.search_with_options("t", "acme", &opts).unwrap();
    let old = manager
        .search_with_options(
            "t",
            "acme",
            &SearchOptions {
                requires_todays_ranking: true,
                ..opts
            },
        )
        .unwrap();
    assert!(routed(&new));
    assert_eq!(ids(&old), vec!["R1", "R2"]);
    assert_eq!(ids(&new), ids(&old));
}
