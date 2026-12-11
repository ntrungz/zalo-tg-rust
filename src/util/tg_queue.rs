use crate::telegram::api::TgError;
use crate::util::zalo_retry::is_transient_network_error;
use anyhow::Result;
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

const MAX_RETRIES: usize = 5;
const CONCURRENCY: usize = 5;
const TRANSIENT_BACKOFF_MS: [u64; 4] = [1_000, 2_000, 4_000, 8_000];

struct QueueState {
    active: usize,
    queue: VecDeque<oneshot::Sender<()>>,
    pause_until: Option<Instant>,
}

pub struct TgQueue {
    concurrency: usize,
    max_retries: usize,
    retry_after_extra: Duration,
    transient_backoff: Vec<Duration>,
    state: Mutex<QueueState>,
}

impl TgQueue {
    pub fn new(
        concurrency: usize,
        max_retries: usize,
        retry_after_extra: Duration,
        transient_backoff: Vec<Duration>,
    ) -> Self {
        Self {
            concurrency: concurrency.max(1),
            max_retries,
            retry_after_extra,
            transient_backoff,
            state: Mutex::new(QueueState {
                active: 0,
                queue: VecDeque::new(),
                pause_until: None,
            }),
        }
    }

    fn schedule_next_locked(&self, st: &mut QueueState) {
        while st.active < self.concurrency {
            let Some(tx) = st.queue.pop_front() else {
                break;
            };
            if tx.send(()).is_ok() {
                st.active += 1;
            }
        }
    }

    async fn acquire_slot(&self) {
        let rx = {
            let mut st = self.state.lock().unwrap();
            if st.active < self.concurrency && st.queue.is_empty() {
                st.active += 1;
                return;
            }
            let (tx, rx) = oneshot::channel();
            st.queue.push_back(tx);
            self.schedule_next_locked(&mut st);
            Some(rx)
        };
        if let Some(rx) = rx {
            let _ = rx.await;
        }
    }

    async fn wait_pause(&self) {
        loop {
            let wait_dur = {
                let st = self.state.lock().unwrap();
                st.pause_until
                    .and_then(|until| until.checked_duration_since(Instant::now()))
            };
            match wait_dur {
                Some(d) if !d.is_zero() => tokio::time::sleep(d).await,
                _ => break,
            }
        }
    }

    async fn run_with_transient_retry<F, Fut, T>(&self, f: &F) -> Result<T>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let mut attempt = 0usize;
        let max_transient = self.transient_backoff.len();
        loop {
            match f().await {
                Ok(v) => return Ok(v),
                Err(err) => {
                    if is_429(&err).is_some()
                        || !is_transient_network_error(&err)
                        || attempt >= max_transient
                    {
                        return Err(err);
                    }
                    let delay = self.transient_backoff[attempt];
                    crate::log_warn!(
                        "[TGQueue] transient network error — retry #{} after {:.1}s",
                        attempt + 1,
                        delay.as_secs_f64()
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
            }
        }
    }

    pub async fn run<F, Fut, T>(&self, f: F) -> Result<T>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        struct SlotGuard<'a> {
            q: &'a TgQueue,
            held: bool,
        }
        impl Drop for SlotGuard<'_> {
            fn drop(&mut self) {
                if self.held {
                    let mut st = self.q.state.lock().unwrap();
                    st.active = st.active.saturating_sub(1);
                    self.q.schedule_next_locked(&mut st);
                }
            }
        }

        let mut retries = 0usize;
        loop {
            self.acquire_slot().await;
            let mut guard = SlotGuard {
                q: self,
                held: true,
            };

            self.wait_pause().await;

            match self.run_with_transient_retry(&f).await {
                Ok(res) => return Ok(res),
                Err(err) => {
                    if let Some(retry_after) = is_429(&err) {
                        if retries < self.max_retries {
                            retries += 1;
                            let delay = Duration::from_secs(retry_after) + self.retry_after_extra;
                            crate::log_warn!(
                                "[TGQueue] 429 — retry #{retries} after {retry_after}s"
                            );
                            let new_until = Instant::now() + delay;
                            let rx = {
                                let mut st = self.state.lock().unwrap();
                                st.pause_until = Some(match st.pause_until {
                                    Some(prev) => prev.max(new_until),
                                    None => new_until,
                                });
                                let (tx, rx) = oneshot::channel();
                                st.queue.push_front(tx);
                                st.active = st.active.saturating_sub(1);
                                guard.held = false;
                                self.schedule_next_locked(&mut st);
                                rx
                            };
                            let _ = rx.await;
                            // We now hold a freshly granted active slot; wrap in guard and re-check pause.
                            let re_guard = SlotGuard {
                                q: self,
                                held: true,
                            };
                            self.wait_pause().await;
                            // Run next iteration directly using this acquired slot:
                            // release re_guard? No — let's avoid nested loop complexity by releasing
                            // at end or restructuring without double acquire.
                            match self.run_with_transient_retry(&f).await {
                                Ok(res) => return Ok(res),
                                Err(err2) => {
                                    if let Some(retry_after2) = is_429(&err2) {
                                        if retries < self.max_retries {
                                            // Fall back to releasing and looping cleanly
                                            let delay2 = Duration::from_secs(retry_after2)
                                                + self.retry_after_extra;
                                            let new_until2 = Instant::now() + delay2;
                                            let mut st = self.state.lock().unwrap();
                                            st.pause_until = Some(match st.pause_until {
                                                Some(prev) => prev.max(new_until2),
                                                None => new_until2,
                                            });
                                            drop(st);
                                            drop(re_guard);
                                            retries += 1;
                                            continue;
                                        }
                                    }
                                    drop(re_guard);
                                    return Err(err2);
                                }
                            }
                        }
                    }
                    return Err(err);
                }
            }
        }
    }
}

fn is_429(err: &anyhow::Error) -> Option<u64> {
    for cause in err.chain() {
        if let Some(tg_err) = cause.downcast_ref::<TgError>() {
            if tg_err.code == Some(429) {
                return Some(tg_err.retry_after.unwrap_or(30));
            }
        }
    }
    None
}

static GLOBAL_TG_QUEUE: LazyLock<TgQueue> = LazyLock::new(|| {
    TgQueue::new(
        CONCURRENCY,
        MAX_RETRIES,
        Duration::from_secs(1),
        TRANSIENT_BACKOFF_MS
            .iter()
            .map(|&ms| Duration::from_millis(ms))
            .collect(),
    )
});

pub async fn tg_queue<F, Fut, T>(f: F) -> Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    GLOBAL_TG_QUEUE.run(f).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::sync::Notify;

    fn fast_queue() -> TgQueue {
        TgQueue::new(
            5,
            5,
            Duration::from_millis(10),
            vec![
                Duration::from_millis(1),
                Duration::from_millis(1),
                Duration::from_millis(1),
                Duration::from_millis(1),
            ],
        )
    }

    #[tokio::test]
    async fn limits_concurrent_calls_to_five_and_preserves_results() {
        let q = Arc::new(fast_queue());
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Notify::new());

        let mut handles = Vec::new();
        for index in 0..12 {
            let q = Arc::clone(&q);
            let active = Arc::clone(&active);
            let max_active = Arc::clone(&max_active);
            let started = Arc::clone(&started);
            let gate = Arc::clone(&gate);
            handles.push(tokio::spawn(async move {
                q.run(|| {
                    let active = Arc::clone(&active);
                    let max_active = Arc::clone(&max_active);
                    let started = Arc::clone(&started);
                    let gate = Arc::clone(&gate);
                    async move {
                        let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                        started.fetch_add(1, Ordering::SeqCst);
                        max_active.fetch_max(cur, Ordering::SeqCst);
                        gate.notified().await;
                        active.fetch_sub(1, Ordering::SeqCst);
                        Ok(index)
                    }
                })
                .await
            }));
        }

        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(max_active.load(Ordering::SeqCst), 5);
        assert_eq!(started.load(Ordering::SeqCst), 5);

        while started.load(Ordering::SeqCst) < 12 {
            let prev = started.load(Ordering::SeqCst);
            gate.notify_waiters();
            for _ in 0..20 {
                if started.load(Ordering::SeqCst) > prev {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(started.load(Ordering::SeqCst) > prev);
        }
        gate.notify_waiters();

        let mut results = Vec::new();
        for h in handles {
            results.push(h.await.unwrap().unwrap());
        }
        assert_eq!(results, (0..12).collect::<Vec<_>>());
        assert_eq!(max_active.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn propagates_non_rate_limit_errors_without_retrying() {
        let q = fast_queue();
        let attempts = Arc::new(AtomicUsize::new(0));
        let a = Arc::clone(&attempts);
        let err = q
            .run(|| {
                let a = Arc::clone(&a);
                async move {
                    a.fetch_add(1, Ordering::SeqCst);
                    Err::<(), _>(anyhow::anyhow!("permanent"))
                }
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("permanent"));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retries_telegram_429_responses() {
        let q = fast_queue();
        let attempts = Arc::new(AtomicUsize::new(0));
        let a = Arc::clone(&attempts);
        let res = q
            .run(|| {
                let a = Arc::clone(&a);
                async move {
                    if a.fetch_add(1, Ordering::SeqCst) == 0 {
                        Err(anyhow::Error::new(TgError {
                            code: Some(429),
                            description: "Too Many Requests".into(),
                            retry_after: Some(0),
                        }))
                    } else {
                        Ok("ok")
                    }
                }
            })
            .await
            .unwrap();
        assert_eq!(res, "ok");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn retries_transient_network_errors_then_succeeds() {
        let q = fast_queue();
        let attempts = Arc::new(AtomicUsize::new(0));
        let a = Arc::clone(&attempts);
        let res = q
            .run(|| {
                let a = Arc::clone(&a);
                async move {
                    if a.fetch_add(1, Ordering::SeqCst) == 0 {
                        Err(anyhow::anyhow!(
                            "request to https://api.telegram.org/bot/sendPhoto failed, reason: socket hang up"
                        ))
                    } else {
                        Ok("ok")
                    }
                }
            })
            .await
            .unwrap();
        assert_eq!(res, "ok");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn does_not_transient_retry_permanent_telegram_errors() {
        let q = fast_queue();
        let attempts = Arc::new(AtomicUsize::new(0));
        let a = Arc::clone(&attempts);
        let err = q
            .run(|| {
                let a = Arc::clone(&a);
                async move {
                    a.fetch_add(1, Ordering::SeqCst);
                    Err::<(), _>(anyhow::Error::new(TgError {
                        code: Some(400),
                        description: "Bad Request: message text is empty".into(),
                        retry_after: None,
                    }))
                }
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}
