//! Global token-bucket bandwidth limiter shared by all transfers. Rate can change live.
//!
//! It also meters the combined download throughput and can temporarily "yield": cap the rate
//! to a fraction of the throughput measured while not yielding, so interactive traffic
//! (browsing the UI / Plex) gets headroom on a saturated link.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Throughput is measured over windows of this length.
const METER_WINDOW: Duration = Duration::from_millis(1000);

struct Meter {
    window_start: Instant,
    bytes: u64,
    /// Smoothed throughput measured while NOT yielding (bytes/s).
    free_bps: f64,
    /// Smoothed throughput over all windows (bytes/s).
    any_bps: f64,
    last_activity: Instant,
}

struct Yield {
    until: Option<Instant>,
    rate: u64,
}

pub struct RateLimiter {
    /// Bytes per second; 0 = unlimited.
    rate: AtomicU64,
    /// (available tokens, last refill). Tokens may go negative (debt) which callers sleep off.
    state: Mutex<(f64, Instant)>,
    meter: Mutex<Meter>,
    yld: Mutex<Yield>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        let now = Instant::now();
        RateLimiter {
            rate: AtomicU64::new(0),
            state: Mutex::new((0.0, now)),
            meter: Mutex::new(Meter {
                window_start: now,
                bytes: 0,
                free_bps: 0.0,
                any_bps: 0.0,
                last_activity: now,
            }),
            yld: Mutex::new(Yield {
                until: None,
                rate: 0,
            }),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl RateLimiter {
    pub fn new(rate_bps: u64) -> Self {
        let l = Self::default();
        l.set_rate(rate_bps);
        l
    }

    /// Configured limit (0 = unlimited).
    pub fn set_rate(&self, rate_bps: u64) {
        self.rate.store(rate_bps, Ordering::Relaxed);
    }

    pub fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    /// Rate in effect right now: the configured limit, lowered while yielding. 0 = unlimited.
    pub fn effective_rate(&self) -> u64 {
        let base = self.rate();
        let y = lock(&self.yld);
        match y.until {
            Some(u) if Instant::now() < u && y.rate > 0 => {
                if base == 0 {
                    y.rate
                } else {
                    base.min(y.rate)
                }
            }
            _ => base,
        }
    }

    pub fn yielding(&self) -> bool {
        lock(&self.yld).until.is_some_and(|u| Instant::now() < u)
    }

    /// Recent combined throughput measured while not yielding (bytes/s), 0 when idle.
    pub fn measured_bps(&self) -> u64 {
        let m = lock(&self.meter);
        // Idle for a while: nothing to give way to.
        if m.last_activity.elapsed() > 3 * METER_WINDOW {
            return 0;
        }
        m.free_bps as u64
    }

    /// Cap the rate to `fraction` of the measured (non-yielding) throughput until `dur` from
    /// now. Extends an ongoing yield; never compounds (the base is the unyielded measurement).
    /// Returns the yield rate, or None when there is no download traffic to slow down.
    pub fn yield_for(&self, dur: Duration, fraction: f64) -> Option<u64> {
        let bps = self.measured_bps();
        if bps < 64 * 1024 {
            return None;
        }
        let rate = ((bps as f64 * fraction) as u64).max(32 * 1024);
        let mut y = lock(&self.yld);
        y.until = Some(Instant::now() + dur);
        y.rate = rate;
        Some(rate)
    }

    fn meter(&self, n: usize) {
        let yielding = self.yielding();
        let mut m = lock(&self.meter);
        let now = Instant::now();
        m.bytes += n as u64;
        m.last_activity = now;
        let el = now.duration_since(m.window_start);
        if el >= METER_WINDOW {
            let bps = m.bytes as f64 / el.as_secs_f64();
            // Windows spanning long idle gaps restart the average.
            let blend = |old: f64| {
                if old == 0.0 || el > 3 * METER_WINDOW {
                    bps
                } else {
                    old * 0.5 + bps * 0.5
                }
            };
            m.any_bps = blend(m.any_bps);
            if !yielding {
                m.free_bps = blend(m.free_bps);
            }
            m.bytes = 0;
            m.window_start = now;
        }
    }

    /// Account for `n` bytes; sleeps as needed to keep the combined rate. Returns false if cancelled.
    pub async fn acquire(&self, n: usize, cancel: &CancellationToken) -> bool {
        self.meter(n);
        let rate = self.effective_rate();
        if rate == 0 {
            return !cancel.is_cancelled();
        }
        let wait = {
            let mut st = lock(&self.state);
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

    /// Simulates a link that delivers `link_bps`; returns throughput achieved over `dur`.
    async fn pump(l: &RateLimiter, link_bps: u64, dur: Duration) -> f64 {
        let c = CancellationToken::new();
        let chunk = 32 * 1024usize;
        let per_chunk = Duration::from_secs_f64(chunk as f64 / link_bps as f64);
        let t = Instant::now();
        let mut total = 0u64;
        while t.elapsed() < dur {
            tokio::time::sleep(per_chunk).await;
            l.acquire(chunk, &c).await;
            total += chunk as u64;
        }
        total as f64 / t.elapsed().as_secs_f64()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn download_limiter_yields_to_browsing() {
        let l = RateLimiter::default(); // unlimited
        assert_eq!(
            l.yield_for(Duration::from_secs(5), 0.75),
            None,
            "idle: nothing to yield"
        );
        // Downloads run at the link speed (~2 MiB/s here).
        let free = pump(&l, 2 << 20, Duration::from_millis(2500)).await;
        let measured = l.measured_bps() as f64;
        assert!(
            (measured / free - 1.0).abs() < 0.35,
            "measured {measured} vs {free}"
        );
        // UI activity: ~75% of the measured throughput for the next seconds.
        let rate = l.yield_for(Duration::from_millis(2500), 0.75).unwrap();
        assert!(l.yielding());
        let during = pump(&l, 2 << 20, Duration::from_millis(2000)).await;
        assert!(
            during < free * 0.88,
            "during {during} vs free {free} (yield rate {rate})"
        );
        assert!(during > free * 0.55, "during {during} vs free {free}");
        // Repeated activity doesn't compound below 75% of the unyielded measurement.
        let rate2 = l.yield_for(Duration::from_millis(300), 0.75).unwrap();
        assert!(rate2 as f64 > rate as f64 * 0.8, "{rate2} vs {rate}");
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!l.yielding());
        assert_eq!(l.effective_rate(), 0);
    }
}
