//! Local-first batches; slot waiting never spends an index proof's budget.
use super::*;
use std::{collections::VecDeque, future::Future, sync::Mutex};
use tokio::{task::JoinSet, time::Instant};

pub(super) const MAX_REQUEST_PROOFS_IN_FLIGHT: usize = 8;

struct Miss {
    position: usize,
    index: String,
    id: String,
}

struct Group {
    primary: String,
    misses: Vec<Miss>,
}

impl MissFrontiers {
    pub(in super::super) async fn get_all(
        state: &Arc<AppState>,
        requests: &[crate::dto::GetObjectRequest],
        filter: Option<&flapjack::types::Filter>,
    ) -> Result<Vec<LocalResult>, FlapjackError> {
        let mut results = Vec::with_capacity(requests.len());
        let mut groups = Vec::<Group>::new();
        let mut primaries = HashMap::new();
        // No remote proof is requested until all first lookups have finished.
        for (position, request) in requests.iter().enumerate() {
            let read = local_lookup(state, &request.index_name, &request.object_id, filter).await;
            let result = match read {
                Ok(LocalRead::Ready(result)) => Some(result),
                Err(error @ FlapjackError::IndexPaused(_)) => return Err(error),
                Err(error) => Some(Err(error)),
                Ok(LocalRead::Missing(primary)) => {
                    let group = *primaries.entry(primary.clone()).or_insert_with(|| {
                        groups.push(Group {
                            primary,
                            misses: Vec::new(),
                        });
                        groups.len() - 1
                    });
                    groups[group].misses.push(Miss {
                        position,
                        index: request.index_name.clone(),
                        id: request.object_id.clone(),
                    });
                    None
                }
            };
            results.push(result);
            #[cfg(test)]
            super::super::super::read_frontier_tests::at(state, &request.object_id, 0).await;
        }
        let filter = Arc::new(filter.cloned());
        let jobs = groups.into_iter().map(|group| {
            let state = state.clone();
            let filter = filter.clone();
            move |deadline| async move {
                prove_group(&state, group, filter.as_ref().as_ref(), deadline).await
            }
        });
        for proved in bounded(jobs).await? {
            for (position, result) in proved {
                results[position] = Some(result);
            }
        }
        Ok(results.into_iter().map(Option::unwrap).collect())
    }
}

async fn prove_group(
    state: &AppState,
    group: Group,
    filter: Option<&flapjack::types::Filter>,
    deadline: Instant,
) -> Result<Vec<(usize, LocalResult)>, FlapjackError> {
    frontier_boundary(&group.primary, async {
        // This starts after this group obtains a slot, not at request arrival.
        let proof = proof_before(state, &group.primary, deadline).await?;
        let mut results = Vec::with_capacity(group.misses.len());
        for miss in group.misses {
            let document = lookup_under_proof(
                state,
                &group.primary,
                &miss.index,
                &miss.id,
                filter,
                proof.as_ref(),
            )?;
            results.push((miss.position, Ok(document)));
        }
        Ok(results)
    })
    .await
}

async fn bounded<J, F, T>(jobs: impl Iterator<Item = J>) -> Result<Vec<T>, FlapjackError>
where
    J: FnOnce(Instant) -> F + Send + 'static,
    F: Future<Output = Result<T, FlapjackError>> + Send + 'static,
    T: Send + 'static,
{
    let failed = Arc::new(Mutex::new(false));
    let mut pending: VecDeque<_> = jobs.collect();
    let mut running = JoinSet::new();
    let mut completed = Vec::new();
    loop {
        // The same lock serializes spawning workers and recording failure.
        // A ready error cannot be hidden by another ready success's join order.
        {
            let stopped = failed.lock().unwrap();
            while !*stopped && running.len() < MAX_REQUEST_PROOFS_IN_FLIGHT {
                let Some(job) = pending.pop_front() else {
                    break;
                };
                let failed = failed.clone();
                running.spawn(async move {
                    // A failure may occur after spawning but before first poll.
                    let deadline = {
                        let stopped = failed.lock().unwrap();
                        if *stopped {
                            return Err(FlapjackError::IndexPaused(
                                "read frontier canceled".into(),
                            ));
                        }
                        // Passing this stop check permits this worker's one
                        // proof to start even if another worker records failure
                        // before native enqueue. No NEW worker is spawned after
                        // failure; at most eight workers can be in flight and
                        // native proofs coalesce by epoch. The request still
                        // answers 503 with Retry-After.
                        HaLog::read_miss_deadline()
                    };
                    let result = job(deadline).await;
                    if result.is_err() {
                        *failed.lock().unwrap() = true;
                    }
                    result
                });
            }
        }
        match running.join_next().await {
            None => return Ok(completed),
            Some(Ok(Ok(result))) => completed.push(result),
            result => {
                running.abort_all(); // HTTP waiters only; native APPLY owns itself.
                return Err(match result {
                    Some(Ok(Err(error))) => error,
                    _ => FlapjackError::IndexPaused("read frontier worker stopped".into()),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };
    use tokio::sync::Notify;

    #[tokio::test]
    async fn read_frontier_batch_eight_slots_serve_all_sixty_four_groups() {
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let jobs = (0..64).map(|id| {
            let active = active.clone();
            let maximum = maximum.clone();
            move |_| async move {
                let count = active.fetch_add(1, Ordering::SeqCst) + 1;
                maximum.fetch_max(count, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(2)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(id)
            }
        });
        let mut result = bounded(jobs).await.unwrap();
        result.sort();
        assert_eq!(result, (0..64).collect::<Vec<_>>());
        assert_eq!(maximum.load(Ordering::SeqCst), 8);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn read_frontier_batch_last_group_failure_cancels_waiters_starts_nothing_more() {
        let started = Arc::new(Mutex::new(Vec::new()));
        let release_failure = Arc::new(Notify::new());
        let failure_group_started = Arc::new(Notify::new());
        let jobs = (0..72)
            .map(|id| {
                let started = started.clone();
                let release_failure = release_failure.clone();
                let failure_group_started = failure_group_started.clone();
                move |_| async move {
                    started.lock().unwrap().push(id);
                    if id >= 56 {
                        if id == 56 {
                            failure_group_started.notify_one();
                            release_failure.notified().await;
                            return Err(FlapjackError::IndexPaused("dead last group".into()));
                        }
                        std::future::pending::<()>().await;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    Ok(id)
                }
            })
            .collect::<Vec<_>>();
        let request = tokio::spawn(async move { bounded(jobs.into_iter()).await });
        failure_group_started.notified().await;
        // The last eight waiters are blocked; eight additional groups queue.
        while started.lock().unwrap().len() < 64 {
            tokio::task::yield_now().await;
        }
        release_failure.notify_one();
        let result = tokio::time::timeout(Duration::from_millis(100), request)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Err(FlapjackError::IndexPaused(_))));
        tokio::task::yield_now().await;
        let starts = started.lock().unwrap();
        assert_eq!(starts.len(), 64);
        assert!(
            starts.iter().all(|id| *id < 64),
            "queued proofs started after failure: {starts:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_frontier_batch_ready_success_then_failure_spawns_no_replacement() {
        // A canceled worker may never call its job. Record where the captured
        // job is dropped to detect even a spawned-but-never-polled replacement.
        type JobDrops = Arc<Mutex<Vec<(usize, Option<tokio::task::Id>)>>>;
        struct JobDrop {
            id: usize,
            drops: JobDrops,
        }
        impl Drop for JobDrop {
            fn drop(&mut self) {
                self.drops
                    .lock()
                    .unwrap()
                    .push((self.id, tokio::task::try_id()));
            }
        }
        let parent = tokio::task::try_id();
        let drops = Arc::new(Mutex::new(Vec::new()));
        let started = Arc::new(tokio::sync::Barrier::new(9));
        let succeed = Arc::new(Notify::new());
        let fail = Arc::new(Notify::new());
        let finished = Arc::new(Notify::new());
        let order = Arc::new(AtomicUsize::new(0));
        let jobs = (0..16).map(|id| {
            let lifetime = JobDrop {
                id,
                drops: drops.clone(),
            };
            let (started, succeed, fail, finished, order) = (
                started.clone(),
                succeed.clone(),
                fail.clone(),
                finished.clone(),
                order.clone(),
            );
            move |_| async move {
                let _lifetime = lifetime;
                started.wait().await;
                match id {
                    0 => {
                        succeed.notified().await;
                        assert_eq!(order.fetch_add(1, Ordering::SeqCst), 0);
                        finished.notify_one();
                        Ok(id)
                    }
                    1 => {
                        fail.notified().await;
                        assert_eq!(order.fetch_add(1, Ordering::SeqCst), 1);
                        finished.notify_one();
                        Err(FlapjackError::IndexPaused("first-group failure".into()))
                    }
                    _ => std::future::pending().await,
                }
            }
        });
        let mut request = Box::pin(bounded(jobs));
        std::future::poll_fn(|cx| {
            assert!(request.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        started.wait().await;
        // Do not poll the driver: success is ready first, then the other worker
        // records failure. Current-thread execution finishes each worker's poll
        // (including setting the stop flag) before this test resumes.
        succeed.notify_one();
        finished.notified().await;
        fail.notify_one();
        finished.notified().await;
        assert!(matches!(request.await, Err(FlapjackError::IndexPaused(_))));
        tokio::time::timeout(Duration::from_secs(1), async {
            while drops.lock().unwrap().len() != 16 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let drops = drops.lock().unwrap();
        for id in 0..2 {
            assert!(drops.iter().any(|&(job, task)| job == id && task != parent));
        }
        for id in 8..16 {
            assert!(
                drops.iter().any(|&(job, task)| job == id && task == parent),
                "queued job {id} was spawned after failure: {drops:?}"
            );
        }
    }
}
