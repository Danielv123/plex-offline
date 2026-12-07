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
    /// The current window saw yielding (its throughput doesn't count as "free").
    window_yielded: bool,
}

struct Yield {
    until: Option<Instant>,
    rate: u64,
    /// Start of the current duty-cycle period (see `yield_budget`).
    period_start: Option<Instant>,
    /// At most `max` of yielding per `period`, so the unyielded throughput gets re-measured
    /// regularly even while the UI is constantly active.
    max: Duration,
    period: Duration,
}

/// Default yield duty cycle: at most 5 s of yielding per 20 s.
pub const YIELD_MAX: Duration = Duration::from_secs(5);
pub const YIELD_PERIOD: Duration = Duration::from_secs(20);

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
                window_yielded: false,
            }),
            yld: Mutex::new(Yield {
                until: None,
                rate: 0,
                period_start: None,
                max: YIELD_MAX,
                period: YIELD_PERIOD,
            }),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl RateLimiter {
    #[allow(dead_code)]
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

    /// Duty cycle for yielding: at most `max` per `period`.
    #[allow(dead_code)]
    pub fn set_yield_budget(&self, max: Duration, period: Duration) {
        let mut y = lock(&self.yld);
        y.max = max;
        y.period = period.max(max);
    }

    /// Cap the rate to `fraction` of the measured (non-yielding) throughput until `dur` from
    /// now. Extends an ongoing yield; never compounds (the base is the unyielded measurement).
    /// Yielding is limited to a duty cycle (`set_yield_budget`): once a period's budget is
    /// used up, requests are ignored until the next period, so downloads run at full speed in
    /// between and the free throughput is re-measured.
    /// Returns the yield rate, or None when there is nothing to slow down (idle / no budget).
    pub fn yield_for(&self, dur: Duration, fraction: f64) -> Option<u64> {
        let bps = self.measured_bps();
        if bps < 64 * 1024 {
            return None;
        }
        let rate = ((bps as f64 * fraction) as u64).max(32 * 1024);
        let now = Instant::now();
        let mut y = lock(&self.yld);
        let start = match y.period_start {
            Some(s) if now.duration_since(s) < y.period => s,
            _ => {
                y.period_start = Some(now);
                now
            }
        };
        let budget_end = start + y.max;
        if now >= budget_end {
            return None;
        }
        y.until = Some((now + dur).min(budget_end));
        y.rate = rate;
        Some(rate)
    }

    fn meter(&self, n: usize) {
        let yielding = self.yielding();
        let mut m = lock(&self.meter);
        let now = Instant::now();
        // After an idle gap, start a fresh window here rather than averaging over the gap
        // (which would badly underestimate the link), and restart the averages.
        if now.duration_since(m.last_activity) > METER_WINDOW {
            m.window_start = now;
            m.bytes = 0;
            m.window_yielded = false;
            m.any_bps = 0.0;
            m.free_bps = 0.0;
        }
        m.bytes += n as u64;
        m.last_activity = now;
        m.window_yielded |= yielding;
        let el = now.duration_since(m.window_start);
        if el >= METER_WINDOW {
            let bps = m.bytes as f64 / el.as_secs_f64();
            let blend = |old: f64| {
                if old == 0.0 {
                    bps
                } else {
                    old * 0.5 + bps * 0.5
                }
            };
            m.any_bps = blend(m.any_bps);
            // Only windows entirely free of yielding measure the link.
            if !m.window_yielded {
                m.free_bps = blend(m.free_bps);
            }
            m.bytes = 0;
            m.window_start = now;
            m.window_yielded = yielding;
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

    #[tokio::test(flavor = "multi_thread")]
    async fn download_limiter_yield_duty_cycle() {
        let l = RateLimiter::default();
        l.set_yield_budget(Duration::from_millis(300), Duration::from_millis(1500));
        pump(&l, 2 << 20, Duration::from_millis(1300)).await;
        let t0 = Instant::now();
        assert!(l.yield_for(Duration::from_secs(5), 0.75).is_some());
        assert!(l.yielding());
        tokio::time::sleep(Duration::from_millis(400)).await;
        // Budget for this period used up: a 5 s request still ends after 300 ms...
        assert!(!l.yielding());
        assert_eq!(l.effective_rate(), 0);
        // ...and further requests are ignored until the next period.
        assert!(l.yield_for(Duration::from_secs(5), 0.75).is_none());
        assert!(!l.yielding());
        tokio::time::sleep(Duration::from_millis(1500).saturating_sub(t0.elapsed())).await;
        // (After an idle gap a fresh measurement is needed first.)
        pump(&l, 2 << 20, Duration::from_millis(1100)).await;
        assert!(l.yield_for(Duration::from_secs(5), 0.75).is_some());
        assert!(l.yielding());
    }

    /// Constant UI activity (as with /api/status polling) must not cap downloads forever:
    /// yielding stays within its duty cycle and the free rate keeps being re-measured.
    #[tokio::test(flavor = "multi_thread")]
    async fn download_limiter_constant_ui_activity_keeps_throughput() {
        let l = std::sync::Arc::new(RateLimiter::default());
        l.set_yield_budget(Duration::from_millis(500), Duration::from_millis(2000));
        let link = 2u64 << 20;
        // What the simulated link actually achieves unthrottled (timer granularity varies).
        let base = pump(&l, link, Duration::from_millis(1500)).await;
        let stop = CancellationToken::new();
        let ui = {
            let (l, stop) = (l.clone(), stop.clone());
            tokio::spawn(async move {
                while !stop.is_cancelled() {
                    l.yield_for(Duration::from_secs(5), 0.75);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
        };
        let got = pump(&l, link, Duration::from_millis(6000)).await;
        stop.cancel();
        ui.await.unwrap();
        let free = l.measured_bps() as f64;
        // Without the duty cycle this would sit at <= 75% forever.
        assert!(got > base * 0.82, "throughput {got} of {base}");
        assert!(free > base * 0.7, "free rate re-measured: {free} of {base}");
    }

    /// The first window after an idle gap must not average over the gap.
    #[tokio::test(flavor = "multi_thread")]
    async fn download_limiter_meter_ignores_idle_gap() {
        let l = RateLimiter::default();
        let link = 2u64 << 20;
        let base = pump(&l, link, Duration::from_millis(1200)).await;
        tokio::time::sleep(Duration::from_millis(2500)).await;
        pump(&l, link, Duration::from_millis(1300)).await;
        let m = l.measured_bps() as f64;
        assert!(m > base * 0.75, "measured {m} vs unthrottled {base}");
    }
}
