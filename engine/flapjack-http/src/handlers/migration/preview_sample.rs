use super::source_reader::{
    MigrationSourceReader, SourceConfigurationArtifact, SourceExportError, SourceExportErrorKind,
    SourceExportRecord, SourceExportSink,
};
use super::{AsyncMigrationSourceProvider, MigrateError, PreviewSourceExport};
use std::{
    future::Future,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{sync::Semaphore, time::Instant};

pub(super) const ALGOLIA_PREVIEW_DEADLINE: Duration = Duration::from_secs(8);
pub(super) const ALGOLIA_PREVIEW_BLOCKING_LIMIT: usize = 4;

#[derive(Clone)]
pub(super) struct Work {
    pub pool: Arc<Semaphore>,
    pub deadline: Instant,
}
#[cfg(test)]
tokio::task_local! { pub(super) static TEST_WORK: Work; pub(super) static TEST_TRANSLATE: Arc<dyn Fn() + Send + Sync>; }
impl Work {
    pub(super) fn current() -> Self {
        #[cfg(test)]
        if let Ok(work) = TEST_WORK.try_with(Clone::clone) {
            return work;
        }
        static POOL: OnceLock<Arc<Semaphore>> = OnceLock::new();
        Self {
            pool: POOL
                .get_or_init(|| Arc::new(Semaphore::new(ALGOLIA_PREVIEW_BLOCKING_LIMIT)))
                .clone(),
            deadline: Instant::now() + ALGOLIA_PREVIEW_DEADLINE,
        }
    }
    pub(super) async fn run<T: Send + 'static>(
        &self,
        status: axum::http::StatusCode,
        message: &'static str,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, MigrateError> {
        let failed = || super::json_error_parts(status, message);
        let permit = self
            .pool
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| failed())?;
        check_deadline(self.deadline)?;
        // The worker retains admission even when its request times out or is canceled.
        let result = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .map_err(|_| failed());
        check_deadline(self.deadline)?;
        result
    }
}

/// Keep full configuration; stop before the next document cursor with our exact consumer marker.
pub(super) async fn read_algolia_sample<R: MigrationSourceReader + Send>(
    reader: &mut R,
    export: &mut PreviewSourceExport,
) -> Result<(), SourceExportError> {
    {
        let mut consume =
            |artifact: SourceConfigurationArtifact| export.commit_configuration(&artifact);
        reader.read_configuration(&mut consume).await?;
    }
    let stop = SourceExportError::new(SourceExportErrorKind::Limit, "Preview sample complete");
    let mut sampled = false;
    let outcome = {
        let mut consume = |page: Vec<SourceExportRecord>| {
            export.commit_document_page(&page[..page.len().min(1_000)])?;
            sampled = true;
            Err(stop.clone())
        };
        reader.read_document_records(&mut consume).await
    };
    match outcome {
        Err(error) if sampled && error == stop => (),
        result => result?,
    }
    let mut consume =
        |artifact: SourceConfigurationArtifact| export.commit_configuration(&artifact);
    reader.read_derived_configuration(&mut consume).await
}

#[cfg(test)]
pub(super) async fn bounded<T>(
    provider: AsyncMigrationSourceProvider,
    operation: impl Future<Output = Result<T, MigrateError>>,
) -> Result<T, MigrateError> {
    if provider != AsyncMigrationSourceProvider::Algolia {
        return operation.await;
    }
    bounded_at(
        provider,
        Instant::now() + ALGOLIA_PREVIEW_DEADLINE,
        operation,
    )
    .await
}
pub(super) async fn bounded_at<T>(
    provider: AsyncMigrationSourceProvider,
    deadline: Instant,
    operation: impl Future<Output = Result<T, MigrateError>>,
) -> Result<T, MigrateError> {
    if provider != AsyncMigrationSourceProvider::Algolia {
        return operation.await;
    }
    let result = tokio::time::timeout_at(deadline, operation)
        .await
        .map_err(|_| deadline_error())?;
    check_deadline(deadline)?;
    result
}
fn check_deadline(deadline: Instant) -> Result<(), MigrateError> {
    if Instant::now() >= deadline {
        return Err(deadline_error());
    }
    Ok(())
}
fn deadline_error() -> MigrateError {
    super::json_error_parts(
        axum::http::StatusCode::GATEWAY_TIMEOUT,
        "source did not answer in time for preview; the import job is unaffected",
    )
}
