use crate::error::FlapjackError;
use once_cell::sync::Lazy;
use serde::Serialize;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const WRITE_BACKPRESSURE_PAUSE_FILE_NAME: &str = "write_backpressure_pause.json";
const BACKPRESSURE_WINDOW_SIZE: usize = 3;
const MAX_LIVE_SEGMENTS_WITH_MERGE_CREDIT: usize = 32;
type MergeReduction = std::sync::Arc<dyn Fn(&[tantivy::index::SegmentId]) -> usize + Send + Sync>;
const BACKPRESSURE_SAMPLE_INTERVAL: Duration = Duration::from_secs(30);

static BACKPRESSURE_STATE: Lazy<dashmap::DashMap<String, TenantBackpressureState>> =
    Lazy::new(dashmap::DashMap::new);

#[cfg(test)]
type PauseArtifactPublicationHook = std::sync::Arc<dyn Fn(&Path) + Send + Sync>;
#[cfg(test)]
static PAUSE_ARTIFACT_PUBLICATION_HOOK: Lazy<
    std::sync::Mutex<std::collections::HashMap<PathBuf, (u64, PauseArtifactPublicationHook)>>,
> = Lazy::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
#[cfg(test)]
static PAUSE_ARTIFACT_PUBLICATION_HOOK_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[derive(Clone)]
struct TenantBackpressureState {
    observations: VecDeque<ObservationSample>,
    pause: Option<PauseState>,
    last_sampled_at: Option<Instant>,
    merge_observer: Option<MergeReduction>,
}

impl TenantBackpressureState {
    fn new() -> Self {
        Self {
            observations: VecDeque::with_capacity(BACKPRESSURE_WINDOW_SIZE),
            pause: None,
            last_sampled_at: None,
            merge_observer: None,
        }
    }
}

#[derive(Clone)]
struct PauseState {
    reason: String,
    peak_effective_segment_count: Option<usize>,
    admission_rejected: bool,
    #[cfg(any(debug_assertions, test, feature = "test-support"))]
    clear_after_rejection: bool,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum BackpressureDecision {
    Admit,
    Pause,
    PauseIndeterminate,
}

impl BackpressureDecision {
    fn as_str(self) -> &'static str {
        match self {
            Self::Admit => "admit",
            Self::Pause => "pause",
            Self::PauseIndeterminate => "pause_indeterminate",
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum ObservationSample {
    Determinate {
        sampled_at_ms: u64,
        live_segment_count: usize,
        reader_segment_count: usize,
        effective_segment_count: usize,
        has_merge_candidate: bool,
        live_docs: u64,
        per_segment_doc_counts: std::collections::BTreeMap<String, u64>,
        managed_index_file_count: u64,
        index_bytes: u64,
        orphan_file_set_count: usize,
        orphan_file_set_ids: Vec<String>,
    },
    Indeterminate {
        sampled_at_ms: u64,
        error: String,
    },
}

impl ObservationSample {
    fn from_result(
        result: crate::error::Result<super::segment_observation::SegmentObservation>,
        pending_merge_reduction: usize,
    ) -> Self {
        match result {
            Ok(observation) => Self::Determinate {
                sampled_at_ms: current_time_ms(),
                live_segment_count: observation.live_segment_count,
                reader_segment_count: observation.reader_segment_count,
                effective_segment_count: if observation.live_segment_count
                    <= MAX_LIVE_SEGMENTS_WITH_MERGE_CREDIT
                {
                    observation
                        .live_segment_count
                        .saturating_sub(pending_merge_reduction)
                } else {
                    observation.live_segment_count
                },
                has_merge_candidate: observation.has_merge_candidate,
                live_docs: observation.live_docs,
                per_segment_doc_counts: observation.per_segment_doc_counts,
                managed_index_file_count: observation.managed_index_file_count,
                index_bytes: observation.index_bytes,
                orphan_file_set_count: observation.orphan_file_set_ids.len(),
                orphan_file_set_ids: observation.orphan_file_set_ids.into_iter().collect(),
            },
            Err(error) => Self::Indeterminate {
                sampled_at_ms: current_time_ms(),
                error: error.to_string(),
            },
        }
    }

    fn sampled_at_ms(&self) -> u64 {
        match self {
            Self::Determinate { sampled_at_ms, .. } | Self::Indeterminate { sampled_at_ms, .. } => {
                *sampled_at_ms
            }
        }
    }

    fn effective_segment_count(&self) -> Option<usize> {
        match self {
            Self::Determinate {
                effective_segment_count,
                ..
            } => Some(*effective_segment_count),
            Self::Indeterminate { .. } => None,
        }
    }

    fn orphan_file_set_count(&self) -> Option<usize> {
        match self {
            Self::Determinate {
                orphan_file_set_count,
                ..
            } => Some(*orphan_file_set_count),
            Self::Indeterminate { .. } => None,
        }
    }
}

#[derive(Serialize)]
struct BackpressurePauseArtifact<'a> {
    tenant_id: &'a str,
    decision: &'static str,
    reason: &'a str,
    selected_segment_band: [usize; 2],
    selected_segment_ceiling: usize,
    window_size: usize,
    improvement_verdict: &'static str,
    observations: Vec<ObservationSample>,
}

pub(crate) fn pause_artifact_path(base_path: &Path, tenant_id: &str) -> PathBuf {
    base_path
        .join(tenant_id)
        .join(WRITE_BACKPRESSURE_PAUSE_FILE_NAME)
}

pub(crate) fn ensure_bulk_admission_allowed(
    base_path: &Path,
    tenant_id: &str,
    index: &crate::index::Index,
) -> crate::error::Result<()> {
    let key = tenant_key(base_path, tenant_id);
    let Some(state) = BACKPRESSURE_STATE.get(&key) else {
        return Ok(());
    };
    if state.pause.is_none() {
        return Ok(());
    }
    #[cfg(any(debug_assertions, test, feature = "test-support"))]
    let should_resample = state
        .pause
        .as_ref()
        .is_some_and(|pause| !pause.clear_after_rejection);
    #[cfg(not(any(debug_assertions, test, feature = "test-support")))]
    let should_resample = true;
    drop(state);
    // A persisted pause can outlive the merge or idle inventory that caused it.
    // Inspect current files before even the first refusal, not after rejecting.
    if should_resample {
        #[cfg(any(test, feature = "test-support"))]
        let observation = take_forced_admission_resample(base_path, tenant_id)
            .unwrap_or_else(|| super::segment_observation::observe_segments(index));
        #[cfg(not(any(test, feature = "test-support")))]
        let observation = super::segment_observation::observe_segments(index);
        record_observation_result(base_path, tenant_id, observation)?;
    }
    let Some(mut state) = BACKPRESSURE_STATE.get_mut(&key) else {
        return Ok(());
    };
    let Some(pause) = &mut state.pause else {
        return Ok(());
    };
    let reason = pause.reason.clone();
    pause.admission_rejected = true;
    #[cfg(any(debug_assertions, test, feature = "test-support"))]
    if pause.clear_after_rejection {
        state.pause = None;
    }
    drop(state);
    Err(backpressure_error(tenant_id, &reason))
}

fn backpressure_error(tenant_id: &str, reason: &str) -> FlapjackError {
    FlapjackError::IndexPaused(format!("{tenant_id} write backpressure: {reason}"))
}

#[cfg(test)]
fn tenant_is_paused(base_path: &Path, tenant_id: &str) -> bool {
    BACKPRESSURE_STATE
        .get(&tenant_key(base_path, tenant_id))
        .is_some_and(|state| state.pause.is_some())
}

pub(crate) fn remove_tenant_state(base_path: &Path, tenant_id: &str) {
    BACKPRESSURE_STATE.remove(&tenant_key(base_path, tenant_id));
}

pub(super) fn sample_after_worker_event(
    ctx: &super::WriteQueueContext,
    writer: Option<&crate::index::ManagedIndexWriter>,
) {
    let observer = writer
        .map(|writer| std::sync::Arc::new(writer.merge_reduction_observer()) as MergeReduction);
    if !mark_sample_due(&ctx.base_path, &ctx.tenant_id, observer) {
        return;
    }
    let result = super::segment_observation::observe_segments(&ctx.index);
    let reduction = writer
        .zip(result.as_ref().ok())
        .map_or(0, |(writer, observation)| {
            observed_merge_reduction(observation, |ids| writer.pending_merge_reduction(ids))
        });
    if let Err(error) =
        record_worker_observation_result(&ctx.base_path, &ctx.tenant_id, result, reduction)
    {
        tracing::error!(
            "[WQ {}] failed to persist write-backpressure observation: {}",
            ctx.tenant_id,
            error
        );
    }
}

fn record_worker_observation_result(
    base_path: &Path,
    tenant_id: &str,
    result: crate::error::Result<super::segment_observation::SegmentObservation>,
    pending_merge_reduction: usize,
) -> crate::error::Result<()> {
    let sample = ObservationSample::from_result(result, pending_merge_reduction);
    let decision = update_state(base_path, tenant_id, sample);
    if let Some((decision, reason, improvement_verdict, observations)) = decision {
        persist_decision_artifact(
            base_path,
            tenant_id,
            decision,
            &reason,
            improvement_verdict,
            observations,
        )?;
    }
    Ok(())
}

fn observed_merge_reduction(
    observation: &super::segment_observation::SegmentObservation,
    read: impl Fn(&[tantivy::index::SegmentId]) -> usize,
) -> usize {
    // Filter retired inputs against this sample, including during a cascading merge.
    let ids: Vec<_> = observation
        .live_segment_ids
        .iter()
        .filter_map(|id| tantivy::index::SegmentId::from_uuid_string(id).ok())
        .collect();
    read(&ids)
}

fn mark_sample_due(base_path: &Path, tenant_id: &str, observer: Option<MergeReduction>) -> bool {
    let key = tenant_key(base_path, tenant_id);
    let now = Instant::now();
    let mut state = BACKPRESSURE_STATE
        .entry(key)
        .or_insert_with(TenantBackpressureState::new);
    // Refresh ownership even between the thirty-second samples. The observer
    // clones only the weak operation registry, never the writer or its operations.
    state.merge_observer = observer;
    if state
        .last_sampled_at
        .is_some_and(|sampled_at| now.duration_since(sampled_at) < BACKPRESSURE_SAMPLE_INTERVAL)
    {
        return false;
    }
    state.last_sampled_at = Some(now);
    true
}

fn record_observation_result(
    base_path: &Path,
    tenant_id: &str,
    result: crate::error::Result<super::segment_observation::SegmentObservation>,
) -> crate::error::Result<()> {
    let observer = BACKPRESSURE_STATE
        .get(&tenant_key(base_path, tenant_id))
        .and_then(|state| state.merge_observer.clone());
    let reduction = observer
        .zip(result.as_ref().ok())
        .map_or(0, |(read, observation)| {
            observed_merge_reduction(observation, |ids| read(ids))
        });
    record_worker_observation_result(base_path, tenant_id, result, reduction)
}

fn update_state(
    base_path: &Path,
    tenant_id: &str,
    sample: ObservationSample,
) -> Option<(
    BackpressureDecision,
    String,
    &'static str,
    Vec<ObservationSample>,
)> {
    let key = tenant_key(base_path, tenant_id);
    let mut state = BACKPRESSURE_STATE
        .entry(key)
        .or_insert_with(TenantBackpressureState::new);
    push_sample(&mut state.observations, sample);

    if matches!(
        state.observations.back(),
        Some(ObservationSample::Indeterminate { .. })
    ) {
        let reason = "segment observation is indeterminate".to_string();
        state.pause = Some(PauseState {
            reason: reason.clone(),
            peak_effective_segment_count: None,
            admission_rejected: state
                .pause
                .as_ref()
                .is_some_and(|pause| pause.admission_rejected),
            #[cfg(any(debug_assertions, test, feature = "test-support"))]
            clear_after_rejection: false,
        });
        return Some((
            BackpressureDecision::PauseIndeterminate,
            reason,
            "indeterminate",
            state.observations.iter().cloned().collect(),
        ));
    }

    // Committed inventory that has not changed across the whole window is not
    // a growing backlog. Its next commit may be what starts a pending merge.
    if stable_inventory(&state.observations) {
        state.pause = None;
        return Some((
            BackpressureDecision::Admit,
            "segment inventory is unchanged across the bounded window".to_string(),
            "unchanged_inventory",
            // Do not combine idle history with the next growing inventory.
            state.observations.drain(..).collect(),
        ));
    }

    // A completed merge can settle above the total ceiling. A stale pause
    // must not retain that settled index until another retry/sample interval.
    if matches!(
        state.observations.back(),
        Some(ObservationSample::Determinate {
            has_merge_candidate: false,
            ..
        })
    ) {
        state.pause = None;
        return Some((
            BackpressureDecision::Admit,
            "writer merge policy has no candidate".to_string(),
            "no_merge_candidate",
            state.observations.iter().cloned().collect(),
        ));
    }

    if state.pause.is_some() {
        if state
            .observations
            .back()
            .is_some_and(sample_is_at_or_below_selected_ceiling)
        {
            state.pause = None;
            return Some((
                BackpressureDecision::Admit,
                "segment count returned to or below the selected ceiling".to_string(),
                "at_or_below_ceiling",
                state.observations.iter().cloned().collect(),
            ));
        }
        if !state
            .pause
            .as_ref()
            .is_some_and(|pause| pause.admission_rejected)
        {
            return None;
        }
        if recover_paused_state_when_segment_growth_stops(&mut state) {
            return Some((
                BackpressureDecision::Admit,
                "segment count stopped growing at or below the paused-window peak".to_string(),
                "not_above_paused_peak",
                state.observations.iter().cloned().collect(),
            ));
        }
        return None;
    }

    if state
        .observations
        .back()
        .is_some_and(sample_is_at_or_below_selected_ceiling)
    {
        return Some((
            BackpressureDecision::Admit,
            "segment count returned to or below the selected ceiling".to_string(),
            "at_or_below_ceiling",
            state.observations.iter().cloned().collect(),
        ));
    }

    if state.observations.len() == BACKPRESSURE_WINDOW_SIZE
        && all_samples_above_selected_ceiling(&state.observations)
        && all_samples_have_merge_candidate(&state.observations)
    {
        // A log merge policy has several size tiers. New commits can
        // replenish segment count even while old segments are being merged.
        let improving = samples_are_strictly_improving(&state.observations)
            || state
                .observations
                .iter()
                .zip(state.observations.iter().skip(1))
                .any(|(previous, current)| sample_pair_has_completed_merge(previous, current));
        if !improving {
            let reason = "segment ceiling persisted without improvement across the bounded window"
                .to_string();
            state.pause = Some(PauseState {
                reason: reason.clone(),
                peak_effective_segment_count: observed_segment_peak(&state.observations),
                admission_rejected: false,
                #[cfg(any(debug_assertions, test, feature = "test-support"))]
                clear_after_rejection: false,
            });
            return Some((
                BackpressureDecision::Pause,
                reason,
                "not_improving",
                state.observations.iter().cloned().collect(),
            ));
        }
    }

    None
}

fn all_samples_have_merge_candidate(samples: &VecDeque<ObservationSample>) -> bool {
    samples.iter().all(|sample| {
        matches!(
            sample,
            ObservationSample::Determinate {
                has_merge_candidate: true,
                ..
            }
        )
    })
}

fn stable_inventory(samples: &VecDeque<ObservationSample>) -> bool {
    let Some(ObservationSample::Determinate {
        per_segment_doc_counts: first,
        ..
    }) = samples.front()
    else {
        return false;
    };
    let span = samples
        .back()
        .unwrap()
        .sampled_at_ms()
        .saturating_sub(samples.front().unwrap().sampled_at_ms());
    samples.len() == BACKPRESSURE_WINDOW_SIZE
        && span >= BACKPRESSURE_SAMPLE_INTERVAL.as_millis() as u64 * (BACKPRESSURE_WINDOW_SIZE as u64 - 1)
        && samples.iter().all(|sample| matches!(sample,
        ObservationSample::Determinate { per_segment_doc_counts, .. } if per_segment_doc_counts == first
    ))
}

fn recover_paused_state_when_segment_growth_stops(state: &mut TenantBackpressureState) -> bool {
    let mut determinate_segment_counts = state
        .observations
        .iter()
        .rev()
        .filter_map(ObservationSample::effective_segment_count);
    let Some(current) = determinate_segment_counts.next() else {
        return false;
    };
    let Some(previous) = determinate_segment_counts.next() else {
        return false;
    };
    let Some(pause) = state.pause.as_mut() else {
        return false;
    };
    let growth_stopped = current <= previous
        && pause
            .peak_effective_segment_count
            .is_some_and(|paused_peak| current <= paused_peak);
    if growth_stopped {
        state.pause = None;
    } else {
        pause.peak_effective_segment_count = Some(
            pause
                .peak_effective_segment_count
                .map_or(current, |paused_peak| paused_peak.max(current)),
        );
    }
    growth_stopped
}

fn observed_segment_peak(samples: &VecDeque<ObservationSample>) -> Option<usize> {
    samples
        .iter()
        .filter_map(ObservationSample::effective_segment_count)
        .max()
}

fn push_sample(samples: &mut VecDeque<ObservationSample>, sample: ObservationSample) {
    if samples.len() == BACKPRESSURE_WINDOW_SIZE {
        samples.pop_front();
    }
    samples.push_back(sample);
}

fn sample_is_at_or_below_selected_ceiling(sample: &ObservationSample) -> bool {
    let Some(live_segment_count) = sample.effective_segment_count() else {
        return false;
    };
    live_segment_count <= super::SELECTED_MERGE_POLICY_SETTLED_SEGMENT_BAND.1
}

fn all_samples_above_selected_ceiling(samples: &VecDeque<ObservationSample>) -> bool {
    let ceiling = super::SELECTED_MERGE_POLICY_SETTLED_SEGMENT_BAND.1;
    samples.iter().all(|sample| {
        sample
            .effective_segment_count()
            .is_some_and(|count| count > ceiling)
    })
}

fn samples_are_strictly_improving(samples: &VecDeque<ObservationSample>) -> bool {
    samples
        .iter()
        .zip(samples.iter().skip(1))
        .all(|(previous, current)| sample_pair_is_improving(previous, current))
}

fn sample_pair_has_completed_merge(
    previous: &ObservationSample,
    current: &ObservationSample,
) -> bool {
    let (
        ObservationSample::Determinate {
            live_docs: previous_docs,
            per_segment_doc_counts: previous,
            ..
        },
        ObservationSample::Determinate {
            live_docs: current_docs,
            per_segment_doc_counts: current,
            ..
        },
    ) = (previous, current)
    else {
        return false;
    };
    if current_docs < previous_docs {
        return false;
    }
    let retired_docs = previous
        .iter()
        .filter(|(id, _)| !current.contains_key(*id))
        .fold(0u64, |total, (_, docs)| total.saturating_add(*docs));
    let replacement_docs = current
        .iter()
        .filter(|(id, _)| !previous.contains_key(*id))
        .fold(0u64, |total, (_, docs)| total.saturating_add(*docs));
    // Existing committed segment IDs disappeared and replacement segments hold
    // at least their live documents. Pure accumulation and repeated snapshots
    // provide no such progress, and remain subject to the original pause rule.
    retired_docs > 0 && replacement_docs >= retired_docs
}

fn sample_pair_is_improving(previous: &ObservationSample, current: &ObservationSample) -> bool {
    let Some(previous_segments) = previous.effective_segment_count() else {
        return false;
    };
    let Some(current_segments) = current.effective_segment_count() else {
        return false;
    };
    let Some(previous_orphans) = previous.orphan_file_set_count() else {
        return false;
    };
    let Some(current_orphans) = current.orphan_file_set_count() else {
        return false;
    };

    current_segments < previous_segments && current_orphans <= previous_orphans
}

fn persist_decision_artifact(
    base_path: &Path,
    tenant_id: &str,
    decision: BackpressureDecision,
    reason: &str,
    improvement_verdict: &'static str,
    observations: Vec<ObservationSample>,
) -> crate::error::Result<()> {
    let path = pause_artifact_path(base_path, tenant_id);
    let artifact = BackpressurePauseArtifact {
        tenant_id,
        decision: decision.as_str(),
        reason,
        selected_segment_band: [
            super::SELECTED_MERGE_POLICY_SETTLED_SEGMENT_BAND.0,
            super::SELECTED_MERGE_POLICY_SETTLED_SEGMENT_BAND.1,
        ],
        selected_segment_ceiling: super::SELECTED_MERGE_POLICY_SETTLED_SEGMENT_BAND.1,
        window_size: BACKPRESSURE_WINDOW_SIZE,
        improvement_verdict,
        observations,
    };
    let payload = serde_json::to_vec_pretty(&artifact)?;
    // The artifact lives inside the index directory and never creates it: a
    // write resampled after a DELETE removed the directory must not bring it
    // back, so the missing directory is that write's missing-index error.
    match write_decision_artifact(&path, &payload) {
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && !base_path.join(tenant_id).is_dir() =>
        {
            Err(FlapjackError::TenantNotFound(tenant_id.to_string()))
        }
        result => Ok(result?),
    }
}

fn write_decision_artifact(path: &Path, payload: &[u8]) -> std::io::Result<()> {
    crate::index::utils::atomic_write_with_before_rename(path, payload, |_temp_path| {
        #[cfg(test)]
        run_pause_artifact_publication_hook(path, _temp_path);
    })
}

fn tenant_key(base_path: &Path, tenant_id: &str) -> String {
    base_path.join(tenant_id).to_string_lossy().into_owned()
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn segment_observation_for_test(
    live_segment_count: usize,
    index_bytes: u64,
    orphan_file_set_count: usize,
) -> super::segment_observation::SegmentObservation {
    let live_segment_ids = (0..live_segment_count)
        .map(|index| format!("{index:032x}"))
        .collect::<std::collections::BTreeSet<_>>();
    let per_segment_doc_counts = live_segment_ids
        .iter()
        .map(|segment_id| (segment_id.clone(), 100))
        .collect::<std::collections::BTreeMap<_, _>>();
    let orphan_file_set_ids = (0..orphan_file_set_count)
        .map(|index| format!("{:032x}", index + 10_000))
        .collect::<std::collections::BTreeSet<_>>();

    super::segment_observation::SegmentObservation {
        live_segment_count,
        reader_segment_count: live_segment_count,
        // These declared fixtures have 100-document segments under the
        // selected default policy. Overrides use real-writer controls.
        has_merge_candidate: live_segment_count >= super::SELECTED_MERGE_POLICY_MIN_NUM_SEGMENTS,
        live_segment_ids,
        live_docs: (live_segment_count as u64).saturating_mul(100),
        per_segment_doc_counts,
        managed_index_file_count: live_segment_count as u64,
        index_bytes,
        orphan_file_set_ids,
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) struct TestBackpressurePauseGuard {
    base_path: PathBuf,
    tenant_id: String,
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for TestBackpressurePauseGuard {
    fn drop(&mut self) {
        clear_for_test(&self.base_path, &self.tenant_id);
    }
}

/// Hold the production write-backpressure state using the same bounded,
/// non-improving observation rule as the live sampler.
///
/// Existing test state is cleared first so the synthetic observation window is
/// deterministic. Any setup error drops the guard and clears partial state.
///
/// HTTP integration tests cannot manufacture `SegmentObservation` because its
/// fields are intentionally crate-private. Keeping the fixture here makes the
/// backpressure owner the single source of truth for how a deterministic pause
/// is established and cleared.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn hold_non_improving_pause_for_test(
    base_path: &Path,
    tenant_id: &str,
) -> crate::error::Result<TestBackpressurePauseGuard> {
    clear_for_test(base_path, tenant_id);
    let pause_guard = TestBackpressurePauseGuard {
        base_path: base_path.to_path_buf(),
        tenant_id: tenant_id.to_string(),
    };
    let live_segment_count = super::SELECTED_MERGE_POLICY_SETTLED_SEGMENT_BAND.1 + 2;

    for offset in 0..BACKPRESSURE_WINDOW_SIZE {
        record_observation_result(
            base_path,
            tenant_id,
            Ok(segment_observation_for_test(
                live_segment_count + offset,
                40_000,
                0,
            )),
        )?;
    }
    force_admission_resample_for_test(
        base_path,
        tenant_id,
        Ok(segment_observation_for_test(
            live_segment_count + BACKPRESSURE_WINDOW_SIZE - 1,
            40_000,
            0,
        )),
    );

    let key = tenant_key(base_path, tenant_id);
    let Some(mut state) = BACKPRESSURE_STATE.get_mut(&key) else {
        return Err(FlapjackError::Tantivy(
            "test-support observations did not establish write backpressure".to_string(),
        ));
    };
    state.last_sampled_at = Some(Instant::now());
    let Some(pause) = &mut state.pause else {
        return Err(FlapjackError::Tantivy(
            "test-support observations did not establish write backpressure".to_string(),
        ));
    };
    #[cfg(any(debug_assertions, test, feature = "test-support"))]
    {
        pause.clear_after_rejection = false;
    }

    Ok(pause_guard)
}

#[cfg(any(debug_assertions, test, feature = "test-support"))]
pub fn force_backpressure_pause_for_test(
    base_path: &Path,
    tenant_id: &str,
) -> crate::error::Result<()> {
    record_observation_result(
        base_path,
        tenant_id,
        Err(FlapjackError::Io(
            "forced indeterminate segment observation".to_string(),
        )),
    )?;
    if let Some(mut state) = BACKPRESSURE_STATE.get_mut(&tenant_key(base_path, tenant_id)) {
        state.last_sampled_at = Some(Instant::now());
        if let Some(pause) = &mut state.pause {
            pause.clear_after_rejection = true;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn record_observation_result_for_test(
    base_path: &Path,
    tenant_id: &str,
    result: crate::error::Result<super::segment_observation::SegmentObservation>,
) -> crate::error::Result<()> {
    record_observation_result(base_path, tenant_id, result)?;
    if let Some(mut state) = BACKPRESSURE_STATE.get_mut(&tenant_key(base_path, tenant_id)) {
        state.last_sampled_at = Some(Instant::now());
    }
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
type AdmissionResample = crate::error::Result<super::segment_observation::SegmentObservation>;
#[cfg(any(test, feature = "test-support"))]
static FORCED_ADMISSION_RESAMPLES: Lazy<
    std::sync::Mutex<std::collections::HashMap<String, AdmissionResample>>,
> = Lazy::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Supply the declared fixture inventory at the next admission read. Ordinary
/// builds always inspect the actual index; no production observation is replaced.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn force_admission_resample_for_test(
    base_path: &Path,
    tenant_id: &str,
    observation: crate::error::Result<super::segment_observation::SegmentObservation>,
) {
    FORCED_ADMISSION_RESAMPLES
        .lock()
        .unwrap()
        .insert(tenant_key(base_path, tenant_id), observation);
}

#[cfg(test)]
pub(crate) fn force_indeterminate_resample_for_test(base_path: &Path, tenant_id: &str) {
    force_admission_resample_for_test(
        base_path,
        tenant_id,
        Err(FlapjackError::Io(
            "forced indeterminate admission resample".to_string(),
        )),
    );
}

#[cfg(any(test, feature = "test-support"))]
fn take_forced_admission_resample(
    base_path: &Path,
    tenant_id: &str,
) -> Option<crate::error::Result<super::segment_observation::SegmentObservation>> {
    FORCED_ADMISSION_RESAMPLES
        .lock()
        .unwrap()
        .remove(&tenant_key(base_path, tenant_id))
}

#[cfg(test)]
pub(crate) fn tenant_is_paused_for_test(base_path: &Path, tenant_id: &str) -> bool {
    tenant_is_paused(base_path, tenant_id)
}

#[cfg(test)]
pub(crate) struct PauseArtifactPublicationHookGuard {
    artifact_path: PathBuf,
    hook_id: u64,
}

#[cfg(test)]
impl Drop for PauseArtifactPublicationHookGuard {
    fn drop(&mut self) {
        let mut hooks = PAUSE_ARTIFACT_PUBLICATION_HOOK.lock().unwrap();
        if hooks
            .get(&self.artifact_path)
            .is_some_and(|(hook_id, _)| *hook_id == self.hook_id)
        {
            hooks.remove(&self.artifact_path);
        }
    }
}

#[cfg(test)]
pub(crate) fn set_pause_artifact_publication_hook_for_test(
    artifact_path: &Path,
    hook: PauseArtifactPublicationHook,
) -> PauseArtifactPublicationHookGuard {
    let hook_id =
        PAUSE_ARTIFACT_PUBLICATION_HOOK_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let artifact_path = artifact_path.to_path_buf();
    PAUSE_ARTIFACT_PUBLICATION_HOOK
        .lock()
        .unwrap()
        .insert(artifact_path.clone(), (hook_id, hook));
    PauseArtifactPublicationHookGuard {
        artifact_path,
        hook_id,
    }
}

#[cfg(test)]
fn run_pause_artifact_publication_hook(artifact_path: &Path, temp_path: &Path) {
    let hook = PAUSE_ARTIFACT_PUBLICATION_HOOK
        .lock()
        .unwrap()
        .get(artifact_path)
        .map(|(_, hook)| std::sync::Arc::clone(hook));
    if let Some(hook) = hook {
        hook(temp_path);
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn clear_for_test(base_path: &Path, tenant_id: &str) {
    remove_tenant_state(base_path, tenant_id);
    FORCED_ADMISSION_RESAMPLES
        .lock()
        .unwrap()
        .remove(&tenant_key(base_path, tenant_id));
    let _ = std::fs::remove_file(pause_artifact_path(base_path, tenant_id));
}

/// Advance a fixture by one real sampler interval without sleeping.
#[cfg(test)]
pub(crate) fn age_observations_for_test(base_path: &Path, tenant_id: &str) {
    if let Some(mut state) = BACKPRESSURE_STATE.get_mut(&tenant_key(base_path, tenant_id)) {
        for sample in &mut state.observations {
            let (ObservationSample::Determinate { sampled_at_ms, .. }
            | ObservationSample::Indeterminate { sampled_at_ms, .. }) = sample;
            *sampled_at_ms =
                sampled_at_ms.saturating_sub(BACKPRESSURE_SAMPLE_INTERVAL.as_millis() as u64);
        }
    }
}

/// Advance both clocks; the real worker still decides whether to sample.
#[cfg(test)]
pub(crate) fn elapse_worker_sampler_for_test(base: &Path, tenant: &str, elapsed: Duration) {
    if let Some(mut state) = BACKPRESSURE_STATE.get_mut(&tenant_key(base, tenant)) {
        state.last_sampled_at = state.last_sampled_at.and_then(|at| at.checked_sub(elapsed));
        for sample in &mut state.observations {
            let (ObservationSample::Determinate { sampled_at_ms, .. }
            | ObservationSample::Indeterminate { sampled_at_ms, .. }) = sample;
            *sampled_at_ms = sampled_at_ms.saturating_sub(elapsed.as_millis() as u64);
        }
    }
}

#[cfg(test)]
pub(crate) fn latest_worker_sample_for_test(base: &Path, tenant: &str) -> Option<(u64, u64)> {
    let state = BACKPRESSURE_STATE.get(&tenant_key(base, tenant))?;
    match state.observations.back()? {
        ObservationSample::Determinate {
            sampled_at_ms,
            live_docs,
            ..
        } => Some((*sampled_at_ms, *live_docs)),
        ObservationSample::Indeterminate { .. } => None,
    }
}

#[cfg(test)]
pub(crate) fn reset_observation_history_for_test(base: &Path, tenant: &str) {
    if let Some(mut state) = BACKPRESSURE_STATE.get_mut(&tenant_key(base, tenant)) {
        state.observations.clear();
        state.pause = None;
    }
}

#[cfg(test)]
mod effective_merge_tests {
    use super::*;

    fn record(root: &Path, tenant: &str, live: usize, reduction: usize) {
        std::fs::create_dir_all(root.join(tenant)).unwrap();
        age_observations_for_test(root, tenant);
        let inputs: Vec<_> = (0..reduction + usize::from(reduction > 0))
            .map(|id| tantivy::index::SegmentId::from_uuid_string(&format!("{id:032x}")).unwrap())
            .collect();
        BACKPRESSURE_STATE
            .entry(tenant_key(root, tenant))
            .or_insert_with(TenantBackpressureState::new)
            .merge_observer = (reduction > 0).then(|| {
            std::sync::Arc::new(move |live: &[tantivy::index::SegmentId]| {
                inputs
                    .iter()
                    .filter(|id| live.contains(id))
                    .count()
                    .saturating_sub(1)
            }) as MergeReduction
        });
        record_worker_observation_result(
            root,
            tenant,
            Ok(segment_observation_for_test(live, 40_000 + live as u64, 0)),
            reduction,
        )
        .unwrap();
    }

    #[test]
    fn thirty_five_second_shape_counts_pending_merge_output() {
        let root = tempfile::tempdir().unwrap();
        for live in [10, 11, 12] {
            record(root.path(), "slow", live, 7);
        }
        assert!(!tenant_is_paused(root.path(), "slow"));
    }

    #[test]
    fn forty_second_shape_counts_pending_merge_output() {
        let root = tempfile::tempdir().unwrap();
        for live in [11, 11, 12, 12, 13, 13, 14] {
            record(root.path(), "slow", live, 7);
            assert!(!tenant_is_paused(root.path(), "slow"));
        }
    }

    #[test]
    fn growing_backlog_without_pending_merge_still_pauses() {
        let root = tempfile::tempdir().unwrap();
        for live in [10, 11, 12] {
            record(root.path(), "growing", live, 0);
        }
        assert!(tenant_is_paused(root.path(), "growing"));
    }

    #[test]
    fn growing_backlog_beyond_pending_merge_reduction_still_pauses() {
        let root = tempfile::tempdir().unwrap();
        for live in [20, 21, 22] {
            record(root.path(), "growing", live, 7);
        }
        assert!(tenant_is_paused(root.path(), "growing"));
        let state = BACKPRESSURE_STATE
            .get(&tenant_key(root.path(), "growing"))
            .unwrap();
        assert_eq!(observed_segment_peak(&state.observations), Some(15));
    }

    #[test]
    fn completed_merge_keeps_effective_count_from_jumping() {
        let root = tempfile::tempdir().unwrap();
        for live in [20, 21] {
            record(root.path(), "complete", live, 7);
        }
        // Eight old inputs become one output, retaining all 2,100 documents.
        let mut completed = segment_observation_for_test(14, 40_014, 0);
        completed.per_segment_doc_counts = (8..21).map(|id| (format!("{id:032x}"), 100)).collect();
        completed
            .per_segment_doc_counts
            .insert(format!("{:032x}", 99), 800);
        completed.live_segment_ids = completed.per_segment_doc_counts.keys().cloned().collect();
        completed.live_docs = 2_100;
        age_observations_for_test(root.path(), "complete");
        record_worker_observation_result(root.path(), "complete", Ok(completed), 0).unwrap();
        let state = BACKPRESSURE_STATE
            .get(&tenant_key(root.path(), "complete"))
            .unwrap();
        assert_eq!(
            state
                .observations
                .iter()
                .filter_map(ObservationSample::effective_segment_count)
                .collect::<Vec<_>>(),
            [13, 14, 14]
        );
        assert!(!tenant_is_paused(root.path(), "complete"));
    }

    #[test]
    fn indeterminate_inventory_stays_closed_with_pending_merge() {
        let root = tempfile::tempdir().unwrap();
        record(root.path(), "unknown", 20, 7);
        record_worker_observation_result(
            root.path(),
            "unknown",
            Err(FlapjackError::Io("unreadable inventory".into())),
            7,
        )
        .unwrap();
        assert!(tenant_is_paused(root.path(), "unknown"));
    }
    fn sample(live: usize, reduction: usize) -> ObservationSample {
        ObservationSample::from_result(Ok(segment_observation_for_test(live, 40_000, 0)), reduction)
    }

    fn paused_index(root: &Path, tenant: &str) -> crate::index::Index {
        let index = crate::index::Index::create_in_dir(root.join(tenant)).unwrap();
        for live in [17, 18, 19] {
            record(root, tenant, live, 7);
        }
        assert!(tenant_is_paused(root, tenant));
        index
    }

    fn request_sample(
        root: &Path,
        tenant: &str,
        index: &crate::index::Index,
        live: usize,
    ) -> crate::error::Result<()> {
        force_admission_resample_for_test(
            root,
            tenant,
            Ok(segment_observation_for_test(live, 40_000, 0)),
        );
        ensure_bulk_admission_allowed(root, tenant, index)
    }

    #[test]
    fn unchanged_effective_request_sample_recovers_on_the_second_request() {
        let root = tempfile::tempdir().unwrap();
        let index = paused_index(root.path(), "retry");
        assert!(matches!(
            request_sample(root.path(), "retry", &index, 19),
            Err(FlapjackError::IndexPaused(_))
        ));
        assert!(request_sample(root.path(), "retry", &index, 19).is_ok());
    }

    #[test]
    fn admission_samples_do_not_raise_peak_and_release_growing_worker() {
        let root = tempfile::tempdir().unwrap();
        let index = paused_index(root.path(), "growth");
        assert!(request_sample(root.path(), "growth", &index, 19).is_err());
        assert!(request_sample(root.path(), "growth", &index, 20).is_err());
        record(root.path(), "growth", 22, 7);
        assert!(tenant_is_paused(root.path(), "growth"));
    }

    #[test]
    fn selected_ceiling_uses_effective_count_at_the_boundary() {
        assert!(sample_is_at_or_below_selected_ceiling(&sample(16, 7)));
        assert!(!sample_is_at_or_below_selected_ceiling(&sample(17, 7)));
    }

    #[test]
    fn above_ceiling_window_uses_effective_counts() {
        let below = [10, 11, 12]
            .map(|live| sample(live, 7))
            .into_iter()
            .collect();
        assert!(!all_samples_above_selected_ceiling(&below));
        let above = [17, 18, 19]
            .map(|live| sample(live, 7))
            .into_iter()
            .collect();
        assert!(all_samples_above_selected_ceiling(&above));
    }

    #[test]
    fn scheduled_reduction_improves_despite_rising_live_count() {
        let root = tempfile::tempdir().unwrap();
        for (live, reduction) in [(20, 7), (21, 9), (22, 11)] {
            record(root.path(), "improving", live, reduction);
        }
        assert!(!tenant_is_paused(root.path(), "improving"));
    }

    #[test]
    fn recovery_uses_effective_count_when_live_count_grows() {
        let root = tempfile::tempdir().unwrap();
        for live in [20, 21, 22] {
            record(root.path(), "recover", live, 7);
        }
        BACKPRESSURE_STATE
            .get_mut(&tenant_key(root.path(), "recover"))
            .unwrap()
            .pause
            .as_mut()
            .unwrap()
            .admission_rejected = true;
        record(root.path(), "recover", 23, 9);
        assert!(!tenant_is_paused(root.path(), "recover"));
    }

    #[test]
    fn merge_credit_stops_above_thirty_two_live_segments() {
        assert_eq!(sample(32, 28).effective_segment_count(), Some(4));
        assert_eq!(sample(33, 28).effective_segment_count(), Some(33));
        let root = tempfile::tempdir().unwrap();
        for live in [33, 34, 35] {
            record(root.path(), "hung", live, 28);
        }
        assert!(tenant_is_paused(root.path(), "hung"));
    }
}
