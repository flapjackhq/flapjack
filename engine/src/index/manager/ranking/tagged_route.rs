//! The single decision, once per executed query and before its parse: rank
//! this execution's one word from tags, or take today's path.
use super::fast::FastRankingComputer;
use super::tagged_word::{TagConfig, TagState, WordSpec};
use super::GlobalRankingPlan;
use crate::error::{FlapjackError, Result};
use crate::index::document::DocumentConverter;
use crate::index::tag_budget::{TagBudget, TagFanOut};
use crate::index::tag_terms;
use std::sync::Arc;
use tantivy::schema::{Field, Schema};
use tantivy::Searcher;

/// List-map bytes charged before planning, besides the tags. Measured on the
/// typo walk of `route_allowance_covers_the_typo_walk_map`: see that test.
pub(crate) const LIST_MAP_ALLOWANCE: u64 = 8 * 1024 * 1024;

/// A routed execution's tag state and the plan it was built for.
#[cfg(test)]
pub(crate) type Captured = (Arc<TagState>, Arc<GlobalRankingPlan>);

#[cfg(test)]
thread_local! {
    /// When set, each routed execution on this thread leaves its tag state
    /// and plan here, so a test can check every record's tag. Off by default:
    /// a captured state keeps its budget charge.
    pub(crate) static CAPTURE: std::cell::RefCell<Option<Vec<Captured>>> =
        const { std::cell::RefCell::new(None) };
}

/// Why an execution keeps today's path. One variant per numbered condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TodaysPath {
    /// R3: the variant is not exactly one token, or the token holds CJK.
    NotOnePlainWord,
    /// R4: the ranker's terms are not exactly that token, or it has another form.
    RankerTerms,
    /// R5: plural forms exist for the word.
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
    /// R24: a 1-2 letter word whose expansion differs from its prefix flag.
    ShortWordShape,
    /// R27: a segment of the searcher is unstamped.
    Unstamped,
    /// R29: the fast ranker cannot prepare.
    CannotPrepare,
    /// R30: parser and ranker disagree on the prefix flag.
    PrefixFlag,
    /// R31: the search's own upper bound exceeds the whole budget.
    OverBudget,
}

impl TodaysPath {
    /// Every reason, in declaration order (`reason as usize` indexes it).
    pub(crate) const ALL: [TodaysPath; 23] = {
        use TodaysPath::*;
        [
            NotOnePlainWord,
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
    /// The parser's prefix flag for the one token.
    pub prefix: bool,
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
    let one = match facts.tokens.as_slice() {
        [token] if !token.chars().any(crate::query::parser::is_cjk) => token,
        _ => return Some(NotOnePlainWord),
    };
    let alternatives_are_the_word = plan
        .term_alternatives
        .first()
        .is_none_or(|forms| forms.iter().all(|form| form == one));
    if plan.query_terms.len() != 1 || &plan.query_terms[0] != one || !alternatives_are_the_word {
        return Some(RankerTerms);
    }
    let chars = one.chars().count();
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
        (
            facts.prefix && chars > crate::index::MAX_INDEXED_PREFIX_CHARS,
            LongPrefix,
        ),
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
        (
            chars <= 2
                && ((!facts.has_trailing_space && facts.query_type == "prefixNone")
                    || (facts.has_trailing_space && facts.query_type == "prefixAll")),
            ShortWordShape,
        ),
        (
            plan.prefix_eligible.first().copied() != Some(facts.prefix),
            PrefixFlag,
        ),
    ];
    checks
        .into_iter()
        .find_map(|(holds, reason)| holds.then_some(reason))
}

/// The upper bound charged before the word's lists are read: a dense tag for
/// every record of the searcher, plus the fixed list-map allowance. The stamp
/// lookups and the ranker's preparation come before the charge.
pub(crate) fn upper_bound(searcher: &Searcher) -> u64 {
    let records: u64 = searcher
        .segment_readers()
        .iter()
        .map(|reader| u64::from(reader.max_doc()))
        .sum();
    4 * records + LIST_MAP_ALLOWANCE
}

/// A routed execution: the tag state and the ranker prepared over it.
pub(crate) struct Routed {
    pub state: Arc<TagState>,
    pub computer: FastRankingComputer,
}

pub(crate) struct RouteContext<'a> {
    pub plan: &'a Arc<GlobalRankingPlan>,
    pub searcher: &'a Searcher,
    pub converter: &'a Arc<DocumentConverter>,
    pub schema: &'a Schema,
    pub exact_field: Field,
    pub budget: &'a Arc<TagBudget>,
    pub fan_out: Option<&'a Arc<TagFanOut>>,
}

/// Decides the route and, when routed, charges, plans and prepares. Errors
/// only when the budget has no room (503) or a read fails.
pub(crate) fn route(
    facts: &RouteFacts,
    context: RouteContext<'_>,
    spec: impl FnOnce() -> Option<WordSpec>,
) -> Result<std::result::Result<Routed, TodaysPath>> {
    let budget = Arc::clone(context.budget);
    let decided = decide(facts, context, spec);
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
    spec: impl FnOnce() -> Option<WordSpec>,
) -> Result<std::result::Result<Routed, TodaysPath>> {
    let RouteContext {
        plan,
        searcher,
        converter,
        schema,
        exact_field,
        budget,
        fan_out,
    } = context;
    if let Some(reason) = todays_path(facts, plan) {
        return Ok(Err(reason));
    }
    for reader in searcher.segment_readers() {
        if !tag_terms::segment_is_stamped(reader, exact_field)? {
            return Ok(Err(TodaysPath::Unstamped));
        }
    }
    let bound = upper_bound(searcher);
    if bound > budget.limit() {
        return Ok(Err(TodaysPath::OverBudget));
    }
    let Some(spec) = spec() else {
        return Ok(Err(TodaysPath::NotOnePlainWord));
    };
    let Ok(computer) =
        FastRankingComputer::prepare_tagged(Arc::clone(plan), searcher, converter, schema)?
    else {
        return Ok(Err(TodaysPath::CannotPrepare));
    };
    let config = TagConfig {
        exact_eligible: exact_eligible(plan),
        alone: spec.prefix && plan.exact_on_single_word_query == "attribute",
    };
    // The fan-out wait comes first and holds no budget; the budget wait is
    // bounded and holds the fan-out slot. Neither waits holding tag memory.
    let slot = fan_out.map(|group| group.enter(bound, budget.limit() / 2));
    let Some(charge) = budget.charge(bound, budget.wait()) else {
        return Err(FlapjackError::SearchBudgetExhausted);
    };
    let state = Arc::new(TagState::new(spec, config));
    state.hold(charge, slot);
    let planned = state.plan(searcher)?;
    if !state.resize_charge(planned) {
        return Err(FlapjackError::SearchBudgetExhausted);
    }
    budget.note_routed();
    #[cfg(test)]
    CAPTURE.with(|capture| {
        if let Some(states) = capture.borrow_mut().as_mut() {
            states.push((Arc::clone(&state), Arc::clone(plan)));
        }
    });
    Ok(Ok(Routed {
        computer: computer.with_tags(Arc::clone(&state)),
        state,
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
