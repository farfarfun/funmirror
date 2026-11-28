//! Async exponential-backoff retry helper.

use std::future::Future;
use std::time::Duration;

use log::warn;

use crate::error::Result;

/// Retry an async operation up to `attempts` times with `base_delay * 2^attempt` backoff.
pub(crate) async fn retry_async<F, Fut, T>(
    attempts: usize,
    base_delay: Duration,
    mut op: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let attempts = attempts.max(1);
    let mut last_err = None;
    for attempt in 0..attempts {
        match op().await {
            Ok(val) => return Ok(val),
            Err(err) => {
                if attempt + 1 < attempts {
                    warn!("retry {}/{attempts} after error: {err}", attempt + 1);
                    let factor = 1u32.checked_shl(attempt as u32).unwrap_or(u32::MAX);
                    let delay = base_delay.saturating_mul(factor);
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                }
                last_err = Some(err);
            }
        }
    }
    Err(last_err.expect("attempts >= 1"))
}
