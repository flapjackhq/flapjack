//! The single decision, once per executed query and before its parse: rank
//! this execution's words from tags, or take today's path.
use super::complex_text::MAX_TERMS;
use super::fast::FastRankingComputer;
use super::tagged_word::{TagConfig, TagState, TaggedWordQuery, WordSpec};
use super::GlobalRankingPlan;
use crate::error::{FlapjackError, Result};
use crate::index::document::DocumentConverter;
use crate::index::settings::IndexSettings;
use crate::index::tag_budget::{TagBudget, TagFanOut};
use crate::index::tag_terms;
use crate::query::filter::FilterCompiler;
use crate::types::{FieldValue, Filter, TagExecution};
use std::sync::Arc;
use tantivy::query::{BooleanQuery, Occur, Query};
use tantivy::schema::{Field, Schema, Term};
use tantivy::Searcher;

/// List-map bytes charged per word while it plans. Measured on the typo walk
/// of `route_allowance_covers_the_typo_walk_map`: see that test.
pub(crate) const LIST_MAP_ALLOWANCE: u64 = 8 * 1024 * 1024;

/// R34: several words keep today's path when the rarest word's list entries,
/// or the filter's matches if fewer, times this are fewer than all words'
/// entries. Today's path ranks each match of the rarest word (and of the
/// filter) at most once; tags read every entry of every word. The factor is today's cost per match over the tags' cost per entry
/// (10.8 ns, the one-word prototype at 605k): 37 us per match for a word
/// matched only by typo (`reading lamx`), against 6.9 us for two words held
/// exactly (both on engine 48b9, 3M). The typo row's factor is taken, so
/// today's path is chosen only when it is cheaper even at its slower rate.
pub(crate) const RARE_WORD_FACTOR: u64 = 3_400;

/// R34 for a filter's matches when every word has an exact or prefix list:
/// today's path at 8.9 us per match over the tags' 10.8 ns per entry.
const FILTERED_FACTOR: u64 = 820;

/// A routed execution's tag states (one per word) and the plan they were
/// built for.
#[cfg(test)]
pub(crate) type Captured = (Vec<Arc<TagState>>, Arc<GlobalRankingPlan>);

#[cfg(test)]
thread_local! {
    /// When set, each routed execution on this thread leaves its tag state
    /// and plan here, so a test can check every record's tag. Off by default:
    /// a captured state keeps its budget charge.
    pub(crate) static CAPTURE: std::cell::RefCell<Option<Vec<Captured>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// When set, timed parts of each search on this thread, in order:
    /// `count` and `rank` (count, then rank) and each execution's ranking
    /// call (`execution`), in milliseconds. For the measurement harness.
    pub(crate) static TIMES: std::cell::RefCell<Option<Vec<(&'static str, f64)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn note_time(part: &'static str, since: std::time::Instant) {
    TIMES.with(|times| {
        if let Some(times) = times.borrow_mut().as_mut() {
            times.push((part, since.elapsed().as_secs_f64() * 1e3));
        }
    });
}

/// Why an execution keeps today's path. One variant per numbered condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TodaysPath {
    /// R3: the variant has no token, or a token holds CJK.
    NotPlainWords,
    /// R4: the ranker's terms are not exactly those tokens, or one has
    /// another form.
    RankerTerms,
    /// R5: plural forms exist for a word.
    PluralForms,
    /// R6: a stemmer is on.
    Stemmer,
    /// R7: more than one variant in this execution.
    Variants,
    /// R8: all words optional.
    AllOptional,
    /// R9: relevancy strictness below 100.
    Strictness,
    /// R10: a geo constraint.
    Geo,
    /// R12, R13, R26: the caller reads today's score or browses.
    Requested,
    /// R15: typo tolerance off for the request.
    TypoOff,
    /// R16: typo tolerance disabled on words or attributes.
    TypoDisabled,
    /// R17: a prefix word over twenty letters.
    LongPrefix,
    /// R18: a tokenisation setting is not default, or the query decompounds.
    Tokenization,
    /// R19: advanced syntax on.
    AdvancedSyntax,
    /// R20: optional filters present.
    OptionalFilters,
    /// R21: a rule pinned, hid, rewrote the query or restricted attributes.
    Rules,
    /// R22: distinct.
    Distinct,
    /// R23: more than 64 searchable paths.
    ManyPaths,
    /// R24: a 1-2 letter word alone whose expansion differs from its prefix
    /// flag.
    ShortWordShape,
    /// R27: a segment of the searcher is unstamped.
    Unstamped,
    /// R29: the fast ranker cannot prepare.
    CannotPrepare,
    /// R30: parser and ranker disagree on a word's prefix flag.
    PrefixFlag,
    /// R31: the search's own upper bound exceeds the whole budget, or a
    /// quarter of it for several words.
    OverBudget,
    /// R32: more words than the several-word ranker holds.
    ManyWords,
    /// R33: several words with `attributeCriteriaComputedByMinProximity`
    /// (the attribute then needs every path's positions).
    MinProximityAttribute,
    /// R34: the rarest word, or the filter, is rare enough that today's path
    /// is cheaper.
    RareWord,
}

impl TodaysPath {
    /// Every reason, in declaration order (`reason as usize` indexes it).
    pub(crate) const ALL: [TodaysPath; 26] = {
        use TodaysPath::*;
        [
            NotPlainWords,
            RankerTerms,
            PluralForms,
            Stemmer,
            Variants,
            AllOptional,
            Strictness,
            Geo,
            Requested,
            TypoOff,
            TypoDisabled,
            LongPrefix,
            Tokenization,
            AdvancedSyntax,
            OptionalFilters,
            Rules,
            Distinct,
            ManyPaths,
            ShortWordShape,
            Unstamped,
            CannotPrepare,
            PrefixFlag,
            OverBudget,
            ManyWords,
            MinProximityAttribute,
            RareWord,
        ]
    };
}

// `TodaysPath::ALL[reason as usize] == reason` for every reason.
const _: () = {
    let mut i = 0;
    while i < TodaysPath::ALL.len() {
        assert!(TodaysPath::ALL[i] as usize == i);
        i += 1;
    }
};

/// What the caller knows about one execution, gathered from the parser and
/// the request. Plan facts are read from the plan itself.
#[derive(Debug, Clone, Default)]
pub(crate) struct RouteFacts {
    pub variants: usize,
    /// The parser's tokens for the variant, as `parse` splits them.
    pub tokens: Vec<String>,
    pub has_trailing_space: bool,
    /// The parser's prefix flag for each token.
    pub prefixes: Vec<bool>,
    pub query_type: String,
    pub plural_forms: bool,
    pub stemmer: bool,
    pub all_optional: bool,
    pub requires_todays_ranking: bool,
    pub typo_tolerance: bool,
    pub typo_disabled: bool,
    pub tokenization_changed: bool,
    pub advanced_syntax: bool,
    pub optional_filters: bool,
    pub rules_shape_results: bool,
    pub distinct: bool,
}

/// The request-level conditions, in R order. `None`: nothing here keeps
/// today's path; the segment, budget and ranker checks follow.
pub(crate) fn todays_path(facts: &RouteFacts, plan: &GlobalRankingPlan) -> Option<TodaysPath> {
    use TodaysPath::*;
    let tokens = facts.tokens.as_slice();
    if tokens.is_empty()
        || tokens
            .iter()
            .any(|token| token.chars().any(crate::query::parser::is_cjk))
    {
        return Some(NotPlainWords);
    }
    if tokens.len() > MAX_TERMS {
        return Some(ManyWords);
    }
    let alternatives_are_the_words = tokens.iter().enumerate().all(|(i, token)| {
        plan.term_alternatives
            .get(i)
            .is_none_or(|forms| forms.iter().all(|form| form == token))
    });
    if plan.query_terms != tokens || !alternatives_are_the_words {
        return Some(RankerTerms);
    }
    let several = tokens.len() > 1;
    let long_prefix = tokens.iter().zip(&facts.prefixes).any(|(token, prefix)| {
        *prefix && token.chars().count() > crate::index::MAX_INDEXED_PREFIX_CHARS
    });
    // One word alone of 1-2 letters is parsed as a short query, whose
    // expansion follows the trailing space, not the query type.
    let short_shape = !several
        && tokens[0].chars().count() <= 2
        && ((!facts.has_trailing_space && facts.query_type == "prefixNone")
            || (facts.has_trailing_space && facts.query_type == "prefixAll"));
    let checks = [
        (facts.plural_forms, PluralForms),
        (facts.stemmer, Stemmer),
        (facts.variants != 1, Variants),
        (
            facts.all_optional || plan.all_query_words_optional,
            AllOptional,
        ),
        (plan.strictness != 100, Strictness),
        (plan.geo.is_some(), Geo),
        (facts.requires_todays_ranking, Requested),
        (!facts.typo_tolerance, TypoOff),
        (facts.typo_disabled, TypoDisabled),
        (long_prefix, LongPrefix),
        (facts.tokenization_changed, Tokenization),
        (facts.advanced_syntax, AdvancedSyntax),
        (
            facts.optional_filters
                || plan
                    .optional_filter_groups
                    .as_ref()
                    .is_some_and(|groups| !groups.is_empty()),
            OptionalFilters,
        ),
        (facts.rules_shape_results, Rules),
        (facts.distinct, Distinct),
        (plan.searchable_paths.len() > 64, ManyPaths),
        (short_shape, ShortWordShape),
        (plan.prefix_eligible != facts.prefixes, PrefixFlag),
        (
            several
                && plan.attribute_criterion_enabled
                && plan.attribute_criteria_computed_by_min_proximity,
            MinProximityAttribute,
        ),
    ];
    checks
        .into_iter()
        .find_map(|(holds, reason)| holds.then_some(reason))
}

/// At most this many records pass `filter`, from the dictionary alone (no
/// pass over the filter's lists): an equality is at most the summed document
/// frequencies of the terms it compiles to, `And` the smallest of its known
/// parts, `Or` the sum of its parts. `None` for anything else (ranges,
/// negations): R34 then looks at the words alone.
pub(crate) fn filter_bound(
    filter: &Filter,
    compiler: &FilterCompiler,
    settings: Option<&IndexSettings>,
    searcher: &Searcher,
) -> Option<u64> {
    match filter {
        // A number compiles to a fast-field range, which names no term; the
        // inverted index holds it as the i64 term indexing writes.
        Filter::Equals {
            field,
            value: FieldValue::Integer(number),
        } => {
            let json = searcher.schema().get_field("_json_filter").ok()?;
            let mut term = Term::from_field_json_path(json, field, false);
            term.append_type_and_fast_value(*number);
            searcher.doc_freq(&term).ok()
        }
        Filter::Equals { .. } => {
            let query = compiler.compile(filter, settings).ok()?;
            let mut terms = Vec::new();
            query.query_terms(&mut |term, _| terms.push(term.clone()));
            if terms.is_empty() {
                return None;
            }
            terms.iter().try_fold(0u64, |sum, term| {
                searcher.doc_freq(term).ok().map(|n| sum.saturating_add(n))
            })
        }
        Filter::And(parts) => parts
            .iter()
            .filter_map(|part| filter_bound(part, compiler, settings, searcher))
            .min(),
        Filter::Or(parts) => parts
            .iter()
            .map(|part| filter_bound(part, compiler, settings, searcher))
            .try_fold(0u64, |sum, part| part.map(|n| sum.saturating_add(n))),
        _ => None,
    }
}

/// One word's upper bound: a dense tag for every record of the searcher,
/// plus the fixed list-map allowance.
pub(crate) fn upper_bound(searcher: &Searcher) -> u64 {
    let records: u64 = searcher
        .segment_readers()
        .iter()
        .map(|reader| u64::from(reader.max_doc()))
        .sum();
    4 * records + LIST_MAP_ALLOWANCE
}

/// A routed execution: one tag state per word, in query order, and the
/// ranker prepared over them.
pub(crate) struct Routed {
    pub states: Vec<Arc<TagState>>,
    pub computer: FastRankingComputer,
    /// What count, then rank did for this execution.
    pub count: Arc<super::count_rank::CountStats>,
    pub filter: Option<Filter>,
    pub estimates: bool,
}

impl Routed {
    /// The query standing in for the parse: every word's tags, joined by
    /// `Must` as the parser joins words.
    pub(crate) fn query(&self) -> Box<dyn Query> {
        if let [state] = self.states.as_slice() {
            return Box::new(TaggedWordQuery {
                state: Arc::clone(state),
            });
        }
        #[cfg(test)]
        self.states[0].note_boolean_wrapper();
        Box::new(BooleanQuery::new(
            self.states
                .iter()
                .map(|state| {
                    let word = TaggedWordQuery {
                        state: Arc::clone(state),
                    };
                    (Occur::Must, Box::new(word) as Box<dyn Query>)
                })
                .collect(),
        ))
    }

    /// The execution's report: every word's counters summed.
    pub(crate) fn report(&self) -> TagExecution {
        let words = self
            .states
            .iter()
            .map(|state| state.report())
            .reduce(|a, b| TagExecution {
                routed: true,
                words: a.words + b.words,
                builds: a.builds + b.builds,
                reuses: a.reuses + b.reuses,
                dense: a.dense + b.dense,
                sparse: a.sparse + b.sparse,
                bytes: a.bytes + b.bytes,
                list_map_bytes: a.list_map_bytes + b.list_map_bytes,
                position_reads: a.position_reads + b.position_reads,
                ..Default::default()
            })
            .unwrap_or_default();
        self.count.report(words)
    }
}

pub(crate) struct RouteContext<'a> {
    pub plan: &'a Arc<GlobalRankingPlan>,
    pub searcher: &'a Searcher,
    pub converter: &'a Arc<DocumentConverter>,
    pub schema: &'a Schema,
    pub exact_field: Field,
    pub budget: &'a Arc<TagBudget>,
    pub fan_out: Option<&'a Arc<TagFanOut>>,
    /// At most this many records pass the request's filter, when known
    /// (`filter_bound`); asked only by R34.
    pub filter_bound: &'a dyn Fn() -> Option<u64>,
    pub filter: Option<&'a Filter>,
    pub estimates: bool,
}

/// Decides the route and, when routed, charges, plans and prepares. Errors
/// only when the budget has no room (503) or a read fails.
pub(crate) fn route(
    facts: &RouteFacts,
    context: RouteContext<'_>,
    specs: impl FnOnce() -> Option<Vec<WordSpec>>,
) -> Result<std::result::Result<Routed, TodaysPath>> {
    let budget = Arc::clone(context.budget);
    let decided = decide(facts, context, specs);
    match &decided {
        Ok(Err(reason)) => budget.note_todays_path(*reason),
        Err(FlapjackError::SearchBudgetExhausted) => budget.note_exhausted(),
        _ => {}
    }
    decided
}

fn decide(
    facts: &RouteFacts,
    context: RouteContext<'_>,
    specs: impl FnOnce() -> Option<Vec<WordSpec>>,
) -> Result<std::result::Result<Routed, TodaysPath>> {
    let RouteContext {
        plan,
        searcher,
        converter,
        schema,
        exact_field,
        budget,
        fan_out,
        filter_bound,
        filter,
        estimates,
    } = context;
    if let Some(reason) = todays_path(facts, plan) {
        return Ok(Err(reason));
    }
    for reader in searcher.segment_readers() {
        if !tag_terms::segment_is_stamped(reader, exact_field)? {
            return Ok(Err(TodaysPath::Unstamped));
        }
    }
    let words = facts.tokens.len() as u64;
    let bound = words.saturating_mul(upper_bound(searcher));
    // W5: several words may hold at most a quarter of the budget, so one
    // long query cannot block every other search.
    let share = if words > 1 { 4 } else { 1 };
    if bound > budget.limit() / share {
        return Ok(Err(TodaysPath::OverBudget));
    }
    let Some(specs) = specs().filter(|specs| specs.len() as u64 == words) else {
        return Ok(Err(TodaysPath::NotPlainWords));
    };
    let Ok(computer) =
        FastRankingComputer::prepare_tagged(Arc::clone(plan), searcher, converter, schema)?
    else {
        return Ok(Err(TodaysPath::CannotPrepare));
    };
    let states: Vec<Arc<TagState>> = specs
        .into_iter()
        .map(|spec| {
            let config = TagConfig {
                exact_eligible: exact_eligible(plan),
                alone: words == 1 && spec.prefix && plan.exact_on_single_word_query == "attribute",
            };
            Arc::new(TagState::new(spec, config).with_prefix_cache(plan.column_cache.clone()))
        })
        .collect();
    // The fan-out wait comes first and holds no budget; the budget wait is
    // bounded and holds the fan-out slot. Neither waits holding budget.
    // While the words plan, only their list-map allowance is charged (W4a),
    // tried without waiting. With no room the words plan anyway (dictionary
    // reads, within that allowance): a search R34 sends to today's path
    // neither waits nor answers 503; one that stays on the tags waits once
    // below, for the planned size.
    let slot = {
        let _timer = crate::query::diagnostics::PlanTimer::start("fan_out_wait");
        fan_out.map(|group| group.enter(bound, budget.limit() / 2))
    };
    let allowance = budget.charge(words * LIST_MAP_ALLOWANCE, std::time::Duration::ZERO);
    let uncharged = allowance.is_none();
    let holder = &states[0];
    holder.hold(allowance, slot);
    let mut planned = 0u64;
    {
        let _timer = crate::query::diagnostics::PlanTimer::start("dictionary_plan");
        for state in &states {
            planned = planned.saturating_add(state.plan(searcher)?);
        }
    }
    let matching = || states.iter().map(|state| state.matching());
    let (entries, rarest): (u64, u64) = (matching().sum(), matching().min().unwrap_or(0));
    if words > 1 {
        // A word matched only by typo costs today's path more per match.
        let factor = if states.iter().all(|state| state.has_positions()) {
            FILTERED_FACTOR
        } else {
            RARE_WORD_FACTOR
        };
        let filtered = filter_bound().is_some_and(|f| f.saturating_mul(factor) < entries);
        if filtered || rarest.saturating_mul(RARE_WORD_FACTOR) < entries {
            return Ok(Err(TodaysPath::RareWord));
        }
    }
    // The tags: grown now if the budget has room, else waited for once,
    // holding no budget while waiting.
    if uncharged || !holder.resize_charge(planned) {
        holder.replace_charge(None);
        let _timer = crate::query::diagnostics::PlanTimer::start("budget_wait");
        let Some(charge) = budget.charge(planned, budget.wait()) else {
            return Err(FlapjackError::SearchBudgetExhausted);
        };
        holder.replace_charge(Some(charge));
    }
    budget.note_routed();
    #[cfg(test)]
    CAPTURE.with(|capture| {
        if let Some(captured) = capture.borrow_mut().as_mut() {
            captured.push((states.clone(), Arc::clone(plan)));
        }
    });
    Ok(Ok(Routed {
        computer: computer.with_tags(states.clone()),
        states,
        count: Default::default(),
        filter: filter.cloned(),
        estimates,
    }))
}

/// Paths on which an exact word counts: the ranker's own rule on the raw
/// path, so `brand` names `brand` alone and not a nested `brand\u{1}name`.
fn exact_eligible(plan: &GlobalRankingPlan) -> u64 {
    let mut eligible = 0u64;
    for (i, path) in plan.searchable_paths.iter().enumerate().take(64) {
        if !super::criteria::is_path_disabled_for_exact(path, &plan.disable_exact_on_attributes) {
            eligible |= 1 << i;
        }
    }
    eligible
}
