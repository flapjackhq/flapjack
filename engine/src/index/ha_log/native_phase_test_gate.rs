//! Positive native-worker phase gates; dropping the owner always releases it.
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

type Hook = Arc<dyn Fn(&str) + Send + Sync>;

pub(super) struct NativePhaseGate {
    reached: oneshot::Receiver<()>,
    release: Option<mpsc::Sender<()>>,
    hook: Hook,
}

impl NativePhaseGate {
    pub(super) fn new(tenant: &str, entered: impl FnOnce() + Send + 'static) -> Self {
        let (signal, reached) = oneshot::channel();
        let (release, wait) = mpsc::channel();
        let tenant = tenant.to_owned();
        let phase = Mutex::new(Some((signal, wait, entered)));
        let hook = Arc::new(move |observed: &str| {
            if observed != tenant {
                return;
            }
            let phase = phase.lock().unwrap().take();
            if let Some((signal, wait, entered)) = phase {
                entered();
                let _ = signal.send(());
                // The owning sender is dropped even if the test panics.
                let _ = wait.recv();
            }
        });
        Self {
            reached,
            release: Some(release),
            hook,
        }
    }

    pub(super) fn hook(&self) -> Hook {
        Arc::clone(&self.hook)
    }

    pub(super) async fn reached(&mut self) -> bool {
        matches!(
            tokio::time::timeout(Duration::from_secs(2), &mut self.reached).await,
            Ok(Ok(()))
        )
    }

    pub(super) fn release(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}
