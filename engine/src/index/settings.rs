//! Stub summary for settings.rs.
use crate::query::plurals::IgnorePluralsValue;

use crate::query::stopwords::RemoveStopWordsValue;
use serde::{Deserialize, Serialize, Serializer};
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;

/// Default maximum result window exposed through search pagination.
pub const DEFAULT_PAGINATION_LIMIT: u32 = 1000;

/// Strip the `unordered(...)` wrapper from a searchable attribute if present.
/// Returns the inner attribute name (e.g., `"title"` from `"unordered(title)"`).
pub fn strip_unordered_prefix(attr: &str) -> &str {
    if let Some(inner) = attr.strip_prefix("unordered(") {
        if let Some(stripped) = inner.strip_suffix(")") {
            return stripped;
        }
    }
    attr
}

/// Expand one same-priority searchable-attribute group, retaining unordered flags.
/// Commas inside `unordered(...)` belong to that wrapper, while commas between
/// attributes group them at equal rank. Both query weighting and reranking use it.
pub(crate) fn searchable_attribute_group(attr: &str) -> Vec<(&str, bool)> {
    let mut groups = Vec::new();
    let (mut start, mut depth) = (0, 0_usize);
    for (offset, character) in attr.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                groups.push(&attr[start..offset]);
                start = offset + 1;
            }
            _ => {}
        }
    }
    groups.push(&attr[start..]);
    let mut members = Vec::new();
    for group in groups {
        let group = group.trim();
        let stripped = strip_unordered_prefix(group);
        members.extend(
            stripped
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(|name| (name, stripped != group)),
        );
    }
    if members.len() > 1 {
        // Algolia comma groups always ignore position inside each member.
        for (_, unordered) in &mut members {
            *unordered = true;
        }
    }
    members
}

/// One rank per configured entry; comma-group members share that rank and
/// duplicate names retain their first occurrence without consuming a new rank.
pub(crate) fn configured_searchable_attributes(attrs: &[String]) -> Vec<(&str, usize, bool)> {
    let mut seen = HashSet::new();
    let mut configured = Vec::new();
    let mut rank = 0;
    for attr in attrs {
        let mut added = false;
        for (name, unordered) in searchable_attribute_group(attr) {
            if seen.insert(name) {
                configured.push((name, rank, unordered));
                added = true;
            }
        }
        if added {
            rank += 1;
        }
    }
    configured
}

/// Resolve a stored leaf path to its first configured attribute (including a
/// dotted parent). Keep raw dictionary bytes out of the public settings syntax.
pub(crate) fn resolve_searchable_attribute(
    path: &str,
    configured: &[(&str, usize, bool)],
) -> Option<(usize, bool)> {
    let logical = path.replace('\u{1}', ".");
    configured
        .iter()
        .filter(|(name, _, _)| {
            logical == *name
                || logical
                    .strip_prefix(*name)
                    .is_some_and(|suffix| suffix.starts_with('.'))
        })
        .min_by_key(|(_, rank, _)| *rank)
        .map(|(_, rank, unordered)| (*rank, *unordered))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RankingCriterionToken {
    Typo,
    Geo,
    Words,
    Filters,
    Proximity,
    Attribute,
    Exact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomRankingDirection {
    Asc,
    Desc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCustomRankingToken {
    pub attribute: String,
    pub direction: CustomRankingDirection,
}

pub fn classify_ranking_criterion_token(token: &str) -> Option<RankingCriterionToken> {
    match token {
        "typo" => Some(RankingCriterionToken::Typo),
        "geo" => Some(RankingCriterionToken::Geo),
        "words" => Some(RankingCriterionToken::Words),
        "filters" => Some(RankingCriterionToken::Filters),
        "proximity" => Some(RankingCriterionToken::Proximity),
        "attribute" => Some(RankingCriterionToken::Attribute),
        "exact" => Some(RankingCriterionToken::Exact),
        _ => None,
    }
}

pub fn is_ranking_criterion_token(token: &str) -> bool {
    classify_ranking_criterion_token(token).is_some()
}

pub fn is_known_source_ranking_token(token: &str) -> bool {
    token == "custom"
        || is_ranking_criterion_token(token)
        || parse_custom_ranking_token(token).is_some()
}

pub fn parse_custom_ranking_token(token: &str) -> Option<ParsedCustomRankingToken> {
    if let Some(attribute) = token.strip_prefix("desc(") {
        return Some(ParsedCustomRankingToken {
            attribute: attribute.trim_end_matches(')').to_string(),
            direction: CustomRankingDirection::Desc,
        });
    }
    if let Some(attribute) = token.strip_prefix("asc(") {
        return Some(ParsedCustomRankingToken {
            attribute: attribute.trim_end_matches(')').to_string(),
            direction: CustomRankingDirection::Asc,
        });
    }
    None
}

fn default_hits_per_page() -> u32 {
    20
}

fn serialize_vec_as_null_if_empty<S>(vec: &Vec<String>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    if vec.is_empty() {
        serializer.serialize_none()
    } else {
        vec.serialize(serializer)
    }
}

fn deserialize_null_as_empty_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<Vec<String>>::deserialize(deserializer).map(|opt| opt.unwrap_or_default())
}

fn vec_is_empty(v: &[String]) -> bool {
    v.is_empty()
}

#[path = "settings_embedders.rs"]
mod embedders;
#[path = "settings_redaction.rs"]
mod redaction;

pub use embedders::{detect_embedder_changes, EmbedderChange};
pub use redaction::REDACTED_SECRET;

use redaction::{
    redact_embedder_secrets, redact_user_data_secrets, restore_embedder_secrets,
    restore_user_data_secrets,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub enum IndexMode {
    KeywordSearch,
    NeuralSearch,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SemanticSearchSettings {
    #[serde(rename = "eventSources", skip_serializing_if = "Option::is_none")]
    pub event_sources: Option<Vec<String>>,
}

/// Hold all index configuration settings including ranking, faceting, searchable attributes, typo tolerance, embedders, and mode. Serialized as camelCase JSON for Algolia API compatibility.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IndexSettings {
    #[serde(
        rename = "attributesForFaceting",
        serialize_with = "serialize_vec_as_null_if_empty",
        deserialize_with = "deserialize_null_as_empty_vec"
    )]
    pub attributes_for_faceting: Vec<String>,

    #[serde(rename = "searchableAttributes")]
    pub searchable_attributes: Option<Vec<String>>,

    #[serde(rename = "ranking")]
    pub ranking: Option<Vec<String>>,

    #[serde(rename = "customRanking")]
    pub custom_ranking: Option<Vec<String>>,

    #[serde(
        rename = "relevancyStrictness",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub relevancy_strictness: Option<u32>,

    #[serde(rename = "attributesToRetrieve")]
    pub attributes_to_retrieve: Option<Vec<String>>,

    #[serde(rename = "unretrievableAttributes")]
    pub unretrievable_attributes: Option<Vec<String>>,

    #[serde(rename = "attributesToHighlight")]
    pub attributes_to_highlight: Option<Vec<String>>,

    #[serde(rename = "attributesToSnippet")]
    pub attributes_to_snippet: Option<Vec<String>>,

    #[serde(rename = "highlightPreTag")]
    pub highlight_pre_tag: Option<String>,

    #[serde(rename = "highlightPostTag")]
    pub highlight_post_tag: Option<String>,

    #[serde(rename = "hitsPerPage", default = "default_hits_per_page")]
    pub hits_per_page: u32,

    #[serde(rename = "minWordSizefor1Typo")]
    pub min_word_size_for_1_typo: u32,

    #[serde(rename = "minWordSizefor2Typos")]
    pub min_word_size_for_2_typos: u32,

    #[serde(rename = "maxValuesPerFacet")]
    pub max_values_per_facet: u32,

    #[serde(rename = "paginationLimitedTo")]
    pub pagination_limited_to: u32,

    #[serde(rename = "exactOnSingleWordQuery")]
    pub exact_on_single_word_query: String,

    #[serde(rename = "queryType")]
    pub query_type: String,

    #[serde(rename = "removeWordsIfNoResults")]
    pub remove_words_if_no_results: String,

    #[serde(rename = "separatorsToIndex")]
    pub separators_to_index: String,

    #[serde(
        rename = "keepDiacriticsOnCharacters",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub keep_diacritics_on_characters: String,

    #[serde(
        rename = "customNormalization",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub custom_normalization: Option<HashMap<String, HashMap<String, String>>>,

    #[serde(
        rename = "camelCaseAttributes",
        default,
        skip_serializing_if = "vec_is_empty"
    )]
    pub camel_case_attributes: Vec<String>,

    #[serde(
        rename = "decompoundedAttributes",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub decompounded_attributes: Option<HashMap<String, Vec<String>>>,

    #[serde(
        rename = "alternativesAsExact",
        serialize_with = "serialize_vec_as_null_if_empty",
        deserialize_with = "deserialize_null_as_empty_vec"
    )]
    pub alternatives_as_exact: Vec<String>,

    #[serde(
        rename = "optionalWords",
        serialize_with = "serialize_vec_as_null_if_empty",
        deserialize_with = "deserialize_null_as_empty_vec"
    )]
    pub optional_words: Vec<String>,

    #[serde(
        rename = "numericAttributesForFiltering",
        alias = "numericAttributesToIndex"
    )]
    pub numeric_attributes_for_filtering: Option<Vec<String>>,

    #[serde(rename = "attributesToIndex", skip_serializing_if = "Option::is_none")]
    pub attributes_to_index: Option<Vec<String>>,

    pub version: u32,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub synonyms: Option<serde_json::Value>,

    #[serde(rename = "attributeForDistinct")]
    pub attribute_for_distinct: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub distinct: Option<DistinctValue>,

    #[serde(rename = "removeStopWords", default)]
    pub remove_stop_words: RemoveStopWordsValue,

    #[serde(rename = "queryLanguages", default)]
    pub query_languages: Vec<String>,

    #[serde(
        rename = "indexLanguages",
        default,
        skip_serializing_if = "vec_is_empty"
    )]
    pub index_languages: Vec<String>,

    #[serde(rename = "ignorePlurals", default)]
    pub ignore_plurals: IgnorePluralsValue,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedders: Option<HashMap<String, serde_json::Value>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<IndexMode>,

    #[serde(rename = "semanticSearch", skip_serializing_if = "Option::is_none")]
    pub semantic_search: Option<SemanticSearchSettings>,

    #[serde(
        rename = "enablePersonalization",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub enable_personalization: Option<bool>,

    #[serde(rename = "renderingContent", skip_serializing_if = "Option::is_none")]
    pub rendering_content: Option<serde_json::Value>,

    #[serde(rename = "userData", skip_serializing_if = "Option::is_none")]
    pub user_data: Option<serde_json::Value>,

    #[serde(rename = "enableRules", skip_serializing_if = "Option::is_none")]
    pub enable_rules: Option<bool>,

    // ── Stage 4: Missing structural settings parameters ──
    #[serde(
        rename = "advancedSyntaxFeatures",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub advanced_syntax_features: Option<Vec<String>>,

    #[serde(
        rename = "sortFacetValuesBy",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub sort_facet_values_by: Option<String>,

    #[serde(
        rename = "snippetEllipsisText",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub snippet_ellipsis_text: Option<String>,

    #[serde(
        rename = "restrictHighlightAndSnippetArrays",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub restrict_highlight_and_snippet_arrays: Option<bool>,

    #[serde(
        rename = "minProximity",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub min_proximity: Option<u32>,

    #[serde(
        rename = "disableExactOnAttributes",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub disable_exact_on_attributes: Option<Vec<String>>,

    #[serde(
        rename = "replaceSynonymsInHighlight",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub replace_synonyms_in_highlight: Option<bool>,

    #[serde(
        rename = "attributeCriteriaComputedByMinProximity",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub attribute_criteria_computed_by_min_proximity: Option<bool>,
    #[serde(
        rename = "enableReRanking",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub enable_re_ranking: Option<bool>,
    /// Turns click re-ranking on for this index (Algolia activates Dynamic
    /// Re-Ranking per index in its dashboard, not through settings). Off by
    /// default: insight events alone never change ranking or the route.
    #[serde(
        rename = "dynamicReRanking",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub dynamic_re_ranking: Option<bool>,
    #[serde(
        rename = "disableTypoToleranceOnWords",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub disable_typo_tolerance_on_words: Option<Vec<String>>,
    #[serde(
        rename = "disableTypoToleranceOnAttributes",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub disable_typo_tolerance_on_attributes: Option<Vec<String>>,

    /// No-op compatibility field: accepted and persisted but has no behavioral effect.
    #[serde(
        rename = "allowCompressionOfIntegerArray",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub allow_compression_of_integer_array: Option<bool>,

    // ── Replicas (§10) ──
    #[serde(rename = "replicas", default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<Vec<String>>,

    /// Internal HA view settings. The primary's logged settings are authoritative.
    #[doc(hidden)]
    #[serde(
        rename = "_flapjack_ha_replicas",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub ha_replica_settings: Option<std::collections::BTreeMap<String, IndexSettings>>,

    /// Read-only: set on replica indexes to point back to the primary.
    #[serde(rename = "primary", default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum DistinctValue {
    Bool(bool),
    Integer(u32),
}

impl Default for IndexSettings {
    /// Initialize settings with standard search-engine defaults: eight-criterion ranking, 20 hits per page, `prefixLast` query type, typo thresholds of 4/8, and all optional fields set to `None`.
    fn default() -> Self {
        IndexSettings {
            attributes_for_faceting: Vec::new(),
            searchable_attributes: None,
            ranking: Some(vec![
                "typo".to_string(),
                "geo".to_string(),
                "words".to_string(),
                "filters".to_string(),
                "proximity".to_string(),
                "attribute".to_string(),
                "exact".to_string(),
                "custom".to_string(),
            ]),
            custom_ranking: None,
            relevancy_strictness: None,
            attributes_to_retrieve: None,
            unretrievable_attributes: None,
            attributes_to_highlight: None,
            attributes_to_snippet: None,
            highlight_pre_tag: Some("<em>".to_string()),
            highlight_post_tag: Some("</em>".to_string()),
            hits_per_page: 20,
            min_word_size_for_1_typo: 4,
            min_word_size_for_2_typos: 8,
            max_values_per_facet: 100,
            pagination_limited_to: DEFAULT_PAGINATION_LIMIT,
            exact_on_single_word_query: "attribute".to_string(),
            query_type: "prefixLast".to_string(),
            remove_words_if_no_results: "none".to_string(),
            separators_to_index: "".to_string(),
            keep_diacritics_on_characters: "".to_string(),
            custom_normalization: None,
            camel_case_attributes: Vec::new(),
            decompounded_attributes: None,
            alternatives_as_exact: vec![
                "ignorePlurals".to_string(),
                "singleWordSynonym".to_string(),
            ],
            optional_words: Vec::new(),
            numeric_attributes_for_filtering: None,
            attributes_to_index: None,
            version: 1,
            synonyms: None,
            attribute_for_distinct: None,
            distinct: None,
            remove_stop_words: RemoveStopWordsValue::Disabled,
            query_languages: Vec::new(),
            index_languages: Vec::new(),
            ignore_plurals: IgnorePluralsValue::Disabled,
            embedders: None,
            mode: None,
            semantic_search: None,
            enable_personalization: None,
            rendering_content: None,
            user_data: None,
            enable_rules: None,
            advanced_syntax_features: None,
            sort_facet_values_by: None,
            snippet_ellipsis_text: None,
            restrict_highlight_and_snippet_arrays: None,
            min_proximity: None,
            disable_exact_on_attributes: None,
            disable_typo_tolerance_on_words: None,
            disable_typo_tolerance_on_attributes: None,
            replace_synonyms_in_highlight: None,
            attribute_criteria_computed_by_min_proximity: None,
            enable_re_ranking: None,
            dynamic_re_ranking: None,
            allow_compression_of_integer_array: None,
            replicas: None,
            ha_replica_settings: None,
            primary: None,
        }
    }
}

impl DistinctValue {
    pub fn as_count(&self) -> u32 {
        match self {
            DistinctValue::Bool(false) => 0,
            DistinctValue::Bool(true) => 1,
            DistinctValue::Integer(n) => *n,
        }
    }
}

impl IndexSettings {
    /// Extract single-character normalization mappings from the `"default"` script in `custom_normalization`, lowercasing both keys and replacement values.
    ///
    /// Multi-character keys and multi-codepoint lowercase expansions are silently skipped.
    ///
    /// # Arguments
    ///
    /// * `settings` - The index settings containing the optional `custom_normalization` map.
    ///
    /// # Returns
    ///
    /// A sorted `Vec<(char, String)>` of lowercase source characters to their normalized replacements.
    pub fn flatten_custom_normalization(settings: &IndexSettings) -> Vec<(char, String)> {
        let mut by_char: BTreeMap<char, String> = BTreeMap::new();

        if let Some(default_map) = settings
            .custom_normalization
            .as_ref()
            .and_then(|map| map.get("default"))
        {
            let mut entries: Vec<(&String, &String)> = default_map.iter().collect();
            entries.sort_by_key(|(left_key, _)| *left_key);

            for (char_key, replacement) in entries {
                let mut chars = char_key.chars();
                let c = match chars.next() {
                    Some(value) if chars.next().is_none() => value,
                    _ => continue,
                };
                let mut lowered = c.to_lowercase();
                let lower = match lowered.next() {
                    Some(value) if lowered.next().is_none() => value,
                    _ => continue,
                };
                let normalized_replacement = replacement
                    .chars()
                    .flat_map(|ch| ch.to_lowercase())
                    .collect::<String>();
                by_char.insert(lower, normalized_replacement);
            }
        }

        by_char.into_iter().collect()
    }

    /// TODO: Document IndexSettings.load.
    pub fn load<P: AsRef<Path>>(path: P) -> crate::error::Result<Self> {
        Self::from_reader(std::fs::File::open(path)?)
    }

    /// Parse and validate persisted settings through the same owner as disk load.
    pub fn from_reader(mut reader: impl std::io::Read) -> crate::error::Result<Self> {
        let mut content = String::new();
        reader.read_to_string(&mut content)?;
        let settings: IndexSettings = serde_json::from_str(&content)?;
        // Upgrade-path defense: a settings.json file written before the
        // OWASP audit introduced intake-side SSRF validation may carry an
        // embedder URL (e.g. http://127.0.0.1:11434/api/embeddings for
        // Ollama) that is unsafe under the new default-deny posture.
        // Constructor-time validation was removed as part of the Plan B
        // SoC split, so the trust boundary now lives at intake AND at
        // disk-load. The intake gate at `validate_embedders_inner` catches
        // new writes; this catches pre-existing on-disk state at hydration.
        //
        // The SSOT env-var opt-in (`FLAPJACK_AI_ALLOW_LOCAL_URLS`) is honored
        // via the composite `EmbedderConfig::validate()` that
        // `validate_embedders` invokes, so operators running a local model
        // server can opt back in symmetrically with the chat seam.
        //
        // Empty / `None` embedders are a no-op here, so the vast majority of
        // existing tenants and tests are unaffected.
        settings
            .validate_embedders()
            .map_err(crate::error::FlapjackError::Config)?;
        Ok(settings)
    }

    pub fn save<P: AsRef<Path>>(&self, path: P) -> crate::error::Result<()> {
        let content = serde_json::to_string_pretty(self)?;
        crate::index::atomic_write_file(path.as_ref(), content.as_bytes())?;
        Ok(())
    }

    /// Each `attributesForFaceting` entry read by the one modifier parser.
    pub fn facet_attributes(&self) -> impl Iterator<Item = FacetAttribute> + '_ {
        self.attributes_for_faceting
            .iter()
            .map(|entry| FacetAttribute::parse(entry))
    }

    /// Every declared facet name, modifiers stripped, filter-only ones included.
    pub fn facet_set(&self) -> HashSet<String> {
        self.facet_attributes().map(|attr| attr.name).collect()
    }

    /// Declared names `facets: ["*"]` returns: every entry but `filterOnly` ones.
    pub fn countable_facet_set(&self) -> HashSet<String> {
        self.facet_attributes()
            .filter(|attr| !attr.filter_only)
            .map(|attr| attr.name)
            .collect()
    }

    /// Whether `name` may be counted as a facet: a declared entry that is not
    /// `filterOnly` covers it.
    pub fn facet_countable(&self, name: &str) -> bool {
        self.facet_attributes()
            .any(|attr| !attr.filter_only && covers(&attr.name, name))
    }

    /// Whether facet-value search may run on `name`: a `searchable` entry that
    /// is not `filterOnly` covers it.
    pub fn facet_search_allowed(&self, name: &str) -> bool {
        self.facet_attributes()
            .any(|attr| attr.facet_searchable() && covers(&attr.name, name))
    }

    /// Top-level record attributes whose values are stored as facet paths: each
    /// configured facet name (modifiers stripped) and each of its dot-prefixes,
    /// because a record field `F` is faceted when a facet is `F` or starts with
    /// `F.`. `to_tantivy` decides what to store with this set, and the settings
    /// handler compares it to decide whether existing records need a rewrite.
    /// Modifiers and order do not change it.
    pub fn stored_facet_attributes(&self) -> HashSet<String> {
        let mut stored = HashSet::new();
        for facet in self.facet_set() {
            for (dot, _) in facet.match_indices('.') {
                stored.insert(facet[..dot].to_string());
            }
            stored.insert(facet);
        }
        stored
    }

    /// Whether changing from `previous` to these settings changes what existing
    /// records must have stored, so every live record has to be rewritten:
    /// a newly stored facet attribute, or any change to `indexLanguages` (the
    /// analyser depends on that list's order, because its first recognised
    /// language picks the stemmer). A facet modifier, a reorder or a removal
    /// rewrites nothing: paths left by a removed facet are never read.
    /// Camel-case splitting and decompounding are applied to the text a
    /// record stores (and to its one-word tags), and indexed separators,
    /// kept diacritics and custom normalization configure the tokenizer that
    /// indexes it, so adding, removing or changing any of them rewrites and
    /// restamps every record.
    pub fn requires_record_rewrite_from(&self, previous: &IndexSettings) -> bool {
        let camel_case = |settings: &IndexSettings| -> HashSet<String> {
            settings.camel_case_attributes.iter().cloned().collect()
        };
        let decompounded = |settings: &IndexSettings| {
            settings
                .decompounded_attributes
                .clone()
                .filter(|attributes| !attributes.is_empty())
        };
        // The tokenizer reads both lists as character sets; it lowercases
        // the kept diacritics (`normalize_for_search`), and separators are
        // never letters, so order, repeats and case change nothing.
        let separators = |settings: &IndexSettings| -> std::collections::BTreeSet<char> {
            settings.separators_to_index.chars().collect()
        };
        let kept_diacritics = |settings: &IndexSettings| -> std::collections::BTreeSet<char> {
            settings
                .keep_diacritics_on_characters
                .chars()
                .flat_map(char::to_lowercase)
                .collect()
        };
        self.index_languages != previous.index_languages
            || camel_case(self) != camel_case(previous)
            || decompounded(self) != decompounded(previous)
            || separators(self) != separators(previous)
            || kept_diacritics(self) != kept_diacritics(previous)
            || Self::flatten_custom_normalization(self)
                != Self::flatten_custom_normalization(previous)
            || !self
                .stored_facet_attributes()
                .is_subset(&previous.stored_facet_attributes())
    }

    /// Whether `name` may be used as a facet filter: it is declared in
    /// `attributesForFaceting` (modifiers stripped), or a declared name plus `.` is
    /// a prefix of it (Algolia: declaring a parent object covers every nested
    /// attribute below it), or it is `objectID` or `_tags`, which Algolia keeps
    /// "always available" for filtering.
    pub fn facet_covers(&self, name: &str) -> bool {
        ALWAYS_FILTERABLE.contains(&name)
            || self.facet_attributes().any(|attr| covers(&attr.name, name))
    }

    pub fn default_with_facets(facets: Vec<String>) -> Self {
        Self {
            attributes_for_faceting: facets,
            ..Self::default()
        }
    }

    pub fn should_retrieve(&self, field: &str) -> bool {
        self.should_retrieve_with_acl(field, false)
    }

    /// Determine whether a field should be included in retrieval results, respecting both `unretrievableAttributes` and `attributesToRetrieve`.
    ///
    /// # Arguments
    ///
    /// * `field` - The attribute name to check.
    /// * `can_see_unretrievable_attributes` - When `true`, bypass the unretrievable-attributes filter (admin ACL).
    ///
    /// # Returns
    ///
    /// `true` if the field should appear in the response.
    pub fn should_retrieve_with_acl(
        &self,
        field: &str,
        can_see_unretrievable_attributes: bool,
    ) -> bool {
        if !can_see_unretrievable_attributes {
            if let Some(unretrievable) = &self.unretrievable_attributes {
                if unretrievable.iter().any(|attr| attr == field) {
                    return false;
                }
            }
        }

        if let Some(retrievable) = &self.attributes_to_retrieve {
            if retrievable.iter().any(|attr| attr == "*") {
                return true;
            }
            return retrievable.iter().any(|attr| attr == field);
        }

        true
    }

    pub fn is_neural_search_active(&self) -> bool {
        matches!(self.mode, Some(IndexMode::NeuralSearch))
    }

    pub fn redacted_for_response(&self) -> Self {
        let mut clone = self.clone();
        clone.redact_response_secrets();
        clone.ha_replica_settings = None;
        clone
    }

    pub fn redacted_user_data(&self) -> Option<serde_json::Value> {
        let mut user_data = self.user_data.clone();
        redact_user_data_secrets(&mut user_data);
        user_data
    }

    pub fn restore_redacted_response_secrets(&mut self, previous: &Self) {
        restore_user_data_secrets(&mut self.user_data, previous.user_data.as_ref());
        restore_embedder_secrets(&mut self.embedders, previous.embedders.as_ref());
    }

    fn redact_response_secrets(&mut self) {
        redact_user_data_secrets(&mut self.user_data);
        redact_embedder_secrets(&mut self.embedders);
    }

    /// Validate embedder configurations. Returns Ok(()) if no embedders or if
    /// the vector-search feature is not enabled. With the feature, each config
    /// is parsed into EmbedderConfig and validated.
    pub fn validate_embedders(&self) -> Result<(), String> {
        let embedders = match &self.embedders {
            Some(map) if !map.is_empty() => map,
            _ => return Ok(()),
        };
        self.validate_embedders_inner(embedders)
    }

    /// Parse each embedder entry into `EmbedderConfig` and run its validation.
    ///
    /// Behind the `vector-search` feature flag; the non-feature build is a no-op.
    ///
    /// # Arguments
    ///
    /// * `embedders` - Map of embedder name to raw JSON configuration.
    ///
    /// # Returns
    ///
    /// `Err(String)` naming the offending embedder on parse or validation failure.
    #[cfg(feature = "vector-search")]
    fn validate_embedders_inner(
        &self,
        embedders: &HashMap<String, serde_json::Value>,
    ) -> Result<(), String> {
        use crate::vector::config::EmbedderConfig;
        for (name, value) in embedders {
            if value.is_null() {
                continue;
            }
            let config: EmbedderConfig = serde_json::from_value(value.clone())
                .map_err(|e| format!("embedder '{}': {}", name, e))?;
            config
                .validate()
                .map_err(|e| format!("embedder '{}': {}", name, e))?;
        }
        Ok(())
    }

    #[cfg(not(feature = "vector-search"))]
    fn validate_embedders_inner(
        &self,
        embedders: &HashMap<String, serde_json::Value>,
    ) -> Result<(), String> {
        let _ = embedders;
        Ok(())
    }
}

/// Attributes Algolia lets every index filter on without declaring them.
const ALWAYS_FILTERABLE: [&str; 2] = ["objectID", "_tags"];

/// One `attributesForFaceting` entry: its attribute name and its modifiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FacetAttribute {
    pub name: String,
    /// `filterOnly(x)`: filterable, never returned or counted as a facet.
    pub filter_only: bool,
    /// `searchable(x)`: facet-value search may use it, unless it is filter-only.
    pub searchable: bool,
    /// `afterDistinct(x)`: parsed and exposed only; nothing reads it yet.
    pub after_distinct: bool,
}

impl FacetAttribute {
    /// The one reader of facet modifiers. Strips `filterOnly(`, `searchable(`
    /// and `afterDistinct(` in any order and nesting, one `name(` and one `)`
    /// per wrapper, so `afterDistinct(searchable(brand))` is `brand`. A wrapper
    /// without its closing `)` keeps today's reading (`searchable(brand` is the
    /// searchable `brand`); any other text, unknown wrappers included, is the name.
    pub fn parse(entry: &str) -> Self {
        let mut attr = FacetAttribute {
            name: String::new(),
            filter_only: false,
            searchable: false,
            after_distinct: false,
        };
        let mut rest = entry;
        loop {
            let inner = if let Some(inner) = rest.strip_prefix("filterOnly(") {
                attr.filter_only = true;
                inner
            } else if let Some(inner) = rest.strip_prefix("searchable(") {
                attr.searchable = true;
                inner
            } else if let Some(inner) = rest.strip_prefix("afterDistinct(") {
                attr.after_distinct = true;
                inner
            } else {
                break;
            };
            rest = inner.strip_suffix(')').unwrap_or(inner);
        }
        attr.name = rest.to_string();
        attr
    }

    /// Facet-value search may use it: `searchable`, and filter-only wins.
    pub fn facet_searchable(&self) -> bool {
        self.searchable && !self.filter_only
    }
}

/// A declared facet name covers itself and every nested attribute below it.
fn covers(declared: &str, name: &str) -> bool {
    name.strip_prefix(declared)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;
