//! Stub summary for engine/src/analytics/config.rs.
use std::path::{Path, PathBuf};

pub const DEFAULT_ANALYTICS_RETENTION_DAYS: u32 = 90;
pub const PBV5_MIN_ANALYTICS_RETENTION_DAYS: u32 = 30;
pub const PBV5_MAX_ANALYTICS_FLUSH_INTERVAL_SECS: u64 = 10;
const SEARCHES_DIR_COMPONENT: &str = "searches";
const EVENTS_DIR_COMPONENT: &str = "events";
const ROLLUPS_DIR_COMPONENT: &str = "rollups";
const ROLLUP_MANIFEST_FILE: &str = "manifest.json";
const INDEX_DELETION_QUARANTINE_COMPONENT: &str = "_fj_index_deletion_quarantine";

/// Configuration for the analytics subsystem, loaded from environment variables.
#[derive(Debug, Clone)]
pub struct AnalyticsConfig {
    /// Whether analytics collection is enabled.
    pub enabled: bool,
    /// Base directory for analytics Parquet files.
    pub data_dir: PathBuf,
    /// How often to flush buffered events to disk (seconds).
    pub flush_interval_secs: u64,
    /// Flush when buffer reaches this many events.
    pub flush_size: usize,
    /// Delete Parquet files older than this many days.
    pub retention_days: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalyticsTargetArtifactPaths {
    pub data_dir: PathBuf,
    pub index_root: PathBuf,
    pub searches_dir: PathBuf,
    pub events_dir: PathBuf,
    pub rollups_dir: PathBuf,
    pub rollup_manifest_path: PathBuf,
}

impl AnalyticsConfig {
    /// TODO: Document AnalyticsConfig.path_component.
    fn path_component(value: &str) -> String {
        let safe_literal = !value.is_empty()
            && value != "."
            && value != ".."
            && !value.starts_with("_fj_")
            && value.bytes().all(
                |byte| matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'),
            );

        if safe_literal {
            return value.to_string();
        }

        // Encode unsafe path components instead of joining them directly. This
        // keeps user-controlled names from introducing absolute paths, `..`
        // segments, or platform separators under the analytics data directory.
        let mut encoded = String::from("_fj_");
        for byte in value.as_bytes() {
            use std::fmt::Write;
            write!(&mut encoded, "{byte:02x}").expect("writing to String cannot fail");
        }
        encoded
    }

    /// Recover the logical value from the reversible on-disk path encoding.
    pub(crate) fn value_from_path_component(component: &std::ffi::OsStr) -> Option<String> {
        let component = component.to_str()?;
        let Some(encoded) = component.strip_prefix("_fj_") else {
            return Some(component.to_string());
        };
        String::from_utf8(hex::decode(encoded).ok()?).ok()
    }

    /// Load config from environment variables with sensible defaults.
    pub fn from_env() -> Self {
        let base_data_dir =
            std::env::var("FLAPJACK_DATA_DIR").unwrap_or_else(|_| "./data".to_string());
        let analytics_dir = std::env::var("FLAPJACK_ANALYTICS_DIR")
            .unwrap_or_else(|_| format!("{}/analytics", base_data_dir));

        Self::with_data_dir(PathBuf::from(analytics_dir))
    }

    /// Build the default analytics configuration for an explicit engine data directory.
    pub fn for_data_dir(data_dir: &Path) -> Self {
        Self::with_data_dir(data_dir.join("analytics"))
    }

    /// TODO: Document AnalyticsConfig.with_data_dir.
    fn with_data_dir(data_dir: PathBuf) -> Self {
        Self {
            enabled: std::env::var("FLAPJACK_ANALYTICS_ENABLED")
                .map(|v| v != "false" && v != "0")
                .unwrap_or(true),
            data_dir,
            flush_interval_secs: std::env::var("FLAPJACK_ANALYTICS_FLUSH_INTERVAL")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(60),
            flush_size: std::env::var("FLAPJACK_ANALYTICS_FLUSH_SIZE")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(10_000),
            retention_days: std::env::var("FLAPJACK_ANALYTICS_RETENTION_DAYS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(DEFAULT_ANALYTICS_RETENTION_DAYS),
        }
    }

    /// Config with analytics disabled (for tests).
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            data_dir: PathBuf::from("/tmp/flapjack-analytics-disabled"),
            flush_interval_secs: 3600,
            flush_size: 100_000,
            retention_days: DEFAULT_ANALYTICS_RETENTION_DAYS,
        }
    }

    /// Path to search events for a given index.
    pub fn searches_dir(&self, index_name: &str) -> PathBuf {
        self.data_dir
            .join(Self::path_component(index_name))
            .join(SEARCHES_DIR_COMPONENT)
    }

    /// Path to insight events for a given index.
    pub fn events_dir(&self, index_name: &str) -> PathBuf {
        self.data_dir
            .join(Self::path_component(index_name))
            .join(EVENTS_DIR_COMPONENT)
    }

    /// Path to rollup Parquet files for a given index and tier.
    pub fn rollups_dir(&self, index_name: &str, tier: &str) -> PathBuf {
        self.data_dir
            .join(Self::path_component(index_name))
            .join(ROLLUPS_DIR_COMPONENT)
            .join(Self::path_component(tier))
    }

    /// Path to the rollup manifest JSON for a given index.
    pub fn rollup_manifest_path(&self, index_name: &str) -> PathBuf {
        self.data_dir
            .join(Self::path_component(index_name))
            .join(ROLLUPS_DIR_COMPONENT)
            .join(ROLLUP_MANIFEST_FILE)
    }

    pub fn target_artifact_paths(&self, index_name: &str) -> AnalyticsTargetArtifactPaths {
        Self::target_artifact_paths_in(&self.data_dir, index_name)
    }

    pub(crate) fn index_deletion_quarantine_path(&self, index_name: &str) -> PathBuf {
        self.data_dir
            .join(INDEX_DELETION_QUARANTINE_COMPONENT)
            .join(Self::path_component(index_name))
    }

    /// One folder per committed deletion, erased in the background. `_fj_`
    /// followed by non-hex never names an index's quarantine.
    pub(crate) fn retired_index_deletions_dir(&self) -> PathBuf {
        self.data_dir
            .join(INDEX_DELETION_QUARANTINE_COMPONENT)
            .join("_fj_retired")
    }

    pub(crate) fn target_artifact_paths_in(
        data_dir: &Path,
        index_name: &str,
    ) -> AnalyticsTargetArtifactPaths {
        let index_root = data_dir.join(Self::path_component(index_name));
        AnalyticsTargetArtifactPaths {
            data_dir: data_dir.to_path_buf(),
            searches_dir: index_root.join(SEARCHES_DIR_COMPONENT),
            events_dir: index_root.join(EVENTS_DIR_COMPONENT),
            rollups_dir: index_root.join(ROLLUPS_DIR_COMPONENT),
            rollup_manifest_path: index_root
                .join(ROLLUPS_DIR_COMPONENT)
                .join(ROLLUP_MANIFEST_FILE),
            index_root,
        }
    }
}

/// Validate the analytics part of the coordinator-owned `paid_beta_v5` profile.
///
/// The profile owner deliberately calls this pure seam instead of duplicating
/// analytics lifecycle rules in HTTP startup code.
pub fn validate_paid_beta_v5_analytics_config(
    enabled: bool,
    flush_interval_secs: u64,
    retention_days: u32,
) -> Result<(), String> {
    if !enabled {
        return Err("paid_beta_v5 requires analytics to be enabled".to_string());
    }
    if retention_days < PBV5_MIN_ANALYTICS_RETENTION_DAYS {
        return Err(format!(
            "paid_beta_v5 requires analytics retention of at least {PBV5_MIN_ANALYTICS_RETENTION_DAYS} days"
        ));
    }
    if !(1..=PBV5_MAX_ANALYTICS_FLUSH_INTERVAL_SECS).contains(&flush_interval_secs) {
        return Err(format!(
            "paid_beta_v5 requires an analytics flush interval from 1 through {PBV5_MAX_ANALYTICS_FLUSH_INTERVAL_SECS} seconds"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_config_not_enabled() {
        let cfg = AnalyticsConfig::disabled();
        assert!(!cfg.enabled);
    }

    #[test]
    fn disabled_config_has_sensible_defaults() {
        let cfg = AnalyticsConfig::disabled();
        assert_eq!(cfg.retention_days, DEFAULT_ANALYTICS_RETENTION_DAYS);
        assert_eq!(cfg.flush_interval_secs, 3600);
        assert_eq!(cfg.flush_size, 100_000);
    }

    #[test]
    fn canonical_retention_default_is_90() {
        assert_eq!(DEFAULT_ANALYTICS_RETENTION_DAYS, 90);
    }

    #[test]
    fn paid_beta_v5_analytics_config_requires_enabled_thirty_days_and_bounded_flush() {
        let mut config = AnalyticsConfig::disabled();
        assert!(validate_paid_beta_v5_analytics_config(
            config.enabled,
            config.flush_interval_secs,
            config.retention_days
        )
        .unwrap_err()
        .contains("enabled"));

        config.enabled = true;
        config.retention_days = PBV5_MIN_ANALYTICS_RETENTION_DAYS - 1;
        assert!(validate_paid_beta_v5_analytics_config(
            config.enabled,
            config.flush_interval_secs,
            config.retention_days
        )
        .unwrap_err()
        .contains("at least 30 days"));

        config.retention_days = PBV5_MIN_ANALYTICS_RETENTION_DAYS;
        assert!(validate_paid_beta_v5_analytics_config(
            config.enabled,
            config.flush_interval_secs,
            config.retention_days
        )
        .unwrap_err()
        .contains("from 1 through 10 seconds"));

        config.flush_interval_secs = 0;
        assert!(validate_paid_beta_v5_analytics_config(
            config.enabled,
            config.flush_interval_secs,
            config.retention_days
        )
        .unwrap_err()
        .contains("from 1 through 10 seconds"));

        config.flush_interval_secs = PBV5_MAX_ANALYTICS_FLUSH_INTERVAL_SECS;
        assert_eq!(
            validate_paid_beta_v5_analytics_config(
                config.enabled,
                config.flush_interval_secs,
                config.retention_days
            ),
            Ok(())
        );
        config.retention_days = DEFAULT_ANALYTICS_RETENTION_DAYS;
        assert_eq!(
            validate_paid_beta_v5_analytics_config(
                config.enabled,
                config.flush_interval_secs,
                config.retention_days
            ),
            Ok(())
        );
    }

    #[test]
    fn searches_dir_correct_path() {
        let cfg = AnalyticsConfig::disabled();
        let dir = cfg.searches_dir("my_index");
        assert!(dir.ends_with("my_index/searches"));
    }

    #[test]
    fn events_dir_correct_path() {
        let cfg = AnalyticsConfig::disabled();
        let dir = cfg.events_dir("my_index");
        assert!(dir.ends_with("my_index/events"));
    }

    #[test]
    fn searches_dir_different_indexes_differ() {
        let cfg = AnalyticsConfig::disabled();
        assert_ne!(cfg.searches_dir("idx_a"), cfg.searches_dir("idx_b"));
    }

    #[test]
    fn events_dir_different_indexes_differ() {
        let cfg = AnalyticsConfig::disabled();
        assert_ne!(cfg.events_dir("idx_a"), cfg.events_dir("idx_b"));
    }

    #[test]
    fn rollups_dir_correct_path() {
        let cfg = AnalyticsConfig::disabled();
        let dir = cfg.rollups_dir("my_index", "5min");
        assert!(dir.ends_with("my_index/rollups/5min"));
    }

    #[test]
    fn rollups_dir_different_tiers() {
        let cfg = AnalyticsConfig::disabled();
        assert_ne!(
            cfg.rollups_dir("idx", "5min"),
            cfg.rollups_dir("idx", "1hour")
        );
    }

    #[test]
    fn rollups_dir_different_indexes() {
        let cfg = AnalyticsConfig::disabled();
        assert_ne!(
            cfg.rollups_dir("idx_a", "1day"),
            cfg.rollups_dir("idx_b", "1day")
        );
    }

    #[test]
    fn rollup_manifest_path_correct_path() {
        let cfg = AnalyticsConfig::disabled();
        let path = cfg.rollup_manifest_path("products");
        assert!(path.ends_with("products/rollups/manifest.json"));
    }

    #[test]
    fn rollup_manifest_path_different_indexes() {
        let cfg = AnalyticsConfig::disabled();
        assert_ne!(
            cfg.rollup_manifest_path("idx_a"),
            cfg.rollup_manifest_path("idx_b")
        );
    }

    #[test]
    fn analytics_paths_encode_traversal_index_names() {
        let cfg = AnalyticsConfig::disabled();
        let path = cfg.rollup_manifest_path("../outside");

        assert_eq!(
            path,
            cfg.data_dir
                .join("_fj_2e2e2f6f757473696465")
                .join("rollups")
                .join("manifest.json")
        );
        assert!(path.starts_with(&cfg.data_dir));
    }

    #[test]
    fn analytics_path_components_round_trip_encoded_and_literal_values() {
        for value in ["tenant-a", "tenant-a café", "../outside", "_fj_reserved"] {
            let component = AnalyticsConfig::path_component(value);
            assert_eq!(
                AnalyticsConfig::value_from_path_component(component.as_ref()).as_deref(),
                Some(value)
            );
        }
        assert_eq!(
            AnalyticsConfig::value_from_path_component(std::ffi::OsStr::new("_fj_not-hex")),
            None
        );
    }

    #[test]
    fn analytics_paths_encode_absolute_tier_names() {
        let cfg = AnalyticsConfig::disabled();
        let path = cfg.rollups_dir("products", "/tmp/outside");

        assert_eq!(
            path,
            cfg.data_dir
                .join("products")
                .join("rollups")
                .join("_fj_2f746d702f6f757473696465")
        );
        assert!(path.starts_with(&cfg.data_dir));
    }
}
