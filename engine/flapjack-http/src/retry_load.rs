//! Keep one bootstrap owner even when its HTTP waiter disconnects.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, TryLockError, Weak},
};
use tokio::{sync::OwnedMutexGuard, task::JoinError, time::Instant};

pub(super) type Gates = HashMap<String, Weak<tokio::sync::Mutex<()>>>;
// Bound uncancellable disk work; one blocked index leaves capacity for peers.
static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

pub(super) async fn lock_until<T: Send>(
    mutex: &Mutex<T>,
    deadline: Instant,
) -> Option<MutexGuard<'_, T>> {
    loop {
        if Instant::now() >= deadline {
            return None;
        }
        {
            match mutex.try_lock() {
                Ok(guard) => return Some(guard),
                Err(TryLockError::Poisoned(_)) => return None,
                Err(TryLockError::WouldBlock) => {}
            }
        }
        tokio::time::sleep_until(
            deadline.min(Instant::now() + std::time::Duration::from_millis(1)),
        )
        .await;
    }
}
pub(super) fn gate(gates: &mut Gates, key: &str) -> Option<Arc<tokio::sync::Mutex<()>>> {
    if gates.len() >= super::MAX_ENTRIES {
        gates.retain(|_, gate| gate.strong_count() > 0);
    }
    if let Some(gate) = gates.get(key).and_then(Weak::upgrade) {
        return Some(gate);
    }
    if gates.len() >= super::MAX_ENTRIES {
        return None;
    }
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    gates.insert(key.to_owned(), Arc::downgrade(&gate));
    Some(gate)
}
pub(super) async fn gate_until(
    gates: &Mutex<Gates>,
    key: &str,
    deadline: Instant,
) -> Option<Arc<tokio::sync::Mutex<()>>> {
    let mut registry = lock_until(gates, deadline).await?;
    gate(&mut registry, key)
}

pub(crate) async fn read<T: Send + 'static>(
    guard: OwnedMutexGuard<()>,
    operation: impl FnOnce() -> T + Send + 'static,
) -> Result<(T, OwnedMutexGuard<()>), JoinError> {
    work(move || (operation(), guard)).await
}

pub(crate) async fn work<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, JoinError> {
    let permit = READERS
        .acquire()
        .await
        .expect("private reader pool stays open");
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{mpsc, Arc},
        time::Duration,
    };
    use tokio::sync::Mutex;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retry_results_cancelled_waiter_keeps_io_owned() {
        let gate = Arc::new(Mutex::new(()));
        let (entered, reached) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let guard = gate.clone().lock_owned().await;
        let request = tokio::spawn(read(guard, move || {
            entered.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(3)).unwrap();
            7
        }));
        tokio::task::spawn_blocking(move || reached.recv_timeout(Duration::from_secs(3)))
            .await
            .unwrap()
            .unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        let held = gate.try_lock().is_err();
        release.send(()).unwrap();
        assert!(held, "cancelled waiter released the running IO owner");
        let guard = tokio::time::timeout(Duration::from_secs(3), gate.clone().lock_owned())
            .await
            .unwrap();
        drop(guard);
        let (value, guard) = read(gate.clone().lock_owned().await, || 9).await.unwrap();
        assert_eq!(value, 9);
        assert!(gate.try_lock().is_err());
        drop(guard);
        assert!(gate.try_lock().is_ok());
        assert!(read::<()>(gate.clone().lock_owned().await, || panic!(
            "injected read failure"
        ))
        .await
        .is_err());
        assert!(gate.try_lock().is_ok());
    }
}
