//! Retry only operations whose existing owner permits an identical replay.
use super::*;
use std::future::Future;

const MAX_ATTEMPTS: u32 = 3;
tokio::task_local! {static AGGREGATED_WARNINGS: ();}

/// The follower owner emits a counted per-index warning. Keep individual
/// attempts available at debug level without warning at the request rate.
pub(super) async fn aggregate_warnings<F: Future>(future: F) -> F::Output {
    AGGREGATED_WARNINGS.scope((), future).await
}
#[cfg(test)]
tokio::task_local! {static TEST_BACKOFF_MS:u64;}

pub(super) enum AttemptError {
    Wire(s3::error::S3Error),
    Body(s3::error::S3Error),
    Status(u16),
    Terminal(FlapjackError),
}

pub(super) fn transient_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500..=599)
}

impl AttemptError {
    fn timed_out(&self) -> bool {
        match self {
            Self::Wire(s3::error::S3Error::Reqwest(error))
            | Self::Body(s3::error::S3Error::Reqwest(error)) => error.is_timeout(),
            Self::Wire(s3::error::S3Error::Io(error))
            | Self::Body(s3::error::S3Error::Io(error)) => {
                error.kind() == std::io::ErrorKind::TimedOut
            }
            _ => false,
        }
    }

    fn retryable(&self) -> bool {
        match self {
            Self::Wire(s3::error::S3Error::Reqwest(error))
            | Self::Body(s3::error::S3Error::Reqwest(error)) => error.status().map_or_else(
                || !error.is_builder() && !error.is_redirect(),
                |status| transient_status(status.as_u16()),
            ),
            Self::Wire(s3::error::S3Error::Io(error))
            | Self::Body(s3::error::S3Error::Io(error)) => matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::NotConnected
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::UnexpectedEof
            ),
            Self::Wire(s3::error::S3Error::HttpFailWithBody(status, _))
            | Self::Body(s3::error::S3Error::HttpFailWithBody(status, _))
            | Self::Status(status) => transient_status(*status),
            _ => false,
        }
    }

    fn into_error(self, operation: &str) -> FlapjackError {
        match self {
            Self::Wire(error) => {
                storage_error(format!("{operation}: {}", traffic::request_error(error)))
            }
            Self::Body(error) => FlapjackError::HaSnapshotReadUnavailable {
                cause: crate::error::SnapshotReadFailure::InterruptedBody,
                message: format!("{operation}: {}", traffic::request_error(error)),
            },
            Self::Status(status) => storage_error(format!("{operation} HTTP {status}")),
            Self::Terminal(error) => error,
        }
    }
}

pub(super) fn deadline(limit: Duration) -> tokio::time::Instant {
    let own = tokio::time::Instant::now() + limit;
    DOCUMENT_DEADLINE
        .try_with(|caller| own.min(*caller))
        .unwrap_or(own)
}

pub(super) fn identity(config: &HaLogConfig) -> Option<&str> {
    (config.identities.len() == 1).then(|| config.identities.values().next().unwrap().as_str())
}

fn warning(
    operation: &str,
    identity: Option<&str>,
    attempt: u32,
    delay_ms: Option<u64>,
    error: &FlapjackError,
) {
    let retrying = delay_ms.is_some();
    let delay_ms = delay_ms.unwrap_or(0);
    if AGGREGATED_WARNINGS.try_with(|_| ()).is_ok() {
        tracing::debug!(operation, index_identity=identity.unwrap_or("<multiple>"),attempt,retrying,delay_ms,%error,"HA object-store transport");
        return;
    }
    tracing::warn!(operation, index_identity = identity.unwrap_or("<multiple>"), attempt, retrying, delay_ms, %error, "HA object-store transport");
    // The core-test binary also has test-local subscribers that intentionally
    // capture other events. Keep this record observable without installing a
    // competing global subscriber; the existing CI runner collects it.
    #[cfg(test)]
    eprintln!(
        "HA_LOG_TRANSPORT {}",
        serde_json::json!({
            "operation":operation,"index_identity":identity,"attempt":attempt,"retrying":retrying,"delay_ms":delay_ms,
            "error":error.to_string()
        })
    );
}

fn backoff_ms(attempt: u32) -> u64 {
    #[cfg(test)]
    if let Ok(delay) = TEST_BACKOFF_MS.try_with(|delay| *delay) {
        return delay;
    }
    use rand::Rng;
    rand::thread_rng().gen_range(0..=(100u64 << (attempt - 1)))
}

fn expired(operation: &str, last_cause: &str, request_timed_out: bool) -> FlapjackError {
    if DOCUMENT_DEADLINE
        .try_with(|caller| tokio::time::Instant::now() >= *caller)
        .unwrap_or(false)
    {
        // The inner IO timer may win the poll at the same instant as the
        // enclosing write timer. Keep the client's ambiguous 503 contract.
        return FlapjackError::WriteAckTimeout;
    }
    let message = if last_cause.is_empty() {
        format!("{operation} deadline")
    } else {
        format!("{operation} deadline; last failure: {last_cause}")
    };
    if request_timed_out {
        FlapjackError::HaSnapshotReadUnavailable {
            cause: crate::error::SnapshotReadFailure::Deadline,
            message,
        }
    } else {
        // A completed status or a budget spent in backoff is not a stalled
        // read. Restore must not renew it into three more transport attempts.
        storage_error(message)
    }
}

fn failed(
    operation: &str,
    identity: Option<&str>,
    attempt: u32,
    error: FlapjackError,
) -> FlapjackError {
    warning(operation, identity, attempt, None, &error);
    error
}

pub(super) async fn run<T, F, Fut>(
    operation: &'static str,
    identity: Option<&str>,
    deadline: tokio::time::Instant,
    safe_to_repeat: bool,
    mut request: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = std::result::Result<T, AttemptError>>,
{
    let mut last_cause = String::new();
    for attempt in 1..=MAX_ATTEMPTS {
        if tokio::time::Instant::now() >= deadline {
            return Err(failed(
                operation,
                identity,
                attempt - 1,
                expired(operation, &last_cause, false),
            ));
        }
        let result = tokio::time::timeout_at(deadline, request())
            .await
            .map_err(|_| {
                failed(
                    operation,
                    identity,
                    attempt,
                    expired(operation, &last_cause, true),
                )
            })?;
        let error = match result {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let request_timed_out = error.timed_out();
        let retryable = safe_to_repeat && error.retryable() && attempt < MAX_ATTEMPTS;
        let error = error.into_error(operation);
        if tokio::time::Instant::now() >= deadline {
            return Err(failed(
                operation,
                identity,
                attempt,
                expired(operation, &error.to_string(), request_timed_out),
            ));
        }
        if !retryable {
            return Err(failed(operation, identity, attempt, error));
        }
        // Full jitter, 0..100ms then 0..200ms, inside the ORIGINAL deadline.
        let delay_ms = backoff_ms(attempt);
        let delay = Duration::from_millis(delay_ms);
        if tokio::time::Instant::now() + delay >= deadline {
            return Err(failed(operation, identity, attempt, error));
        }
        // Anchor the chosen wait before publishing it to concurrent observers.
        let backoff = tokio::time::sleep(delay);
        warning(operation, identity, attempt, Some(delay_ms), &error);
        last_cause = error.to_string();
        backoff.await;
    }
    unreachable!("the final attempt returns its result")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All retry exits drop the attempt before another attempt or the caller.
    /// The 500 ms virtual budget also encloses both backoffs; cancellation is
    /// witnessed with a live attempt before the future is dropped.
    #[tokio::test(start_paused = true)]
    async fn retry_states_release_attempts_within_the_original_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        #[derive(Clone, Copy)]
        enum Case {
            Success,
            Recovered,
            Denied,
            Exhausted,
            Deadline,
            Cancelled,
            Expired,
        }
        struct Attempt(Arc<AtomicUsize>);
        impl Drop for Attempt {
            fn drop(&mut self) {
                assert_eq!(self.0.fetch_sub(1, Ordering::SeqCst), 1);
            }
        }
        for (case, expected_calls, succeeds) in [
            (Case::Success, 1, true),
            (Case::Recovered, 2, true),
            (Case::Denied, 1, false),
            (Case::Exhausted, 3, false),
            (Case::Deadline, 1, false),
            (Case::Cancelled, 1, false),
            (Case::Expired, 0, false),
        ] {
            let active = Arc::new(AtomicUsize::new(0));
            let calls = AtomicUsize::new(0);
            let started = tokio::time::Instant::now();
            let budget = if matches!(case, Case::Expired) {
                Duration::ZERO
            } else {
                Duration::from_millis(500)
            };
            let request = run("GET", None, started + budget, true, || async {
                assert_eq!(
                    active.fetch_add(1, Ordering::SeqCst),
                    0,
                    "prior attempt still held"
                );
                let _attempt = Attempt(active.clone());
                let call = calls.fetch_add(1, Ordering::SeqCst);
                match case {
                    Case::Success | Case::Expired => Ok(()),
                    Case::Recovered if call > 0 => Ok(()),
                    Case::Recovered | Case::Exhausted => Err(AttemptError::Status(503)),
                    Case::Denied => Err(AttemptError::Status(403)),
                    Case::Deadline | Case::Cancelled => std::future::pending().await,
                }
            });
            if matches!(case, Case::Cancelled) {
                {
                    tokio::pin!(request);
                    assert!(futures::poll!(&mut request).is_pending());
                    assert_eq!(active.load(Ordering::SeqCst), 1);
                }
            } else {
                let result = tokio::time::timeout(budget + Duration::from_millis(1), request)
                    .await
                    .expect("retry state exceeded its original budget");
                assert_eq!(result.is_ok(), succeeds);
            }
            assert_eq!(active.load(Ordering::SeqCst), 0, "exit retained an attempt");
            assert_eq!(calls.load(Ordering::SeqCst), expected_calls);
            assert!(tokio::time::Instant::now() - started <= budget);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn status_at_io_deadline_does_not_become_a_stalled_read() {
        let start = tokio::time::Instant::now();
        let result = run(
            "GET",
            None,
            start + Duration::from_millis(100),
            true,
            || async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                Err::<(), _>(AttemptError::Status(503))
            },
        )
        .await;
        assert!(
            matches!(result, Err(FlapjackError::HaStorageUnavailable(_))),
            "a known status must not renew three IO budgets in the restore owner: {result:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn backoff_never_starts_when_it_would_cross_the_original_deadline() {
        let start = tokio::time::Instant::now();
        let calls = std::cell::Cell::new(0);
        let result = TEST_BACKOFF_MS
            .scope(
                100,
                run(
                    "GET",
                    None,
                    start + Duration::from_millis(100),
                    true,
                    || {
                        calls.set(calls.get() + 1);
                        async {
                            tokio::time::sleep(Duration::from_millis(99)).await;
                            Err::<(), _>(AttemptError::Status(503))
                        }
                    },
                ),
            )
            .await;
        assert!(matches!(
            result,
            Err(FlapjackError::HaStorageUnavailable(_))
        ));
        assert_eq!(calls.get(), 1);
        assert_eq!(
            tokio::time::Instant::now() - start,
            Duration::from_millis(99)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retries_share_the_enclosing_document_deadline() {
        let start = tokio::time::Instant::now();
        let calls = std::cell::Cell::new(0);
        let result = TEST_BACKOFF_MS
            .scope(
                0,
                DOCUMENT_DEADLINE.scope(start + Duration::from_millis(100), async {
                    run("GET", None, deadline(Duration::from_secs(1)), true, || {
                        calls.set(calls.get() + 1);
                        async {
                            tokio::time::sleep(Duration::from_millis(60)).await;
                            Err::<(), _>(AttemptError::Status(503))
                        }
                    })
                    .await
                }),
            )
            .await;
        assert!(matches!(result, Err(FlapjackError::WriteAckTimeout)));
        assert_eq!(calls.get(), 2);
        assert_eq!(
            tokio::time::Instant::now() - start,
            Duration::from_millis(100)
        );
    }
}
