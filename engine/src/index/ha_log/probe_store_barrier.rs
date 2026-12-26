//! Hold one real GET after its headers, before the caller can read its body.
use super::*;
static HELD: std::sync::Mutex<Option<Arc<State>>> = std::sync::Mutex::new(None);
struct State {
    endpoint: String,
    key: String,
    arrived: tokio::sync::Notify,
    release: tokio::sync::Notify,
    entered: std::sync::atomic::AtomicBool,
    released: std::sync::atomic::AtomicBool,
    answered: std::sync::atomic::AtomicBool,
}
pub(super) struct HeldGet(Arc<State>);
impl HeldGet {
    pub(super) fn new(config: &HaLogConfig, key: String) -> Self {
        let state = Arc::new(State {
            endpoint: config.s3.endpoint.clone().unwrap(),
            key,
            arrived: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            entered: false.into(),
            released: false.into(),
            answered: false.into(),
        });
        *HELD.lock().unwrap() = Some(state.clone());
        Self(state)
    }
    pub(super) async fn entered(&self) {
        self.0.arrived.notified().await;
    }
    pub(super) fn assert_unanswered(&self) {
        assert!(self.0.entered.load(Ordering::Acquire));
        assert!(
            !self.0.released.load(Ordering::Acquire),
            "GET released before acknowledgements"
        );
        assert!(
            !self.0.answered.load(Ordering::Acquire),
            "GET answered before release"
        );
    }
    pub(super) fn release(&self) {
        self.0.released.store(true, Ordering::Release);
        self.0.release.notify_one();
    }
}
impl Drop for HeldGet {
    fn drop(&mut self) {
        self.release();
        *HELD.lock().unwrap() = None;
    }
}
pub(super) async fn hold(config: &HaLogConfig, key: &str) {
    let state = {
        let mut held = HELD.lock().unwrap();
        if held
            .as_ref()
            .is_some_and(|s| s.key == key && Some(&s.endpoint) == config.s3.endpoint.as_ref())
        {
            held.take()
        } else {
            None
        }
    };
    if let Some(state) = state {
        state.entered.store(true, Ordering::Release);
        state.arrived.notify_one();
        state.release.notified().await;
        state.answered.store(true, Ordering::Release);
    }
}
