//! Global token-bucket bandwidth limiter shared by all transfers. Rate can change live.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub struct RateLimiter {
    /// Bytes per second; 0 = unlimited.
    rate: AtomicU64,
    /// (available tokens, last refill). Tokens may go negative (debt) which callers sleep off.
    state: Mutex<(f64, Instant)>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        RateLimiter {
            rate: AtomicU64::new(0),
            state: Mutex::new((0.0, Instant::now())),
        }
    }
}

impl RateLimiter {
    pub fn new(rate_bps: u64) -> Self {
        let l = Self::default();
        l.set_rate(rate_bps);
        l
    }

    pub fn set_rate(&self, rate_bps: u64) {
        self.rate.store(rate_bps, Ordering::Relaxed);
    }

    pub fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    /// Account for `n` bytes; sleeps as needed to keep the combined rate. Returns false if cancelled.
    pub async fn acquire(&self, n: usize, cancel: &CancellationToken) -> bool {
        let rate = self.rate();
        if rate == 0 {
            return !cancel.is_cancelled();
        }
        let wait = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let elapsed = now.duration_since(st.1).as_secs_f64();
            // Burst capacity: a quarter second of traffic.
            let cap = (rate as f64 / 4.0).max(n as f64);
            st.0 = (st.0 + elapsed * rate as f64).min(cap);
            st.1 = now;
            st.0 -= n as f64;
            if st.0 < 0.0 {
                Duration::from_secs_f64(-st.0 / rate as f64)
            } else {
                Duration::ZERO
            }
        };
        if wait.is_zero() {
            return !cancel.is_cancelled();
        }
        tokio::select! {
            _ = cancel.cancelled() => false,
            _ = tokio::time::sleep(wait) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn download_limiter_limits_rate() {
        let l = RateLimiter::new(1024 * 1024);
        let c = CancellationToken::new();
        let t = Instant::now();
        // 1.5 MiB at 1 MiB/s (with 0.25 s burst) must take roughly >= 1.2 s.
        for _ in 0..24 {
            assert!(l.acquire(64 * 1024, &c).await);
        }
        let el = t.elapsed();
        assert!(el >= Duration::from_millis(1100), "too fast: {el:?}");
        assert!(el < Duration::from_secs(4), "too slow: {el:?}");
        l.set_rate(0);
        let t = Instant::now();
        for _ in 0..100 {
            assert!(l.acquire(1 << 20, &c).await);
        }
        assert!(t.elapsed() < Duration::from_millis(100));
    }
}
