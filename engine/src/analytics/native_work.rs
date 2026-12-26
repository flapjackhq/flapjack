use crate::error::FlapjackError;
use std::sync::{Arc, Mutex};
use tokio::sync::{watch, Semaphore};

const MAX_NATIVE_ANALYTICS_WORK: usize = 4;

pub(super) struct NativeWorkQueue {
    workers: Arc<Semaphore>,
    // Only admission bookkeeping; never held by executing work.
    state: Mutex<(bool, usize)>,
    finished: watch::Sender<u64>,
}

impl NativeWorkQueue {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            workers: Arc::new(Semaphore::new(MAX_NATIVE_ANALYTICS_WORK)),
            state: Mutex::new((false, 0)),
            finished: watch::channel(0).0,
        })
    }

    pub(super) fn is_closed(&self) -> bool {
        self.state.lock().unwrap().0
    }

    pub(super) fn reserve(self: &Arc<Self>) -> Result<AnalyticsWorkPermit, FlapjackError> {
        let mut state = self.state.lock().unwrap();
        if state.0 {
            return Err(FlapjackError::QueueFull);
        }
        state.1 += 1;
        Ok(AnalyticsWorkPermit {
            queue: Arc::clone(self),
        })
    }

    pub(super) fn close(&self) {
        self.state.lock().unwrap().0 = true;
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<u64> {
        self.finished.subscribe()
    }

    pub(super) async fn drain(&self) {
        let mut finished = self.subscribe();
        self.close();
        loop {
            let pending = self.state.lock().unwrap().1;
            if pending == 0 {
                break;
            }
            finished
                .changed()
                .await
                .expect("analytics completion watcher closed");
        }
    }
}

/// Tracks admitted queued and running work after an HTTP caller disconnects.
pub struct AnalyticsWorkPermit {
    queue: Arc<NativeWorkQueue>,
}

impl AnalyticsWorkPermit {
    /// Stripe waiters hold no worker. Tokio's FIFO semaphore gives a queued flush its turn.
    pub async fn run<T: Send + 'static>(
        self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, FlapjackError> {
        let worker = Arc::clone(&self.queue.workers)
            .acquire_owned()
            .await
            .map_err(|_| FlapjackError::QueueFull)?;
        run_native(move || {
            let _admission = self;
            let _worker = worker;
            work()
        })
        .await
    }
}

pub(super) async fn run_native<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, FlapjackError> {
    let (send, receive) = tokio::sync::oneshot::channel();
    let _worker = std::thread::Builder::new()
        .name("analytics-worker".into())
        .spawn(move || {
            let _ = send.send(work());
        })
        .map_err(|error| FlapjackError::Io(format!("Analytics worker could not start: {error}")))?;
    receive
        .await
        .map_err(|_| FlapjackError::Io("Analytics worker stopped before completion".into()))
}

impl Drop for AnalyticsWorkPermit {
    fn drop(&mut self) {
        self.queue.state.lock().unwrap().1 -= 1;
        self.queue
            .finished
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }
}
