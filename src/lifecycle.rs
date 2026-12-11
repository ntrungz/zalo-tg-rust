use std::future::Future;
use std::pin::Pin;
use std::sync::{LazyLock, Mutex};
use tokio::sync::watch;

pub type ShutdownHandler =
    Box<dyn FnOnce(String, i32) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

enum ShutdownProgress {
    Idle,
    Running(watch::Receiver<bool>),
    Done,
}

pub struct LifecycleState {
    handler: Mutex<Option<ShutdownHandler>>,
    progress: Mutex<ShutdownProgress>,
    exit_if_unhandled: bool,
}

impl LifecycleState {
    pub fn new(exit_if_unhandled: bool) -> Self {
        Self {
            handler: Mutex::new(None),
            progress: Mutex::new(ShutdownProgress::Idle),
            exit_if_unhandled,
        }
    }

    pub fn register_shutdown_handler<F, Fut>(&self, handler: F)
    where
        F: FnOnce(String, i32) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut guard = self.handler.lock().unwrap();
        *guard = Some(Box::new(move |reason, code| {
            Box::pin(handler(reason, code))
        }));
    }

    pub async fn request_shutdown(&self, reason: &str, exit_code: i32) {
        enum Action {
            Wait(watch::Receiver<bool>),
            Run(watch::Sender<bool>),
            AlreadyDone,
        }

        let action = {
            let mut guard = self.progress.lock().unwrap();
            match &*guard {
                ShutdownProgress::Done => Action::AlreadyDone,
                ShutdownProgress::Running(rx) => Action::Wait(rx.clone()),
                ShutdownProgress::Idle => {
                    let (tx, rx) = watch::channel(false);
                    *guard = ShutdownProgress::Running(rx);
                    Action::Run(tx)
                }
            }
        };

        let tx = match action {
            Action::AlreadyDone => return,
            Action::Wait(mut rx) => {
                while !*rx.borrow() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
                return;
            }
            Action::Run(tx) => tx,
        };

        struct FinishGuard<'a> {
            state: &'a LifecycleState,
            tx: watch::Sender<bool>,
        }
        impl Drop for FinishGuard<'_> {
            fn drop(&mut self) {
                let mut guard = self.state.progress.lock().unwrap();
                *guard = ShutdownProgress::Done;
                let _ = self.tx.send(true);
            }
        }
        let _finish_guard = FinishGuard { state: self, tx };

        let handler = self.handler.lock().unwrap().take();
        match handler {
            Some(h) => {
                h(reason.to_string(), exit_code).await;
            }
            None => {
                if self.exit_if_unhandled {
                    std::process::exit(exit_code);
                }
            }
        }
    }
}

static GLOBAL_LIFECYCLE: LazyLock<LifecycleState> = LazyLock::new(|| LifecycleState::new(true));

pub fn register_shutdown_handler<F, Fut>(handler: F)
where
    F: FnOnce(String, i32) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    GLOBAL_LIFECYCLE.register_shutdown_handler(handler);
}

pub async fn request_shutdown(reason: &str, exit_code: i32) {
    GLOBAL_LIFECYCLE.request_shutdown(reason, exit_code).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn request_shutdown_is_idempotent_and_preserves_first_reason_and_code() {
        let state = Arc::new(LifecycleState::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let received = Arc::new(Mutex::new(None::<(String, i32)>));
        let gate = Arc::new(Notify::new());
        let entered = Arc::new(Notify::new());

        let calls_c = Arc::clone(&calls);
        let received_c = Arc::clone(&received);
        let gate_c = Arc::clone(&gate);
        let entered_c = Arc::clone(&entered);

        state.register_shutdown_handler(move |reason, exit_code| async move {
            calls_c.fetch_add(1, Ordering::SeqCst);
            *received_c.lock().unwrap() = Some((reason, exit_code));
            entered_c.notify_one();
            gate_c.notified().await;
        });

        let state1 = Arc::clone(&state);
        let first = tokio::spawn(async move {
            state1.request_shutdown("first", 42).await;
        });

        entered.notified().await;

        let state2 = Arc::clone(&state);
        let second = tokio::spawn(async move {
            state2.request_shutdown("second", 99).await;
        });

        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            received.lock().unwrap().as_ref(),
            Some(&("first".to_string(), 42))
        );

        gate.notify_waiters();
        first.await.unwrap();
        second.await.unwrap();

        // Subsequent call after completion also returns immediately without re-invoking.
        state.request_shutdown("third", 7).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
