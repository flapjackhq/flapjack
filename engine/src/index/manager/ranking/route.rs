//! Where a ranked search orders its matches: one decision, made once per
//! query at `QueryExecutor::execute_global_ranking`.
//!
//! [`ranking_route`] decides from the plan and the request alone. Causes that
//! can only be seen once a segment's columns are opened stay in
//! `FastRankingComputer::prepare`, which returns one of the segment-time
//! [`CollectorReason`]s instead of a computer.
use super::complex_text::MAX_TERMS;
use super::fast::{key_parts, KEY_WIDTH};
use super::GlobalRankingPlan;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    /// The column key over every match (`FastRankingComputer::collector`).
    Fast,
    /// A key of configured attributes only, no facets and an unfiltered
    /// query: the index's cached static order (`all_matches`).
    Static,
    /// The stored-record collector (`GlobalRankingCollector`).
    Collector(CollectorReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CollectorReason {
    // Decided by `ranking_route`, before any segment is opened.
    /// Window 0 (a count with geo, pins or hides): nothing is ranked.
    CountOnly,
    /// The plan carries no column cache.
    NoColumnCache,
    /// A geo filter or sort (`around`, box or polygon).
    Geo,
    /// relevancyStrictness other than 100.
    Strictness,
    /// More query words than the fast text key holds.
    TooManyWords,
    /// More key parts than the fast key holds.
    KeyTooWide,
    // Returned by `FastRankingComputer::prepare`, per segment.
    /// A searchable attribute holds nested objects, arrays or non-text values.
    SearchableColumns,
    /// The optional-filter summaries exceed their memory budget.
    OptionalFilterColumns,
    /// A record has no `_id` column value.
    IdColumn,
    // A segment lacks a static rank array the key needs, and why.
    /// Its build is running (the search waited its bound, if it had one).
    RanksBuilding,
    /// No running build will make it: an attribute no settings configure
    /// (a request override), or a segment no build has started on yet.
    RanksUnbuilt,
    /// Its fast columns cannot reproduce the stored-value order (several
    /// values per record, integers past float precision, objects, no
    /// complete `_id` column).
    RanksUnsupported,
    /// Its build failed (logged).
    RanksFailed,
    /// The memory budget refused its build (logged).
    RanksRefused,
}

impl Route {
    /// Every route, in code order: `Route::code` is the position plus one,
    /// so 0 means no ranked route was taken.
    pub(crate) const ALL: [Route; 16] = [
        Route::Fast,
        Route::Static,
        Route::Collector(CollectorReason::CountOnly),
        Route::Collector(CollectorReason::NoColumnCache),
        Route::Collector(CollectorReason::Geo),
        Route::Collector(CollectorReason::Strictness),
        Route::Collector(CollectorReason::TooManyWords),
        Route::Collector(CollectorReason::KeyTooWide),
        Route::Collector(CollectorReason::SearchableColumns),
        Route::Collector(CollectorReason::OptionalFilterColumns),
        Route::Collector(CollectorReason::IdColumn),
        Route::Collector(CollectorReason::RanksBuilding),
        Route::Collector(CollectorReason::RanksUnbuilt),
        Route::Collector(CollectorReason::RanksUnsupported),
        Route::Collector(CollectorReason::RanksFailed),
        Route::Collector(CollectorReason::RanksRefused),
    ];

    /// The metric label and report name: `fast`, `static`, or
    /// `collector:<reason>`.
    pub(crate) fn as_str(self) -> &'static str {
        use CollectorReason::*;
        match self {
            Self::Fast => "fast",
            Self::Static => "static",
            Self::Collector(CountOnly) => "collector:count_only",
            Self::Collector(NoColumnCache) => "collector:no_column_cache",
            Self::Collector(Geo) => "collector:geo",
            Self::Collector(Strictness) => "collector:strictness",
            Self::Collector(TooManyWords) => "collector:too_many_words",
            Self::Collector(KeyTooWide) => "collector:key_too_wide",
            Self::Collector(SearchableColumns) => "collector:searchable_columns",
            Self::Collector(OptionalFilterColumns) => "collector:optional_filter_columns",
            Self::Collector(IdColumn) => "collector:id_column",
            Self::Collector(RanksBuilding) => "collector:ranks_building",
            Self::Collector(RanksUnbuilt) => "collector:ranks_unbuilt",
            Self::Collector(RanksUnsupported) => "collector:ranks_unsupported",
            Self::Collector(RanksFailed) => "collector:ranks_failed",
            Self::Collector(RanksRefused) => "collector:ranks_refused",
        }
    }

    pub(crate) fn code(self) -> u8 {
        Self::ALL.iter().position(|route| *route == self).unwrap() as u8 + 1
    }

    pub(crate) fn from_code(code: u8) -> Option<Self> {
        Self::ALL.get((code as usize).checked_sub(1)?).copied()
    }
}

/// What the route depends on besides the plan.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RouteRequest {
    /// Offset plus limit after paging, caps and widening.
    pub(crate) window: usize,
    pub(crate) facets: bool,
    /// The final query matches every record (no filter, boost or exclusion).
    pub(crate) all_matches: bool,
    /// `distinct: 1` groups the matches: the static order's prefix holds
    /// records, not groups, and skips the group count's pass over every match.
    pub(crate) grouped: bool,
}

/// The route from the plan and the request, before any segment is opened.
/// `Fast` and `Static` still need `FastRankingComputer::prepare`, which can
/// send the search to the collector for a segment-time reason.
pub(crate) fn ranking_route(plan: &GlobalRankingPlan, request: RouteRequest) -> Route {
    use CollectorReason::*;
    let reason = if request.window == 0 {
        Some(CountOnly)
    } else if plan.column_cache.is_none() {
        Some(NoColumnCache)
    } else if plan.geo.is_some() && !plan.query_terms.is_empty() {
        Some(Geo)
    } else if plan.strictness != 100 {
        Some(Strictness)
    } else if plan.query_terms.len() > MAX_TERMS {
        Some(TooManyWords)
    } else {
        None
    };
    if let Some(reason) = reason {
        return Route::Collector(reason);
    }
    let (_, parts) = key_parts(plan);
    if parts.len() >= KEY_WIDTH {
        Route::Collector(KeyTooWide)
    } else if !request.facets
        && !request.grouped
        && request.all_matches
        && parts.iter().all(|part| part.is_static())
    {
        Route::Static
    } else {
        Route::Fast
    }
}
