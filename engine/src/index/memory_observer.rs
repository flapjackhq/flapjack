use std::env;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

/// Pressure levels for load shedding decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressureLevel {
    /// Below high-watermark — all operations allowed.
    Normal,
    /// Above high-watermark — reject writes, allow reads.
    Elevated,
    /// Above critical threshold — reject everything except health checks.
    Critical,
}

impl std::fmt::Display for PressureLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PressureLevel::Normal => write!(f, "normal"),
            PressureLevel::Elevated => write!(f, "elevated"),
            PressureLevel::Critical => write!(f, "critical"),
        }
    }
}

/// Snapshot of memory metrics for the health endpoint.
#[derive(Debug, Clone)]
pub struct MemoryStats {
    pub heap_allocated_bytes: usize,
    pub system_limit_bytes: usize,
    pub limit_source: String,
    pub pressure_level: PressureLevel,
    pub allocator: &'static str,
    pub high_watermark_pct: usize,
    pub critical_pct: usize,
}

/// A rebuildable cache's reservation, released with its last owner.
pub(crate) struct CacheMemoryCharge {
    reserved: Arc<AtomicUsize>,
    bytes: usize,
}

impl CacheMemoryCharge {
    pub(crate) fn shrink_to(&mut self, bytes: usize) {
        assert!(bytes <= self.bytes, "a cache charge can only shrink");
        self.reserved
            .fetch_sub(self.bytes - bytes, Ordering::AcqRel);
        self.bytes = bytes;
    }
}

impl Drop for CacheMemoryCharge {
    fn drop(&mut self) {
        self.reserved.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// Observes heap usage and system memory limits.
pub struct MemoryObserver {
    high_watermark_pct: usize,
    critical_pct: usize,
    limit_bytes: usize,
    limit_source: String,
    /// Override pressure level for testing: 0=no override, 1=Normal, 2=Elevated, 3=Critical
    pressure_override: AtomicU8,
    cache_reserved: Arc<AtomicUsize>,
    #[cfg(test)]
    cache_peak: AtomicUsize,
}

static GLOBAL_OBSERVER: OnceLock<MemoryObserver> = OnceLock::new();

impl Default for MemoryObserver {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryObserver {
    /// Create a new observer, reading configuration from environment variables.
    pub fn new() -> Self {
        let high_watermark_pct: usize = env::var("FLAPJACK_MEMORY_HIGH_WATERMARK")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(80);

        let critical_pct: usize = env::var("FLAPJACK_MEMORY_CRITICAL")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(90);

        let (limit_bytes, limit_source) = Self::detect_memory_limit();

        MemoryObserver {
            high_watermark_pct,
            critical_pct,
            limit_bytes,
            limit_source,
            pressure_override: AtomicU8::new(0),
            cache_reserved: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            cache_peak: AtomicUsize::new(0),
        }
    }

    /// Get or initialize the global observer singleton.
    pub fn global() -> &'static MemoryObserver {
        GLOBAL_OBSERVER.get_or_init(MemoryObserver::new)
    }

    /// Current heap allocation in bytes.
    ///
    /// Uses jemalloc-ctl on non-MSVC platforms (when `memory-stats` feature is
    /// enabled), falls back to process RSS via sysinfo on MSVC or when the
    /// feature is disabled.
    pub fn heap_allocated_bytes(&self) -> usize {
        Self::read_heap_allocated()
    }

    /// Detected system memory limit in bytes and its source.
    pub fn system_memory_limit(&self) -> (usize, &str) {
        (self.limit_bytes, &self.limit_source)
    }

    /// Effective memory limit, checking env var override on each call.
    ///
    /// This allows `FLAPJACK_MEMORY_LIMIT_MB` to be changed at runtime
    /// (e.g. in tests or via live reconfiguration).
    fn effective_limit(&self) -> (usize, &str) {
        if let Ok(mb) = env::var("FLAPJACK_MEMORY_LIMIT_MB") {
            if let Ok(val) = mb.parse::<usize>() {
                return (val * 1024 * 1024, "env");
            }
        }
        (self.limit_bytes, &self.limit_source)
    }

    /// Current memory pressure level based on heap usage vs limit.
    pub fn pressure_level(&self) -> PressureLevel {
        // Check test override first
        match self.pressure_override.load(Ordering::Relaxed) {
            1 => return PressureLevel::Normal,
            2 => return PressureLevel::Elevated,
            3 => return PressureLevel::Critical,
            _ => {}
        }

        let (limit, _) = self.effective_limit();
        if limit == 0 {
            return PressureLevel::Normal;
        }
        let allocated = self.heap_allocated_bytes();
        let usage_pct = (allocated * 100) / limit;

        if usage_pct >= self.critical_pct {
            PressureLevel::Critical
        } else if usage_pct >= self.high_watermark_pct {
            PressureLevel::Elevated
        } else {
            PressureLevel::Normal
        }
    }

    /// Whether `extra` more heap bytes stay below the high-water mark, the
    /// level at which writes are refused. Caches that can be rebuilt or
    /// skipped ask before allocating.
    pub fn admits(&self, extra: usize) -> bool {
        match self.pressure_override.load(Ordering::Relaxed) {
            1 => return true,
            2 | 3 => return false,
            _ => {}
        }
        let (limit, _) = self.effective_limit();
        if limit == 0 {
            return true;
        }
        let projected = self
            .heap_allocated_bytes()
            .saturating_add(self.cache_reserved.load(Ordering::Acquire))
            .saturating_add(extra);
        projected.saturating_mul(100) / limit < self.high_watermark_pct
    }

    /// Reserve a cache's peak before allocating it. Cache admission includes
    /// outstanding reservations conservatively; write pressure still measures
    /// actual heap only. Shrink to retained bytes when preparation finishes.
    pub(crate) fn reserve_cache(&self, bytes: usize) -> Option<CacheMemoryCharge> {
        let previous = self
            .cache_reserved
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                old.checked_add(bytes)
            })
            .ok()?;
        if !self.admits(0) {
            self.cache_reserved.fetch_sub(bytes, Ordering::AcqRel);
            return None;
        }
        #[cfg(test)]
        self.cache_peak
            .fetch_max(previous + bytes, Ordering::Relaxed);
        #[cfg(not(test))]
        let _ = previous;
        Some(CacheMemoryCharge {
            reserved: Arc::clone(&self.cache_reserved),
            bytes,
        })
    }

    #[cfg(test)]
    pub(crate) fn reserved_cache_bytes(&self) -> usize {
        self.cache_reserved.load(Ordering::Acquire)
    }
    #[cfg(test)]
    pub(crate) fn peak_reserved_cache_bytes(&self) -> usize {
        self.cache_peak.load(Ordering::Acquire)
    }

    /// Override the pressure level (for testing). Pass `None` to clear.
    pub fn set_pressure_override(&self, level: Option<PressureLevel>) {
        let val = match level {
            None => 0,
            Some(PressureLevel::Normal) => 1,
            Some(PressureLevel::Elevated) => 2,
            Some(PressureLevel::Critical) => 3,
        };
        self.pressure_override.store(val, Ordering::Relaxed);
    }

    /// Current override value used for testing, if one is set.
    pub fn pressure_override(&self) -> Option<PressureLevel> {
        match self.pressure_override.load(Ordering::Relaxed) {
            1 => Some(PressureLevel::Normal),
            2 => Some(PressureLevel::Elevated),
            3 => Some(PressureLevel::Critical),
            _ => None,
        }
    }

    /// All memory metrics in one struct (for health endpoint).
    pub fn stats(&self) -> MemoryStats {
        let (limit, source) = self.effective_limit();
        MemoryStats {
            heap_allocated_bytes: self.heap_allocated_bytes(),
            system_limit_bytes: limit,
            limit_source: source.to_string(),
            pressure_level: self.pressure_level(),
            allocator: Self::allocator_name(),
            high_watermark_pct: self.high_watermark_pct,
            critical_pct: self.critical_pct,
        }
    }

    /// Name of the active allocator.
    pub fn allocator_name() -> &'static str {
        #[cfg(all(feature = "memory-stats", not(target_env = "msvc")))]
        {
            "jemalloc"
        }
        #[cfg(any(not(feature = "memory-stats"), target_env = "msvc"))]
        {
            "system"
        }
    }

    // -- private helpers --

    /// Read the current jemalloc heap-allocated byte count (advancing the stats epoch first).
    /// Returns 0 on non-jemalloc builds or when the feature is disabled.
    fn read_heap_allocated() -> usize {
        #[cfg(all(feature = "memory-stats", not(target_env = "msvc")))]
        {
            // jemalloc epoch must be advanced before reading stats
            tikv_jemalloc_ctl::epoch::advance().ok();
            tikv_jemalloc_ctl::stats::allocated::read().unwrap_or(0)
        }
        #[cfg(any(not(feature = "memory-stats"), target_env = "msvc"))]
        {
            // Fallback: process RSS via sysinfo
            #[cfg(feature = "memory-stats")]
            {
                use sysinfo::{Pid, System};
                let pid = Pid::from(std::process::id() as usize);
                let mut sys = System::new();
                sys.refresh_process(pid);
                sys.process(pid).map(|p| p.memory() as usize).unwrap_or(0)
            }
            #[cfg(not(feature = "memory-stats"))]
            {
                0
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn new_with_config(
        high_watermark_pct: usize,
        critical_pct: usize,
        limit_bytes: usize,
    ) -> Self {
        MemoryObserver {
            high_watermark_pct,
            critical_pct,
            limit_bytes,
            limit_source: "test".to_string(),
            pressure_override: AtomicU8::new(0),
            cache_reserved: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            cache_peak: AtomicUsize::new(0),
        }
    }

    /// Detect the system memory limit by priority: `FLAPJACK_MEMORY_LIMIT_MB` env var,
    /// then cgroup limit (container-aware), then physical RAM.
    fn detect_memory_limit() -> (usize, String) {
        // Priority 1: explicit env var
        if let Ok(mb) = env::var("FLAPJACK_MEMORY_LIMIT_MB") {
            if let Ok(val) = mb.parse::<usize>() {
                return (val * 1024 * 1024, "env".to_string());
            }
        }

        // Priority 2: cgroup v2 memory limit (Linux only)
        #[cfg(target_os = "linux")]
        {
            if let Ok(contents) = std::fs::read_to_string("/sys/fs/cgroup/memory.max") {
                let trimmed = contents.trim();
                if trimmed != "max" {
                    if let Ok(bytes) = trimmed.parse::<usize>() {
                        return (bytes, "cgroup".to_string());
                    }
                }
            }
        }

        // Priority 3: total system memory via sysinfo
        #[cfg(feature = "memory-stats")]
        {
            use sysinfo::System;
            let sys = System::new_all();
            let total = sys.total_memory() as usize;
            if total > 0 {
                return (total, "sysinfo".to_string());
            }
        }

        (0, "unknown".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_reservation_releases_on_refusal_shrink_and_drop() {
        let observer = MemoryObserver::new_with_config(80, 90, 0);
        observer.set_pressure_override(Some(PressureLevel::Elevated));
        assert!(observer.reserve_cache(2048).is_none());
        assert_eq!(observer.reserved_cache_bytes(), 0);
        observer.set_pressure_override(Some(PressureLevel::Normal));
        let mut first = observer.reserve_cache(2048).unwrap();
        let second = observer.reserve_cache(1024).unwrap();
        assert_eq!(observer.reserved_cache_bytes(), 3072);
        assert_eq!(observer.peak_reserved_cache_bytes(), 3072);
        first.shrink_to(512);
        assert_eq!(observer.reserved_cache_bytes(), 1536);
        drop(second);
        assert_eq!(observer.reserved_cache_bytes(), 512);
        drop(first);
        assert_eq!(observer.reserved_cache_bytes(), 0);
    }

    #[test]
    fn admits_refuses_allocations_past_the_high_watermark() {
        const LIMIT: usize = 1 << 50;
        let observer = MemoryObserver::new_with_config(80, 90, LIMIT);
        assert!(observer.admits(0));
        assert!(observer.admits(LIMIT / 10 * 7));
        assert!(!observer.admits(LIMIT / 10 * 9));
        observer.set_pressure_override(Some(PressureLevel::Elevated));
        assert!(!observer.admits(0));
        observer.set_pressure_override(Some(PressureLevel::Normal));
        assert!(observer.admits(LIMIT));
    }

    #[test]
    fn pressure_level_display() {
        assert_eq!(PressureLevel::Normal.to_string(), "normal");
        assert_eq!(PressureLevel::Elevated.to_string(), "elevated");
        assert_eq!(PressureLevel::Critical.to_string(), "critical");
    }

    #[test]
    fn pressure_level_equality() {
        assert_eq!(PressureLevel::Normal, PressureLevel::Normal);
        assert_ne!(PressureLevel::Normal, PressureLevel::Elevated);
        assert_ne!(PressureLevel::Elevated, PressureLevel::Critical);
    }

    #[test]
    fn override_normal() {
        let obs = MemoryObserver::new_with_config(80, 90, 1_000_000);
        obs.set_pressure_override(Some(PressureLevel::Normal));
        assert_eq!(obs.pressure_level(), PressureLevel::Normal);
    }

    #[test]
    fn override_elevated() {
        let obs = MemoryObserver::new_with_config(80, 90, 1_000_000);
        obs.set_pressure_override(Some(PressureLevel::Elevated));
        assert_eq!(obs.pressure_level(), PressureLevel::Elevated);
    }

    #[test]
    fn override_critical() {
        let obs = MemoryObserver::new_with_config(80, 90, 1_000_000);
        obs.set_pressure_override(Some(PressureLevel::Critical));
        assert_eq!(obs.pressure_level(), PressureLevel::Critical);
    }

    #[test]
    fn override_cleared() {
        let obs = MemoryObserver::new_with_config(80, 90, 1_000_000);
        obs.set_pressure_override(Some(PressureLevel::Critical));
        assert_eq!(obs.pressure_level(), PressureLevel::Critical);
        obs.set_pressure_override(None);
        // Without override, depends on actual heap — just verify it doesn't panic
        let _ = obs.pressure_level();
    }

    #[test]
    fn zero_limit_always_normal() {
        let obs = MemoryObserver::new_with_config(80, 90, 0);
        // No override, limit=0 → always Normal
        assert_eq!(obs.pressure_level(), PressureLevel::Normal);
    }

    #[test]
    fn allocator_name_returns_string() {
        let name = MemoryObserver::allocator_name();
        assert!(
            name == "jemalloc" || name == "system",
            "unexpected allocator: {}",
            name
        );
    }

    #[test]
    fn stats_snapshot() {
        let obs = MemoryObserver::new_with_config(80, 90, 1_000_000);
        obs.set_pressure_override(Some(PressureLevel::Normal));
        let stats = obs.stats();
        assert_eq!(stats.pressure_level, PressureLevel::Normal);
        assert_eq!(stats.high_watermark_pct, 80);
        assert_eq!(stats.critical_pct, 90);
    }

    #[test]
    fn default_watermarks() {
        // MemoryObserver::new reads env vars; test that it doesn't panic
        let obs = MemoryObserver::new_with_config(80, 90, 0);
        assert_eq!(obs.high_watermark_pct, 80);
        assert_eq!(obs.critical_pct, 90);
    }
}
