pub mod algolia_filters;
#[cfg(feature = "decompound")]
pub mod decompound;
pub(crate) mod diagnostics;
pub mod executor;
pub mod filter;
pub mod fuzzy;
pub mod geo;
pub(crate) mod geo_acceleration;
pub mod highlighter;
#[cfg(test)]
pub mod numeric_cursor;
pub(crate) mod numeric_filter;
pub mod parser;
pub mod plurals;
pub mod splitting;
pub mod stopwords;
pub mod typo_terms;
#[cfg(test)]
mod typo_terms_tests;
pub(crate) mod variant_gate;

pub use executor::QueryExecutor;
pub use filter::FilterCompiler;
pub use parser::QueryParser;

#[cfg(test)]
mod variant_gate_tests;
