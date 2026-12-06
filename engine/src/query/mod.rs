pub mod algolia_filters;
#[cfg(feature = "decompound")]
pub mod decompound;
pub mod executor;
pub mod filter;
pub mod fuzzy;
pub mod geo;
pub mod highlighter;
pub mod parser;
pub mod plurals;
pub mod splitting;
pub mod stopwords;
pub mod typo_terms;
#[cfg(test)]
mod typo_terms_tests;

pub use executor::QueryExecutor;
pub use filter::FilterCompiler;
pub use parser::QueryParser;
