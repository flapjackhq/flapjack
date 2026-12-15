//! Frozen internal crawler wire contract.
//!
//! PBV4 owns these DTOs and OpenAPI annotations without mounting the routes.
//! PBV5 mounts the same contract after durable run truth, bounded execution,
//! cancellation, and atomic publication have been composed together.

use std::fmt::{Display, Formatter};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use utoipa::ToSchema;
use uuid::{Uuid, Variant};

use crate::error_response::HandlerError;
use crate::handlers::AppState;
use flapjack::crawler::{
    CrawlerCancellation, CrawlerCanonicalField as RuntimeCanonicalField, CrawlerRuntime,
    CrawlerRuntimeErrorCode, CrawlerRuntimeLimits, CrawlerRuntimeOutcome, CrawlerRuntimeRequest,
    CrawlerSelectedField as RuntimeSelectedField, CrawlerTransformSpec,
    IndexCrawlerPublicationHandoff, MAX_CRAWLER_RUN_DURATION,
};
use flapjack::index::manager::publication::{
    ContentDigest, CrawlerRunAcknowledgeError, CrawlerRunCancelDispositionEvidence,
    CrawlerRunCountersEvidence, CrawlerRunErrorCodeEvidence, CrawlerRunExecutionClaim,
    CrawlerRunExecutionClaimDisposition, CrawlerRunStartDisposition, CrawlerRunStartError,
    CrawlerRunStore, CrawlerTerminalOutcome, PublicationTarget, PublicationTombstone,
};

pub const CRAWLER_WIRE_SCHEMA_VERSION: u8 = 1;

fn deserialize_schema_version<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: Deserializer<'de>,
{
    let version = u8::deserialize(deserializer)?;
    if version == CRAWLER_WIRE_SCHEMA_VERSION {
        Ok(version)
    } else {
        Err(serde::de::Error::custom(format!(
            "unsupported crawler wire schema_version {version}"
        )))
    }
}

/// Canonical crawler run identity. Every wire position uses this type so a
/// non-UUIDv7 identity cannot cross the handler boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct CrawlerRunId(Uuid);

impl utoipa::PartialSchema for CrawlerRunId {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        utoipa::openapi::ObjectBuilder::new()
            .schema_type(utoipa::openapi::schema::Type::String)
            .format(Some(utoipa::openapi::schema::SchemaFormat::KnownFormat(
                utoipa::openapi::schema::KnownFormat::Uuid,
            )))
            .pattern(Some(
                "^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-7[0-9a-fA-F]{3}-[89abAB][0-9a-fA-F]{3}-[0-9a-fA-F]{12}$",
            ))
            .description(Some("Caller-generated UUIDv7 crawler run identity"))
            .into()
    }
}

impl ToSchema for CrawlerRunId {}

impl CrawlerRunId {
    pub const REPLAY_WINDOW: Duration = Duration::from_secs(7 * 24 * 60 * 60);

    pub fn as_uuid(self) -> Uuid {
        self.0
    }

    /// Validate effect/replay admission against an injected clock. UUIDv7
    /// stores Unix epoch milliseconds in its most-significant 48 bits.
    pub fn validate_admission_at(self, now: SystemTime) -> Result<(), CrawlerRunIdAdmissionError> {
        let timestamp_ms = (self.0.as_u128() >> 80) as u64;
        let generated_at = UNIX_EPOCH + Duration::from_millis(timestamp_ms);
        let age = now
            .duration_since(generated_at)
            .map_err(|_| CrawlerRunIdAdmissionError::Future)?;
        if age > Self::REPLAY_WINDOW {
            return Err(CrawlerRunIdAdmissionError::Expired);
        }
        Ok(())
    }
}

impl TryFrom<Uuid> for CrawlerRunId {
    type Error = CrawlerRunIdParseError;

    fn try_from(run_id: Uuid) -> Result<Self, Self::Error> {
        if run_id.get_version_num() == 7 && run_id.get_variant() == Variant::RFC4122 {
            Ok(Self(run_id))
        } else {
            Err(CrawlerRunIdParseError)
        }
    }
}

impl From<CrawlerRunId> for Uuid {
    fn from(run_id: CrawlerRunId) -> Self {
        run_id.0
    }
}

impl Display for CrawlerRunId {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl<'de> Deserialize<'de> for CrawlerRunId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Uuid::deserialize(deserializer)?
            .try_into()
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrawlerRunIdParseError;

impl Display for CrawlerRunIdParseError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("crawler run_id must be a caller-generated RFC 9562 UUIDv7")
    }
}

impl std::error::Error for CrawlerRunIdParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrawlerRunIdAdmissionError {
    Future,
    Expired,
}

impl Display for CrawlerRunIdAdmissionError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Future => formatter.write_str("crawler run_id timestamp is in the future"),
            Self::Expired => formatter.write_str("crawler run_id is outside the replay window"),
        }
    }
}

impl std::error::Error for CrawlerRunIdAdmissionError {}

pub(crate) fn is_pbv4_crawler_path(path: &str) -> bool {
    if path == "/internal/crawler/runs" {
        return true;
    }
    let Some(suffix) = path.strip_prefix("/internal/crawler/runs/") else {
        return false;
    };
    let mut parts = suffix.split('/');
    let run_id = parts.next().filter(|part| !part.is_empty());
    let operation = parts.next();
    run_id.is_some()
        && parts.next().is_none()
        && matches!(operation, None | Some("cancel") | Some("ack"))
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CrawlerRunStartRequest {
    #[serde(deserialize_with = "deserialize_schema_version")]
    #[schema(minimum = 1, maximum = 1)]
    pub schema_version: u8,
    /// Caller-generated UUIDv7. Its embedded timestamp makes the seven-day
    /// replay admission window enforceable after acknowledged truth is pruned.
    pub run_id: CrawlerRunId,
    pub destination_index: String,
    pub start_url: String,
    pub limits: CrawlerRunLimits,
    pub transform: CrawlerTransform,
    pub max_run_duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CrawlerRunLimits {
    pub max_depth: u16,
    pub max_pages: u32,
    pub max_decoded_body_bytes: u64,
    pub max_record_bytes: u64,
    pub max_records: u32,
    pub max_concurrency: u16,
}

/// One selected canonical extraction field. Omission is the PBV4 drop
/// operation; changing `output` is its rename operation.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CrawlerSelectedField {
    pub source: CrawlerCanonicalField,
    pub output: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CrawlerCanonicalField {
    Url,
    Title,
    Metadata,
    Text,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CrawlerTransform {
    pub fields: Vec<CrawlerSelectedField>,
    pub object_id: CrawlerObjectIdDerivation,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CrawlerObjectIdDerivation {
    pub source: CrawlerCanonicalField,
    pub algorithm: CrawlerObjectIdAlgorithm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CrawlerObjectIdAlgorithm {
    Sha256,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CrawlerRunCounters {
    pub fetched: u32,
    pub discovered: u32,
    pub transformed: u32,
    pub published: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CrawlerPublicationFact {
    pub destination_index: String,
    pub task_id: i64,
    pub transaction_id: String,
    pub generation: String,
    pub digest: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CrawlerRunErrorCode {
    TargetRejected,
    DnsResolutionFailed,
    RedirectRejected,
    ContentTypeRejected,
    FetchTimeout,
    BodyLimitExceeded,
    CrawlLimitExceeded,
    TransformInvalid,
    TransformFailed,
    PublicationFailed,
    ReplacementHistoryUnavailable,
    ReplacementDestinationChanged,
    ReplacementDestinationCreated,
    ReplacementBaselineUnavailable,
    ReplacementCatchUpBusy,

    DeadlineExceeded,
    WorkerLost,
    InternalFailure,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum CrawlerRunOutcome {
    Running {
        #[serde(deserialize_with = "deserialize_schema_version")]
        #[schema(minimum = 1, maximum = 1)]
        schema_version: u8,
        run_id: CrawlerRunId,
        counters: CrawlerRunCounters,
    },
    Succeeded {
        #[serde(deserialize_with = "deserialize_schema_version")]
        #[schema(minimum = 1, maximum = 1)]
        schema_version: u8,
        run_id: CrawlerRunId,
        counters: CrawlerRunCounters,
        duration_ms: u64,
        publication: CrawlerPublicationFact,
    },
    Canceled {
        #[serde(deserialize_with = "deserialize_schema_version")]
        #[schema(minimum = 1, maximum = 1)]
        schema_version: u8,
        run_id: CrawlerRunId,
        counters: CrawlerRunCounters,
        duration_ms: u64,
    },
    Failed {
        #[serde(deserialize_with = "deserialize_schema_version")]
        #[schema(minimum = 1, maximum = 1)]
        schema_version: u8,
        run_id: CrawlerRunId,
        counters: CrawlerRunCounters,
        duration_ms: u64,
        error_code: CrawlerRunErrorCode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CrawlerCancelDisposition {
    CancelRequested,
    AlreadyRequested,
    AlreadyTerminal,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CrawlerRunCancelResponse {
    #[serde(deserialize_with = "deserialize_schema_version")]
    #[schema(minimum = 1, maximum = 1)]
    pub schema_version: u8,
    pub run_id: CrawlerRunId,
    pub disposition: CrawlerCancelDisposition,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CrawlerRunAckResponse {
    #[serde(deserialize_with = "deserialize_schema_version")]
    #[schema(minimum = 1, maximum = 1)]
    pub schema_version: u8,
    pub run_id: CrawlerRunId,
    pub acknowledged: bool,
}

fn runtime_unavailable() -> HandlerError {
    HandlerError::coded(
        StatusCode::SERVICE_UNAVAILABLE,
        "crawler_runtime_unavailable",
        "Crawler runtime is unavailable",
    )
}

fn invalid_request() -> HandlerError {
    HandlerError::coded(
        StatusCode::BAD_REQUEST,
        "crawler_request_invalid",
        "Invalid crawler request",
    )
}

fn run_not_found() -> HandlerError {
    HandlerError::coded(
        StatusCode::NOT_FOUND,
        "crawler_run_not_found",
        "Crawler run not found",
    )
}

fn store_for(state: &AppState) -> CrawlerRunStore {
    CrawlerRunStore::new(&state.manager.base_path)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .unwrap_or_default()
}

fn request_digest(request: &CrawlerRunStartRequest) -> Result<ContentDigest, HandlerError> {
    let canonical = serde_json::to_vec(request).map_err(|_| invalid_request())?;
    ContentDigest::new(format!("sha256:{}", hex::encode(Sha256::digest(canonical))))
        .map_err(|_| invalid_request())
}

fn runtime_field(field: CrawlerCanonicalField) -> RuntimeCanonicalField {
    match field {
        CrawlerCanonicalField::Url => RuntimeCanonicalField::Url,
        CrawlerCanonicalField::Title => RuntimeCanonicalField::Title,
        CrawlerCanonicalField::Metadata => RuntimeCanonicalField::Metadata,
        CrawlerCanonicalField::Text => RuntimeCanonicalField::Text,
    }
}

fn runtime_request(request: &CrawlerRunStartRequest) -> CrawlerRuntimeRequest {
    CrawlerRuntimeRequest {
        start_url: request.start_url.clone(),
        limits: CrawlerRuntimeLimits {
            max_depth: request.limits.max_depth,
            max_pages: request.limits.max_pages,
            max_decoded_body_bytes: request.limits.max_decoded_body_bytes,
            max_record_bytes: request.limits.max_record_bytes,
            max_records: request.limits.max_records,
            max_concurrency: request.limits.max_concurrency,
        },
        transform: CrawlerTransformSpec {
            fields: request
                .transform
                .fields
                .iter()
                .map(|field| RuntimeSelectedField {
                    source: runtime_field(field.source),
                    output: field.output.clone(),
                })
                .collect(),
            object_id_source: runtime_field(request.transform.object_id.source),
        },
        max_run_duration: Duration::from_millis(request.max_run_duration_ms),
    }
}

fn counters(evidence: CrawlerRunCountersEvidence) -> CrawlerRunCounters {
    CrawlerRunCounters {
        fetched: evidence.fetched,
        discovered: evidence.discovered,
        transformed: evidence.transformed,
        published: evidence.published,
    }
}

fn error_code(evidence: CrawlerRunErrorCodeEvidence) -> CrawlerRunErrorCode {
    match evidence {
        CrawlerRunErrorCodeEvidence::TargetRejected => CrawlerRunErrorCode::TargetRejected,
        CrawlerRunErrorCodeEvidence::DnsResolutionFailed => {
            CrawlerRunErrorCode::DnsResolutionFailed
        }
        CrawlerRunErrorCodeEvidence::RedirectRejected => CrawlerRunErrorCode::RedirectRejected,
        CrawlerRunErrorCodeEvidence::ContentTypeRejected => {
            CrawlerRunErrorCode::ContentTypeRejected
        }
        CrawlerRunErrorCodeEvidence::FetchTimeout => CrawlerRunErrorCode::FetchTimeout,
        CrawlerRunErrorCodeEvidence::BodyLimitExceeded => CrawlerRunErrorCode::BodyLimitExceeded,
        CrawlerRunErrorCodeEvidence::CrawlLimitExceeded => CrawlerRunErrorCode::CrawlLimitExceeded,
        CrawlerRunErrorCodeEvidence::TransformInvalid => CrawlerRunErrorCode::TransformInvalid,
        CrawlerRunErrorCodeEvidence::TransformFailed => CrawlerRunErrorCode::TransformFailed,
        CrawlerRunErrorCodeEvidence::PublicationFailed => CrawlerRunErrorCode::PublicationFailed,
        CrawlerRunErrorCodeEvidence::ReplacementHistoryUnavailable => {
            CrawlerRunErrorCode::ReplacementHistoryUnavailable
        }
        CrawlerRunErrorCodeEvidence::ReplacementDestinationChanged => {
            CrawlerRunErrorCode::ReplacementDestinationChanged
        }
        CrawlerRunErrorCodeEvidence::ReplacementDestinationCreated => {
            CrawlerRunErrorCode::ReplacementDestinationCreated
        }
        CrawlerRunErrorCodeEvidence::ReplacementBaselineUnavailable => {
            CrawlerRunErrorCode::ReplacementBaselineUnavailable
        }
        CrawlerRunErrorCodeEvidence::ReplacementCatchUpBusy => {
            CrawlerRunErrorCode::ReplacementCatchUpBusy
        }
        CrawlerRunErrorCodeEvidence::DeadlineExceeded => CrawlerRunErrorCode::DeadlineExceeded,
        CrawlerRunErrorCodeEvidence::WorkerLost => CrawlerRunErrorCode::WorkerLost,
        CrawlerRunErrorCodeEvidence::InternalFailure => CrawlerRunErrorCode::InternalFailure,
    }
}

fn durable_outcome(
    run_id: CrawlerRunId,
    tombstone: PublicationTombstone,
) -> Result<CrawlerRunOutcome, HandlerError> {
    let run = tombstone.crawler_run.ok_or_else(runtime_unavailable)?;
    if run.run_id != run_id.to_string() {
        return Err(runtime_unavailable());
    }
    let Some(terminal) = run.terminal else {
        return Ok(CrawlerRunOutcome::Running {
            schema_version: CRAWLER_WIRE_SCHEMA_VERSION,
            run_id,
            counters: CrawlerRunCounters::default(),
        });
    };
    let terminal_counters = counters(terminal.counters);
    match terminal.outcome {
        CrawlerTerminalOutcome::Succeeded => {
            let publication = terminal.publication.ok_or_else(runtime_unavailable)?;
            Ok(CrawlerRunOutcome::Succeeded {
                schema_version: CRAWLER_WIRE_SCHEMA_VERSION,
                run_id,
                counters: terminal_counters,
                duration_ms: terminal.duration_ms,
                publication: CrawlerPublicationFact {
                    destination_index: publication.destination_index,
                    task_id: publication.task_id,
                    transaction_id: publication.transaction_id.as_str().to_string(),
                    generation: publication.generation.as_str().to_string(),
                    digest: publication.digest.as_str().to_string(),
                },
            })
        }
        CrawlerTerminalOutcome::Canceled => Ok(CrawlerRunOutcome::Canceled {
            schema_version: CRAWLER_WIRE_SCHEMA_VERSION,
            run_id,
            counters: terminal_counters,
            duration_ms: terminal.duration_ms,
        }),
        CrawlerTerminalOutcome::Failed { error_code: code } => Ok(CrawlerRunOutcome::Failed {
            schema_version: CRAWLER_WIRE_SCHEMA_VERSION,
            run_id,
            counters: terminal_counters,
            duration_ms: terminal.duration_ms,
            error_code: error_code(code),
            message: match code {
                CrawlerRunErrorCodeEvidence::ReplacementHistoryUnavailable => {
                    Some(flapjack::FlapjackError::ReplacementHistoryUnavailable.to_string())
                }
                CrawlerRunErrorCodeEvidence::ReplacementDestinationChanged => {
                    Some(flapjack::FlapjackError::ReplacementDestinationChanged.to_string())
                }
                CrawlerRunErrorCodeEvidence::ReplacementDestinationCreated => {
                    Some(flapjack::FlapjackError::ReplacementDestinationCreated.to_string())
                }
                CrawlerRunErrorCodeEvidence::ReplacementBaselineUnavailable => {
                    Some(flapjack::FlapjackError::ReplacementBaselineUnavailable.to_string())
                }
                CrawlerRunErrorCodeEvidence::ReplacementCatchUpBusy => {
                    Some(flapjack::FlapjackError::ReplacementCatchUpBusy.to_string())
                }
                _ => None,
            },
        }),
    }
}

fn runtime_error_code(code: CrawlerRuntimeErrorCode) -> CrawlerRunErrorCodeEvidence {
    match code {
        CrawlerRuntimeErrorCode::TargetRejected => CrawlerRunErrorCodeEvidence::TargetRejected,
        CrawlerRuntimeErrorCode::DnsResolutionFailed => {
            CrawlerRunErrorCodeEvidence::DnsResolutionFailed
        }
        CrawlerRuntimeErrorCode::RedirectRejected => CrawlerRunErrorCodeEvidence::RedirectRejected,
        CrawlerRuntimeErrorCode::ContentTypeRejected => {
            CrawlerRunErrorCodeEvidence::ContentTypeRejected
        }
        CrawlerRuntimeErrorCode::FetchTimeout => CrawlerRunErrorCodeEvidence::FetchTimeout,
        CrawlerRuntimeErrorCode::BodyLimitExceeded => {
            CrawlerRunErrorCodeEvidence::BodyLimitExceeded
        }
        CrawlerRuntimeErrorCode::CrawlLimitExceeded => {
            CrawlerRunErrorCodeEvidence::CrawlLimitExceeded
        }
        CrawlerRuntimeErrorCode::TransformInvalid => CrawlerRunErrorCodeEvidence::TransformInvalid,
        CrawlerRuntimeErrorCode::TransformFailed => CrawlerRunErrorCodeEvidence::TransformFailed,
        CrawlerRuntimeErrorCode::PublicationFailed => {
            CrawlerRunErrorCodeEvidence::PublicationFailed
        }
        CrawlerRuntimeErrorCode::ReplacementHistoryUnavailable => {
            CrawlerRunErrorCodeEvidence::ReplacementHistoryUnavailable
        }
        CrawlerRuntimeErrorCode::ReplacementDestinationChanged => {
            CrawlerRunErrorCodeEvidence::ReplacementDestinationChanged
        }
        CrawlerRuntimeErrorCode::ReplacementDestinationCreated => {
            CrawlerRunErrorCodeEvidence::ReplacementDestinationCreated
        }
        CrawlerRuntimeErrorCode::ReplacementBaselineUnavailable => {
            CrawlerRunErrorCodeEvidence::ReplacementBaselineUnavailable
        }
        CrawlerRuntimeErrorCode::ReplacementCatchUpBusy => {
            CrawlerRunErrorCodeEvidence::ReplacementCatchUpBusy
        }
        CrawlerRuntimeErrorCode::DeadlineExceeded => CrawlerRunErrorCodeEvidence::DeadlineExceeded,
        CrawlerRuntimeErrorCode::InternalFailure => CrawlerRunErrorCodeEvidence::InternalFailure,
    }
}

fn runtime_counters(
    counters: flapjack::crawler::CrawlerRuntimeCounters,
) -> CrawlerRunCountersEvidence {
    CrawlerRunCountersEvidence {
        fetched: counters.fetched,
        discovered: counters.discovered,
        transformed: counters.transformed,
        published: 0,
    }
}

fn persist_runtime_terminal(
    store: &CrawlerRunStore,
    run_id: CrawlerRunId,
    started_at_unix_ms: u64,
    outcome: CrawlerRuntimeOutcome<()>,
) {
    let (terminal, counters) = match outcome {
        CrawlerRuntimeOutcome::Handoff { .. } => return,
        CrawlerRuntimeOutcome::Canceled { counters, .. } => {
            (CrawlerTerminalOutcome::Canceled, runtime_counters(counters))
        }
        CrawlerRuntimeOutcome::Failed { code, counters, .. } => (
            CrawlerTerminalOutcome::Failed {
                error_code: runtime_error_code(code),
            },
            runtime_counters(counters),
        ),
    };
    let duration_ms = now_unix_ms().saturating_sub(started_at_unix_ms);
    if store
        .finish_runtime_without_publication(
            &run_id.to_string(),
            terminal,
            counters,
            duration_ms,
            now_unix_ms(),
        )
        .is_err()
    {
        tracing::error!(run_id = %run_id, "crawler terminal persistence failed");
    }
}

fn terminalize_abandoned_cancellation(
    store: &CrawlerRunStore,
    run_id: CrawlerRunId,
) -> Result<(), HandlerError> {
    let claim = match store
        .claim_canceled_terminalization(&run_id.to_string())
        .map_err(|_| runtime_unavailable())?
    {
        CrawlerRunExecutionClaimDisposition::Acquired(claim) => claim,
        CrawlerRunExecutionClaimDisposition::AlreadyExecuting
        | CrawlerRunExecutionClaimDisposition::NotRunnable => return Ok(()),
    };
    let started_at_unix_ms = store
        .load(&run_id.to_string())
        .map_err(|_| runtime_unavailable())?
        .and_then(|tombstone| tombstone.crawler_run)
        .and_then(|run| run.started_at_unix_ms)
        .ok_or_else(runtime_unavailable)?;
    let terminal_at_unix_ms = now_unix_ms();
    store
        .finish_without_publication(
            &run_id.to_string(),
            CrawlerTerminalOutcome::Canceled,
            CrawlerRunCountersEvidence::default(),
            terminal_at_unix_ms.saturating_sub(started_at_unix_ms),
            terminal_at_unix_ms,
        )
        .map_err(|_| runtime_unavailable())?;
    drop(claim);
    Ok(())
}

fn terminalize_expired_execution(
    store: &CrawlerRunStore,
    run_id: CrawlerRunId,
) -> Result<(), HandlerError> {
    let terminal_at_unix_ms = now_unix_ms();
    let legacy_max_duration_ms =
        u64::try_from(MAX_CRAWLER_RUN_DURATION.as_millis()).unwrap_or(u64::MAX);
    store
        .terminalize_expired_if_unowned(
            &run_id.to_string(),
            terminal_at_unix_ms,
            legacy_max_duration_ms,
        )
        .map_err(|_| runtime_unavailable())?;
    Ok(())
}

fn reconcile_unowned_run(
    store: &CrawlerRunStore,
    run_id: CrawlerRunId,
    retained: PublicationTombstone,
) -> Result<PublicationTombstone, HandlerError> {
    if retained
        .crawler_run
        .as_ref()
        .is_some_and(|run| run.cancel_requested_at_unix_ms.is_some() && run.terminal.is_none())
    {
        terminalize_abandoned_cancellation(store, run_id)?;
    }
    terminalize_expired_execution(store, run_id)?;
    store
        .load(&run_id.to_string())
        .map_err(|_| runtime_unavailable())?
        .ok_or_else(run_not_found)
}

struct CrawlerExecutionInputs {
    digest: ContentDigest,
    request: CrawlerRunStartRequest,
    runtime_request: CrawlerRuntimeRequest,
    started_at_unix_ms: u64,
}

fn spawn_execution(
    state: Arc<AppState>,
    mutation_permit: crate::pause_registry::MutationPermit,
    store: CrawlerRunStore,
    claim: CrawlerRunExecutionClaim,
    inputs: CrawlerExecutionInputs,
) {
    tokio::spawn(async move {
        let CrawlerExecutionInputs {
            digest,
            request,
            runtime_request,
            started_at_unix_ms,
        } = inputs;
        let _mutation_permit = mutation_permit;
        let _claim = claim;
        let run_id = request.run_id;
        if runtime_request.max_run_duration.is_zero() {
            persist_runtime_terminal(
                &store,
                run_id,
                started_at_unix_ms,
                CrawlerRuntimeOutcome::Failed {
                    code: CrawlerRuntimeErrorCode::DeadlineExceeded,
                    counters: Default::default(),
                    duration: Duration::ZERO,
                },
            );
            return;
        }
        let handoff = match IndexCrawlerPublicationHandoff::new(
            Arc::clone(&state.manager),
            store.clone(),
            request.destination_index,
            run_id.to_string(),
            digest,
            started_at_unix_ms,
        )
        .await
        {
            Ok(handoff) => handoff,
            Err(error) => {
                persist_runtime_terminal(
                    &store,
                    run_id,
                    started_at_unix_ms,
                    CrawlerRuntimeOutcome::Failed {
                        code: CrawlerRuntimeErrorCode::from_publication_error(
                            &error,
                            CrawlerRuntimeErrorCode::InternalFailure,
                        ),
                        counters: Default::default(),
                        duration: Duration::ZERO,
                    },
                );
                return;
            }
        };
        let cancellation_store = store.clone();
        let cancellation_run_id = run_id.to_string();
        let cancellation = CrawlerCancellation::with_durable_probe(move || {
            cancellation_store
                .cancellation_requested(&cancellation_run_id)
                .unwrap_or(true)
        });
        let outcome = CrawlerRuntime::default()
            .execute(runtime_request, cancellation, &handoff)
            .await;
        persist_runtime_terminal(&store, run_id, started_at_unix_ms, outcome);
    });
}

#[utoipa::path(
    post,
    path = "/internal/crawler/runs",
    tag = "internal-crawler",
    request_body = CrawlerRunStartRequest,
    responses(
        (status = 200, description = "Current durable run state or terminal outcome", body = CrawlerRunOutcome),
        (status = 400, description = "Invalid or out-of-policy request"),
        (status = 404, description = "Missing or invalid application ID and missing, invalid, or non-admin API keys are concealed as not found"),
        (status = 409, description = "run_id replay disagrees with retained truth"),
        (status = 429, description = "Unacknowledged durable run capacity is exhausted"),
        (status = 503, description = "Crawler runtime is not enabled")
    ),
    security(("application_id" = [], "api_key" = []))
)]
pub async fn start_crawler_run(
    State(state): State<Arc<AppState>>,
    Extension(mutation_permit): Extension<crate::pause_registry::MutationPermit>,
    Json(request): Json<CrawlerRunStartRequest>,
) -> Result<Json<CrawlerRunOutcome>, HandlerError> {
    let run_id_is_admissible = request
        .run_id
        .validate_admission_at(SystemTime::now())
        .is_ok();
    let destination_is_admissible =
        PublicationTarget::new(request.destination_index.clone()).is_ok();
    let mut runtime_request = runtime_request(&request);
    let runtime_is_admissible = runtime_request.validate_for_start().is_ok();
    let allow_new = run_id_is_admissible && destination_is_admissible && runtime_is_admissible;
    let digest = request_digest(&request)?;
    let run_id = request.run_id;
    let admitted_at_unix_ms = now_unix_ms();
    let deadline_at_unix_ms = admitted_at_unix_ms.saturating_add(request.max_run_duration_ms);
    let store = store_for(&state);
    let disposition = store
        .start_classified_with_deadline_admission(
            &run_id.to_string(),
            digest.clone(),
            admitted_at_unix_ms,
            Some(deadline_at_unix_ms),
            allow_new,
        )
        .map_err(|error| match error {
            CrawlerRunStartError::AdmissionRejected => invalid_request(),
            CrawlerRunStartError::Conflict => HandlerError::coded(
                StatusCode::CONFLICT,
                "crawler_run_conflict",
                "Crawler run conflicts with retained truth",
            ),
            CrawlerRunStartError::Capacity => HandlerError::coded(
                StatusCode::TOO_MANY_REQUESTS,
                "crawler_run_capacity_exhausted",
                "Crawler run capacity is exhausted",
            ),
            CrawlerRunStartError::Internal(_) => runtime_unavailable(),
        })?;
    let (retained, replayed) = match disposition {
        CrawlerRunStartDisposition::Started(retained)
        | CrawlerRunStartDisposition::Canceled(retained) => (retained, false),
        CrawlerRunStartDisposition::Replay(retained) => (retained, true),
    };
    let retained = if replayed
        && retained
            .crawler_run
            .as_ref()
            .is_some_and(|run| run.terminal.is_none())
    {
        reconcile_unowned_run(&store, run_id, retained)?
    } else {
        retained
    };
    if retained
        .crawler_run
        .as_ref()
        .is_some_and(|run| run.terminal.is_none() && run.cancel_requested_at_unix_ms.is_none())
    {
        let durable_started_at_unix_ms = retained
            .crawler_run
            .as_ref()
            .and_then(|run| run.started_at_unix_ms)
            .ok_or_else(runtime_unavailable)?;
        runtime_request.apply_elapsed_budget(durable_started_at_unix_ms, now_unix_ms());
        match store
            .claim_execution(&run_id.to_string())
            .map_err(|_| runtime_unavailable())?
        {
            CrawlerRunExecutionClaimDisposition::Acquired(claim) => spawn_execution(
                state,
                mutation_permit,
                store,
                claim,
                CrawlerExecutionInputs {
                    digest,
                    request,
                    runtime_request,
                    started_at_unix_ms: durable_started_at_unix_ms,
                },
            ),
            CrawlerRunExecutionClaimDisposition::AlreadyExecuting
            | CrawlerRunExecutionClaimDisposition::NotRunnable => {}
        }
    }
    Ok(Json(durable_outcome(run_id, retained)?))
}

#[utoipa::path(
    post,
    path = "/internal/crawler/runs/{run_id}/cancel",
    tag = "internal-crawler",
    params(("run_id" = CrawlerRunId, Path, description = "Durable UUIDv7 crawler run identity")),
    responses(
        (status = 202, description = "Durable cancellation disposition", body = CrawlerRunCancelResponse),
        (status = 400, description = "Invalid run_id"),
        (status = 404, description = "Authentication failures are concealed as not found"),
        (status = 503, description = "Crawler runtime is not enabled")
    ),
    security(("application_id" = [], "api_key" = []))
)]
pub async fn cancel_crawler_run(
    State(state): State<Arc<AppState>>,
    Path(run_id): Path<CrawlerRunId>,
) -> Result<(StatusCode, Json<CrawlerRunCancelResponse>), HandlerError> {
    let store = store_for(&state);
    if store
        .load(&run_id.to_string())
        .map_err(|_| runtime_unavailable())?
        .is_none()
    {
        run_id
            .validate_admission_at(SystemTime::now())
            .map_err(|_| invalid_request())?;
    }
    let disposition = store
        .request_cancel_with_disposition(&run_id.to_string(), now_unix_ms())
        .map_err(|_| runtime_unavailable())?;
    if !matches!(
        disposition,
        CrawlerRunCancelDispositionEvidence::AlreadyTerminal
    ) {
        terminalize_abandoned_cancellation(&store, run_id)?;
    }
    let disposition = match disposition {
        CrawlerRunCancelDispositionEvidence::CancelRequested => {
            CrawlerCancelDisposition::CancelRequested
        }
        CrawlerRunCancelDispositionEvidence::AlreadyRequested => {
            CrawlerCancelDisposition::AlreadyRequested
        }
        CrawlerRunCancelDispositionEvidence::AlreadyTerminal => {
            CrawlerCancelDisposition::AlreadyTerminal
        }
    };
    Ok((
        StatusCode::ACCEPTED,
        Json(CrawlerRunCancelResponse {
            schema_version: CRAWLER_WIRE_SCHEMA_VERSION,
            run_id,
            disposition,
        }),
    ))
}

#[utoipa::path(
    get,
    path = "/internal/crawler/runs/{run_id}",
    tag = "internal-crawler",
    params(("run_id" = CrawlerRunId, Path, description = "Durable UUIDv7 crawler run identity")),
    responses(
        (status = 200, description = "Current durable run state or terminal outcome", body = CrawlerRunOutcome),
        (status = 400, description = "Invalid run_id"),
        (status = 404, description = "No durable run truth is retained for run_id, or authentication failed and was concealed"),
        (status = 503, description = "Crawler runtime is not enabled")
    ),
    security(("application_id" = [], "api_key" = []))
)]
pub async fn get_crawler_run(
    State(state): State<Arc<AppState>>,
    Path(run_id): Path<CrawlerRunId>,
) -> Result<Json<CrawlerRunOutcome>, HandlerError> {
    let store = store_for(&state);
    let initial = store
        .load(&run_id.to_string())
        .map_err(|_| runtime_unavailable())?
        .ok_or_else(run_not_found)?;
    let retained = reconcile_unowned_run(&store, run_id, initial)?;
    Ok(Json(durable_outcome(run_id, retained)?))
}

#[utoipa::path(
    post,
    path = "/internal/crawler/runs/{run_id}/ack",
    tag = "internal-crawler",
    params(("run_id" = CrawlerRunId, Path, description = "Durable UUIDv7 crawler run identity")),
    responses(
        (status = 200, description = "Durable idempotent acknowledgement", body = CrawlerRunAckResponse),
        (status = 400, description = "Invalid run_id"),
        (status = 404, description = "No terminal run truth is retained for run_id, or authentication failed and was concealed"),
        (status = 409, description = "Run is not terminal"),
        (status = 503, description = "Crawler runtime is not enabled")
    ),
    security(("application_id" = [], "api_key" = []))
)]
pub async fn ack_crawler_run(
    State(state): State<Arc<AppState>>,
    Path(run_id): Path<CrawlerRunId>,
) -> Result<Json<CrawlerRunAckResponse>, HandlerError> {
    store_for(&state)
        .acknowledge_classified(&run_id.to_string(), now_unix_ms())
        .map_err(|error| match error {
            CrawlerRunAcknowledgeError::NotFound => run_not_found(),
            CrawlerRunAcknowledgeError::NotTerminal => HandlerError::coded(
                StatusCode::CONFLICT,
                "crawler_run_not_terminal",
                "Crawler run is not terminal",
            ),
            CrawlerRunAcknowledgeError::Internal(_) => runtime_unavailable(),
        })?;
    Ok(Json(CrawlerRunAckResponse {
        schema_version: CRAWLER_WIRE_SCHEMA_VERSION,
        run_id,
        acknowledged: true,
    }))
}

#[cfg(test)]
mod replacement_overlay_tests {
    use super::*;
    use crate::test_helpers::TestStateBuilder;
    use flapjack::crawler::{CrawlerBoxFuture, CrawlerFetchResponse, CrawlerFetcher};
    use serde_json::json;
    use tower::ServiceExt;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn replacement_overlay_crawler_capture_reports_typed_reason_at_status() {
        let root = tempfile::TempDir::new().unwrap();
        let state = crate::test_helpers::TestStateBuilder::new(&root).build_shared();
        state.manager.create_tenant("capture-target").unwrap();
        state
            .manager
            .add_documents_durable(
                "capture-target",
                vec![flapjack::Document::from_json(&json!({"objectID":"old"})).unwrap()],
            )
            .await
            .unwrap();
        flapjack::index::manager::replacement_overlay_test_support::trim_current_tail(
            &state.manager,
            "capture-target",
        );
        assert!(matches!(
            state
                .manager
                .capture_replacement_staging_baseline("capture-target")
                .await,
            Err(flapjack::FlapjackError::ReplacementHistoryUnavailable)
        ));
        let permit = state.global_mutation_fence.try_admit_mutation().unwrap();
        let app = axum::Router::new()
            .route(
                "/internal/crawler/runs",
                axum::routing::post(start_crawler_run),
            )
            .route(
                "/internal/crawler/runs/:run_id",
                axum::routing::get(get_crawler_run),
            )
            .layer(Extension(permit))
            .with_state(state.clone());
        let mut request: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/pbv4_crawler_wire/start_request.json"
        ))
        .unwrap();
        request["run_id"] = json!(crate::crawler_contract_tests::fresh_run_id());
        request["destination_index"] = json!("capture-target");
        request["limits"]["max_records"] = json!(1);
        request["limits"]["max_pages"] = json!(1);
        request["limits"]["max_depth"] = json!(1);
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/internal/crawler/runs")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(request.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let path = format!(
            "/internal/crawler/runs/{}",
            request["run_id"].as_str().unwrap()
        );
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let response = app
                    .clone()
                    .oneshot(
                        axum::http::Request::builder()
                            .uri(&path)
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(response.into_body(), 1_000_000)
                    .await
                    .unwrap();
                let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                if value["status"] != "running" {
                    break value;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        state.manager.graceful_shutdown().await;
        assert_eq!(
            result["error_code"], "replacement_history_unavailable",
            "{result}"
        );
        assert!(result["message"]
            .as_str()
            .unwrap()
            .contains("original cut row"));
        assert_eq!(result["counters"]["fetched"], 0);
    }

    struct Page;
    impl CrawlerFetcher for Page {
        fn fetch<'a>(
            &'a self,
            _: &'a flapjack::security::VettedCrawlerUrlTarget,
            _: u64,
            _: &'a flapjack::crawler::CrawlerExecutionGuard,
        ) -> CrawlerBoxFuture<'a, Result<CrawlerFetchResponse, CrawlerRuntimeErrorCode>> {
            Box::pin(async {
                Ok(CrawlerFetchResponse {
                    status: 200,
                    content_type: Some("text/html".into()),
                    decoded_body: b"<html><title>Replacement</title><p>staged</p></html>".to_vec(),
                })
            })
        }
    }

    async fn change_crawler_generation(manager: &Arc<flapjack::IndexManager>, case: u8) {
        if case == 2 {
            manager
                .delete_tenant(&"crawler-target".to_owned())
                .await
                .unwrap();
            manager.create_tenant("crawler-target").unwrap();
            manager
                .add_documents_durable(
                    "crawler-target",
                    vec![flapjack::Document::from_json(
                        &json!({"objectID":"old","title":"recreated generation"}),
                    )
                    .unwrap()],
                )
                .await
                .unwrap();
        } else if case == 3 {
            manager.create_tenant("incoming").unwrap();
            manager
                .add_documents_durable(
                    "incoming",
                    vec![flapjack::Document::from_json(
                        &json!({"objectID":"old","title":"moved-in generation"}),
                    )
                    .unwrap()],
                )
                .await
                .unwrap();
            manager
                .move_index("incoming", "crawler-target")
                .await
                .unwrap();
        }
    }
    fn assert_crawler_refusal_status(status: &serde_json::Value, case: u8) {
        let created_during_run = case == 1;
        assert_eq!(status["status"], "failed");
        let (code, message) = if created_during_run {
            (
                "replacement_destination_created",
                "The destination was created while the build ran",
            )
        } else if case >= 2 {
            (
                "replacement_destination_changed",
                "The destination was deleted, moved or replaced",
            )
        } else {
            ("replacement_history_unavailable","The destination received more changes during the build than the engine keeps; retry when writes are quieter")
        };
        assert_eq!(status["error_code"], code, "{status}");
        assert!(
            status["message"].as_str().unwrap_or("").contains(message),
            "{status}"
        );
    }

    async fn assert_crawler_replacement_refusal(case: u8) {
        let created_during_run = case == 1;
        let root = tempfile::TempDir::new().unwrap();
        let state = crate::test_helpers::TestStateBuilder::new(&root).build_shared();
        let manager = &state.manager;
        if !created_during_run {
            manager.create_tenant("crawler-target").unwrap();
            manager
                .add_documents_durable(
                    "crawler-target",
                    vec![
                        flapjack::Document::from_json(&json!({"objectID":"old","title":"kept"}))
                            .unwrap(),
                    ],
                )
                .await
                .unwrap();
        }
        let run_id: CrawlerRunId =
            serde_json::from_value(json!("018f3e2a-7b1c-7d45-8c90-1234567890ab")).unwrap();
        let store = store_for(&state);
        let started = now_unix_ms();
        let digest = ContentDigest::new(format!("sha256:{}", "a".repeat(64))).unwrap();
        store
            .start(&run_id.to_string(), digest.clone(), started)
            .unwrap();
        let handoff = IndexCrawlerPublicationHandoff::new(
            manager.clone(),
            store.clone(),
            "crawler-target".into(),
            run_id.to_string(),
            digest,
            started,
        )
        .await
        .unwrap();
        change_crawler_generation(manager, case).await;
        if created_during_run {
            manager.create_tenant("crawler-target").unwrap();
        }
        manager
            .add_documents_durable(
                "crawler-target",
                vec![flapjack::Document::from_json(
                    &json!({"objectID":"during","title":"acknowledged"}),
                )
                .unwrap()],
            )
            .await
            .unwrap();
        if case == 0 {
            flapjack::index::manager::replacement_overlay_test_support::trim_current_tail(
                manager,
                "crawler-target",
            );
        }
        let _resolver = flapjack::security::test_helpers::install_test_outbound_host_resolver(
            Arc::new(|_, _| Some(vec!["1.1.1.1".parse().unwrap()])),
        );
        let request = CrawlerRuntimeRequest {
            start_url: "https://example.com/".into(),
            max_run_duration: Duration::from_secs(60),
            limits: CrawlerRuntimeLimits {
                max_depth: 1,
                max_pages: 1,
                max_decoded_body_bytes: 65536,
                max_record_bytes: 32768,
                max_records: 1,
                max_concurrency: 1,
            },
            transform: CrawlerTransformSpec {
                fields: vec![RuntimeSelectedField {
                    source: RuntimeCanonicalField::Title,
                    output: "title".into(),
                }],
                object_id_source: RuntimeCanonicalField::Url,
            },
        };
        // A successful move earlier in this fixture retains its committed
        // publication receipt. Only this crawler's newly allocated namespace
        // is abort-owned; a completed move receipt must remain untouched.
        let namespace = root.path().join(".publication/crawler-target");
        let prior_transactions: std::collections::BTreeSet<_> = if namespace.exists() {
            std::fs::read_dir(&namespace)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect()
        } else {
            Default::default()
        };
        for path in &prior_transactions {
            assert!(
                !path.join("staging").exists(),
                "prior committed operation still has staging: {path:?}"
            );
        }
        let outcome = CrawlerRuntime::new(Page)
            .execute(request, CrawlerCancellation::default(), &handoff)
            .await;
        persist_runtime_terminal(&store, run_id, started, outcome);
        let app = axum::Router::new()
            .route(
                "/internal/crawler/runs/:run_id",
                axum::routing::get(get_crawler_run),
            )
            .with_state(state.clone());
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/internal/crawler/runs/{run_id}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let status: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let namespace = root.path().join(".publication/crawler-target");
        let stage_left = std::fs::read_dir(namespace).unwrap().any(|entry| {
            let path = entry.unwrap().path();
            path.is_dir() && !prior_transactions.contains(&path)
        });
        assert_eq!(
            manager
                .get_document("crawler-target", "old")
                .unwrap()
                .is_some(),
            !created_during_run
        );
        assert!(manager
            .get_document("crawler-target", "during")
            .unwrap()
            .is_some());
        manager
            .add_documents_durable(
                "crawler-target",
                vec![flapjack::Document::from_json(
                    &json!({"objectID":"later","title":"writable"}),
                )
                .unwrap()],
            )
            .await
            .unwrap();
        if case >= 2 {
            assert_eq!(
                manager
                    .get_document("crawler-target", "old")
                    .unwrap()
                    .unwrap()
                    .to_json()["title"],
                if case == 2 {
                    "recreated generation"
                } else {
                    "moved-in generation"
                }
            );
        }
        manager.graceful_shutdown().await;
        assert_crawler_refusal_status(&status, case);
        assert!(
            !stage_left,
            "case={case}: failed crawler left its private transaction namespace"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial(flapjack_outbound_url_policy)]
    async fn replacement_overlay_trimmed_crawler_status_names_cause_and_cleans_stage() {
        assert_crawler_replacement_refusal(0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial(flapjack_outbound_url_policy)]
    async fn replacement_overlay_crawler_created_during_run_reports_typed_reason() {
        assert_crawler_replacement_refusal(1).await;
    }
    fn assert_http_model_crawler_terminal(terminal: &serde_json::Value, busy: bool) {
        assert_eq!(
            terminal["status"],
            if busy { "failed" } else { "succeeded" },
            "{terminal}"
        );
        if busy {
            assert_eq!(
                terminal["error_code"], "replacement_catch_up_busy",
                "{terminal}"
            );
            assert!(
                terminal["message"].as_str().unwrap().contains("Retry"),
                "{terminal}"
            );
        }
    }

    async fn wait_http_model_crawler_published(
        retry: &axum::Router,
        app: &axum::Router,
        path: &str,
        target: &str,
    ) {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut missing_tasks = 0;
            loop {
                let (_, value) =
                    crate::handlers::replacement_overlay_facts_tests::call(
                        retry,
                        "GET",
                        path,
                        serde_json::Value::Null,
                    )
                    .await;
                if value["status"] != "running" {
                    assert_eq!(value["status"], "succeeded", "{value}");
                    // The durable crawler fact is written during activation.
                    // Read the replacement only after its reported task is
                    // published, after the original manager adopts it.
                    let task_id = value["publication"]["task_id"].as_u64().unwrap();
                    let (status, task) =
                        crate::handlers::replacement_overlay_facts_tests::call(
                            app,
                            "GET",
                            &format!("/1/indexes/{target}/task/{task_id}"),
                            serde_json::Value::Null,
                        )
                        .await;
                    assert!(
                        matches!(status, StatusCode::OK | StatusCode::NOT_FOUND),
                        "{status}: {task}"
                    );
                    if status == StatusCode::NOT_FOUND {
                        missing_tasks += 1;
                    } else if task["status"] == "published" {
                        eprintln!("CRAWLER_RETRY_TASK_PUBLISHED task={task_id} prior_missing={missing_tasks}");
                        break;
                    } else {
                        assert_eq!(task["status"], "notPublished", "{task}");
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    async fn assert_http_model_crawler(busy: bool, in_process: bool) {
        let target = if busy {
            "http-crawler-busy"
        } else {
            "http-crawler-overlay"
        };
        use crate::handlers::replacement_overlay_facts_tests::ContinuousOverlayModel;
        let root = tempfile::TempDir::new().unwrap();
        let state = TestStateBuilder::new(&root).with_analytics().build_shared();
        state.manager.create_tenant(target).unwrap();
        let app = crate::test_helpers::build_test_router_for_state(
            state.clone(),
            &root,
            None,
            root.path(),
        );
        let staged_id = hex::encode(Sha256::digest(b"https://overlay-crawler.invalid/"));
        let model = ContinuousOverlayModel::start(
            app.clone(),
            target,
            &[&staged_id, "http-model-1", "http-model-2", "http-model-3"],
        )
        .await;
        let model = if busy { model.refuse_at_cap() } else { model };
        let hook = model.observe_phases(&state.manager).await;
        // Exercise the real HTTP start, default runtime/fetcher and GET status.
        // Only TLS routing is redirected by the existing fault-injection fixture.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let _env = crate::test_helpers::ENV_MUTEX.lock().unwrap();
        let identity =
            rcgen::generate_simple_self_signed(vec!["overlay-crawler.invalid".into()]).unwrap();
        let ca = root.path().join("crawler-ca.pem");
        std::fs::write(&ca, identity.cert.pem()).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![identity.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(identity.key_pair.serialize_der()).into(),
        )
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _environment = [
            crate::test_helpers::EnvVarRestoreGuard::set(
                "FLAPJACK_TEST_CRAWLER_FIXTURE_HOST",
                "overlay-crawler.invalid",
            ),
            crate::test_helpers::EnvVarRestoreGuard::set(
                "FLAPJACK_TEST_CRAWLER_FIXTURE_PUBLIC_IP",
                "1.1.1.1",
            ),
            crate::test_helpers::EnvVarRestoreGuard::set(
                "FLAPJACK_TEST_CRAWLER_FIXTURE_ENDPOINT",
                &listener.local_addr().unwrap().to_string(),
            ),
            crate::test_helpers::EnvVarRestoreGuard::set(
                "FLAPJACK_TEST_CRAWLER_FIXTURE_CA_PATH",
                ca.to_str().unwrap(),
            ),
        ];
        let server = tokio::spawn(async move {
            for _ in 0..if busy { 2 } else { 1 } {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut tls = acceptor.accept(tcp).await.unwrap();
                let mut request = Vec::new();
                while !request.windows(4).any(|b| b == b"\r\n\r\n") {
                    let mut buf = [0; 1024];
                    let n = tls.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buf[..n]);
                }
                let body = "<html><title>Replacement</title></html>";
                tls.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
                tls.shutdown().await.unwrap();
            }
        });
        let permit = state.global_mutation_fence.try_admit_mutation().unwrap();
        let crawler = axum::Router::new()
            .route(
                "/internal/crawler/runs",
                axum::routing::post(start_crawler_run),
            )
            .route(
                "/internal/crawler/runs/:run_id",
                axum::routing::get(get_crawler_run),
            )
            .layer(Extension(permit))
            .with_state(state.clone());
        let mut request: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/pbv4_crawler_wire/start_request.json"
        ))
        .unwrap();
        request["run_id"] = json!(crate::crawler_contract_tests::fresh_run_id());
        request["destination_index"] = json!(target);
        request["start_url"] = json!("https://overlay-crawler.invalid/");
        request["transform"]["fields"] = json!([{"source":"title","output":"title"}]);
        request["limits"]["max_records"] = json!(1);
        request["limits"]["max_pages"] = json!(1);
        request["limits"]["max_depth"] = json!(1);
        let (status, _) = crate::handlers::replacement_overlay_facts_tests::call(
            &crawler,
            "POST",
            "/internal/crawler/runs",
            request.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let path = format!(
            "/internal/crawler/runs/{}",
            request["run_id"].as_str().unwrap()
        );
        let terminal = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let (status, value) = crate::handlers::replacement_overlay_facts_tests::call(
                    &crawler,
                    "GET",
                    &path,
                    serde_json::Value::Null,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{value}");
                if value["status"] != "running" {
                    if !busy {
                        wait_http_model_crawler_published(&crawler, &app, &path, target).await;
                    }
                    break value;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_http_model_crawler_terminal(&terminal, busy);
        drop(hook);
        let successful = vec![
            json!({"objectID":hex::encode(Sha256::digest(b"https://overlay-crawler.invalid/")),"title":"Replacement"}),
        ];
        let staged = if busy { vec![] } else { successful.clone() };
        if in_process {
            model
                .finish_with_follow_up(&state.manager, staged, &root, || async {
                    if !busy {
                        return None;
                    }

                    let permit = state.global_mutation_fence.try_admit_mutation().unwrap();
                    let retry = axum::Router::new()
                        .route(
                            "/internal/crawler/runs",
                            axum::routing::post(start_crawler_run),
                        )
                        .route(
                            "/internal/crawler/runs/:run_id",
                            axum::routing::get(get_crawler_run),
                        )
                        .layer(Extension(permit))
                        .with_state(state.clone());
                    request["run_id"] = json!(crate::crawler_contract_tests::fresh_run_id());
                    let (status, result) = crate::handlers::replacement_overlay_facts_tests::call(
                        &retry,
                        "POST",
                        "/internal/crawler/runs",
                        request.clone(),
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{result}");
                    let path = format!(
                        "/internal/crawler/runs/{}",
                        request["run_id"].as_str().unwrap()
                    );
                    wait_http_model_crawler_published(&retry, &app, &path, target).await;
                    assert_eq!(state.manager.tenant_durable_doc_count(target).unwrap(), 1);

                    Some(successful)
                })
                .await;
        } else {
            model.finish(&state.manager,if busy{vec![]}else{vec![json!({"objectID":hex::encode(Sha256::digest(b"https://overlay-crawler.invalid/")),"title":"Replacement"})]},&root).await;
        }
        if busy && !in_process {
            let fresh = TestStateBuilder::new(&root).with_analytics().build_shared();
            let permit = fresh.global_mutation_fence.try_admit_mutation().unwrap();
            let retry = axum::Router::new()
                .route(
                    "/internal/crawler/runs",
                    axum::routing::post(start_crawler_run),
                )
                .route(
                    "/internal/crawler/runs/:run_id",
                    axum::routing::get(get_crawler_run),
                )
                .layer(Extension(permit))
                .with_state(fresh.clone());
            request["run_id"] = json!(crate::crawler_contract_tests::fresh_run_id());
            let (status, result) = crate::handlers::replacement_overlay_facts_tests::call(
                &retry,
                "POST",
                "/internal/crawler/runs",
                request.clone(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{result}");
            let path = format!(
                "/internal/crawler/runs/{}",
                request["run_id"].as_str().unwrap()
            );
            let reader = crate::test_helpers::build_test_router_for_state(
                fresh.clone(),
                &root,
                None,
                root.path(),
            );
            wait_http_model_crawler_published(&retry, &reader, &path, target).await;
            assert_eq!(fresh.manager.tenant_durable_doc_count(target).unwrap(), 1);
            fresh.manager.graceful_shutdown().await;
        }
        server.await.unwrap();
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial(flapjack_outbound_url_policy)]
    async fn replacement_overlay_crawler_busy_retry_in_same_process() {
        assert_http_model_crawler(true, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial(flapjack_outbound_url_policy)]
    async fn replacement_overlay_http_model_crawler_crosses_every_admission_phase() {
        assert_http_model_crawler(false, false).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial(flapjack_outbound_url_policy)]
    async fn replacement_overlay_crawler_busy_status_then_new_run_succeeds() {
        assert_http_model_crawler(true, false).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial(flapjack_outbound_url_policy)]
    async fn replacement_overlay_crawler_recreated_and_moved_in_surface_exact_refusals() {
        for case in [2, 3] {
            assert_crawler_replacement_refusal(case).await;
        }
    }
}
