use crate::telegram::api::TgError;
use anyhow::Result;
use std::future::Future;
use std::time::Duration;

const MAX_RETRIES: usize = 4;
const BACKOFF_MS: [u64; 4] = [1_000, 2_000, 4_000, 8_000];

pub fn is_transient_network_error(err: &anyhow::Error) -> bool {
    // Explicit Telegram API response errors (400, 401, 403, etc.) are not transient network errors.
    // (429 is handled separately by TgQueue.)
    if err.downcast_ref::<TgError>().is_some() {
        return false;
    }

    for cause in err.chain() {
        if let Some(tg_err) = cause.downcast_ref::<TgError>() {
            if tg_err.code.is_some() {
                return false;
            }
        }
        if let Some(req_err) = cause.downcast_ref::<reqwest::Error>() {
            if req_err.is_timeout() || req_err.is_connect() {
                return true;
            }
        }
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind;
            if matches!(
                io_err.kind(),
                ErrorKind::TimedOut
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::ConnectionRefused
                    | ErrorKind::BrokenPipe
                    | ErrorKind::UnexpectedEof
                    | ErrorKind::Interrupted
            ) {
                return true;
            }
        }

        let msg = cause.to_string().to_ascii_lowercase();
        if msg.contains("fetch failed")
            || msg.contains("etimedout")
            || msg.contains("econnreset")
            || msg.contains("enotfound")
            || msg.contains("econnrefused")
            || msg.contains("econnaborted")
            || msg.contains("eai_again")
            || msg.contains("network")
            || msg.contains("timeout")
            || msg.contains("timed out")
            || msg.contains("socket hang up")
            || msg.contains("terminated")
            || msg.contains("connection reset")
            || msg.contains("connection refused")
            || msg.contains("connection closed")
            || msg.contains("broken pipe")
            || msg.contains("dns error")
        {
            return true;
        }
    }

    false
}

pub async fn with_zalo_retry_with_delays<F, Fut, T>(
    label: &str,
    delays_ms: &[u64],
    f: F,
) -> Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut attempt = 0usize;
    let max_retries = delays_ms.len();
    loop {
        match f().await {
            Ok(val) => return Ok(val),
            Err(err) => {
                if !is_transient_network_error(&err) || attempt >= max_retries {
                    return Err(err);
                }
                let delay = delays_ms[attempt];
                crate::log_warn!(
                    "[ZaloRetry] {label}: transient error (attempt {}/{}), retrying in {:.1}s — {err}",
                    attempt + 1,
                    max_retries,
                    delay as f64 / 1000.0
                );
                tokio::time::sleep(Duration::from_millis(delay)).await;
                attempt += 1;
            }
        }
    }
}

pub async fn with_zalo_retry<F, Fut, T>(label: &str, f: F) -> Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    const _: usize = MAX_RETRIES;
    with_zalo_retry_with_delays(label, &BACKOFF_MS, f).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn classifies_transient_vs_permanent_errors() {
        let e1 = anyhow::anyhow!("request failed, reason: socket hang up");
        assert!(is_transient_network_error(&e1));

        let e2 = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset by peer",
        ));
        assert!(is_transient_network_error(&e2));

        let e3 = anyhow::anyhow!("Zalo error code 114: invalid param");
        assert!(!is_transient_network_error(&e3));

        let tg = anyhow::Error::new(TgError {
            code: Some(400),
            description: "Bad Request: message text is empty".into(),
            retry_after: None,
        });
        assert!(!is_transient_network_error(&tg));
    }

    #[tokio::test]
    async fn retries_transient_errors_and_stops_on_permanent() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let a = Arc::clone(&attempts);
        let res = with_zalo_retry_with_delays("send", &[1, 1, 1, 1], || {
            let a = Arc::clone(&a);
            async move {
                if a.fetch_add(1, Ordering::SeqCst) < 2 {
                    Err(anyhow::anyhow!("ETIMEDOUT connecting"))
                } else {
                    Ok(42)
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(res, 42);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);

        let perm_attempts = Arc::new(AtomicUsize::new(0));
        let pa = Arc::clone(&perm_attempts);
        let err = with_zalo_retry_with_delays("send", &[1, 1], || {
            let pa = Arc::clone(&pa);
            async move {
                pa.fetch_add(1, Ordering::SeqCst);
                Err::<i32, _>(anyhow::anyhow!("permanent failure"))
            }
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("permanent failure"));
        assert_eq!(perm_attempts.load(Ordering::SeqCst), 1);
    }
}
