//! Event-driven clock shared only by socket tests.
use std::future::Future;
use std::time::Duration;

/// Drive real sockets with a frozen deadline clock. Only an observed retry
/// advances time through its chosen jitter and Tokio's millisecond tick;
/// scheduler load cannot spend the request's IO budget. The future remains runnable while socket IO waits.
pub(crate) async fn drive<T>(future: impl std::future::Future<Output = T>) -> T {
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::layer::SubscriberExt;
    struct RetryClock(std::sync::mpsc::Sender<u64>);
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RetryClock {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            #[derive(Default)]
            struct Fields {
                retrying: bool,
                delay: Option<u64>,
            }
            impl tracing::field::Visit for Fields {
                fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
                    if field.name() == "retrying" {
                        self.retrying = value;
                    }
                }
                fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                    if field.name() == "delay_ms" {
                        self.delay = Some(value);
                    }
                }
                fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
            }
            let mut fields = Fields::default();
            event.record(&mut fields);
            if fields.retrying {
                self.0.send(fields.delay.expect("retry delay")).unwrap();
            }
        }
    }
    struct Resume;
    impl Drop for Resume {
        fn drop(&mut self) {
            tokio::time::resume();
        }
    }
    tokio::time::pause();
    let _resume = Resume;
    let (send, receive) = std::sync::mpsc::channel();
    let subscriber = tracing_subscriber::registry().with(RetryClock(send));
    let future = future.with_subscriber(subscriber);
    tokio::pin!(future);
    let guard = std::time::Instant::now();
    loop {
        if let std::task::Poll::Ready(value) =
            std::future::poll_fn(|cx| std::task::Poll::Ready(future.as_mut().poll(cx))).await
        {
            return value;
        }
        for delay in receive.try_iter() {
            // Tokio rounds a Sleep deadline up to the next millisecond.
            tokio::time::advance(Duration::from_millis(delay + 1)).await;
        }
        assert!(
            guard.elapsed() < Duration::from_secs(20),
            "socket fixture did not make progress"
        );
        tokio::task::yield_now().await;
    }
}
