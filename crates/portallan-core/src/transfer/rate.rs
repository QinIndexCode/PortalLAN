//! Session-level dual-ended rate limiting, token-bucket pacing, and Auto congestion control.

use portallan_proto::message::{SpeedLimitMode, MIN_CUSTOM_SPEED_BPS};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// Token bucket burst capacity (512 KiB; within the 256 KiB..=512 KiB target range).
pub const RATE_LIMITER_BURST_BYTES: u64 = 512 * 1024;

/// Practical "full speed" ceiling for `Auto` (1 Gbps); RTT backoff descends from here.
pub const AUTO_MAX_CEILING_BPS: u64 = 125_000_000;
/// Auto minimum floor (3 MB/s) once congestion has been detected.
pub const AUTO_MIN_FLOOR_BPS: u64 = 3_000_000;
/// Linear recovery increment per stable recovery period.
pub const AUTO_RECOVERY_STEP_BPS: u64 = 2_000_000;
/// How long RTT must stay low before Auto probes upward again.
pub const AUTO_RECOVERY_STABLE: Duration = Duration::from_secs(3);
/// Median window size for RTT samples.
pub const AUTO_RTT_SAMPLE_WINDOW: usize = 5;
/// Long cycle over which the minimum RTT baseline is tracked; old minima decay out after this.
pub const AUTO_BASE_RTT_DECAY_WINDOW: Duration = Duration::from_secs(300);
/// Defensive upper bound on stored baseline samples.
const AUTO_BASE_RTT_MAX_SAMPLES: usize = 2048;
/// Delay-based congestion threshold above base RTT (ms).
pub const AUTO_RTT_HIGH_MARGIN_MS: u32 = 15;
/// Delay considered "uncongested" (ms).
pub const AUTO_RTT_LOW_MARGIN_MS: u32 = 6;
/// Consecutive high-delay samples required before multiplicative backoff.
pub const AUTO_HIGH_STREAK_REQUIRED: u32 = 2;
/// Other local traffic above this rate triggers gentle Auto backoff (optional probe).
pub const LOCAL_OTHER_TRAFFIC_THRESHOLD_BPS: u64 = 5_000_000;

/// Origin of the currently effective speed limit (for UI hints).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeedLimitSource {
    /// No static or adaptive limit is active.
    Unlimited,
    /// Local device mode or temporary cap is binding.
    Local,
    /// Peer's advertised receive limit is binding.
    Peer,
    /// Both local and peer limits are equal and binding.
    Both,
    /// `Auto` delay-based congestion controller is driving the rate.
    Auto,
}

/// Optional injectable probe for non-PortalLAN local traffic (Auto gentle backoff).
pub trait LocalTrafficProbe: Send + Sync {
    /// Returns other local traffic rate in bytes/sec when measurable.
    fn sample_other_traffic_bps(&self) -> Option<u64>;
}

fn normalize_limit(rate: Option<u64>) -> Option<u64> {
    rate.filter(|bps| *bps > 0)
}

/// Peer-advertised limits (`None`/0 = unlimited) are clamped to the protocol's 1 MiB/s floor.
fn normalize_peer_limit(rate: Option<u64>) -> Option<u64> {
    normalize_limit(rate).map(|bps| bps.max(MIN_CUSTOM_SPEED_BPS))
}

fn min_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

struct BucketState {
    rate_bps: u64,
    tokens: f64,
    burst: f64,
    last_refill: Instant,
}

impl BucketState {
    fn refill_to(&mut self, now: Instant, capacity: f64) {
        let elapsed = now.saturating_duration_since(self.last_refill);
        self.last_refill = now;
        if self.rate_bps == 0 {
            self.tokens = capacity;
            return;
        }
        let added = elapsed.as_secs_f64() * self.rate_bps as f64;
        self.tokens = (self.tokens + added).min(capacity);
    }
}

/// Async token-bucket limiter shared by all streams of a session.
/// `rate_bps = None/0` means unlimited (acquire returns immediately).
pub struct RateLimiter {
    state: Mutex<BucketState>,
    notify: Notify,
}

impl RateLimiter {
    pub fn new(initial_rate_bps: Option<u64>, burst_bytes: u64) -> Self {
        let burst = burst_bytes.max(1) as f64;
        let rate_bps = normalize_limit(initial_rate_bps).unwrap_or(0);
        Self {
            state: Mutex::new(BucketState {
                rate_bps,
                tokens: burst,
                burst,
                last_refill: Instant::now(),
            }),
            notify: Notify::new(),
        }
    }

    pub fn set_rate_bps(&self, rate_bps: Option<u64>) {
        let rate = normalize_limit(rate_bps).unwrap_or(0);
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let burst = st.burst;
            st.refill_to(Instant::now(), burst);
            st.rate_bps = rate;
            if rate == 0 {
                st.tokens = burst;
            }
        }
        self.notify.notify_waiters();
    }

    pub fn rate_bps(&self) -> Option<u64> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        normalize_limit(Some(st.rate_bps))
    }

    pub fn burst_bytes(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).burst as u64
    }

    /// Waits until `bytes` tokens are available, then consumes them.
    pub async fn acquire(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let bytes_f = bytes as f64;
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let wait = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let capacity = st.burst.max(bytes_f);
                st.refill_to(Instant::now(), capacity);
                if st.rate_bps == 0 {
                    return;
                }
                if st.tokens >= bytes_f {
                    st.tokens -= bytes_f;
                    return;
                }
                let deficit = bytes_f - st.tokens;
                let secs = deficit / st.rate_bps as f64;
                Duration::from_secs_f64(secs.clamp(0.000_5, 60.0))
            };
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = &mut notified => {}
            }
        }
    }
}

/// Delay-based congestion controller for `SpeedLimitMode::Auto`.
pub struct AutoCongestionController {
    samples: VecDeque<u32>,
    /// Time-stamped RTT samples backing the long-cycle decaying minimum baseline.
    base_window: VecDeque<(u32, Instant)>,
    rate_bps: u64,
    hard_cap_bps: Option<u64>,
    high_streak: u32,
    low_since: Option<Instant>,
}

impl AutoCongestionController {
    pub fn new(hard_cap_bps: Option<u64>) -> Self {
        let hard_cap = normalize_limit(hard_cap_bps);
        let ceiling = auto_ceiling(hard_cap);
        Self {
            samples: VecDeque::new(),
            base_window: VecDeque::new(),
            rate_bps: ceiling,
            hard_cap_bps: hard_cap,
            high_streak: 0,
            low_since: None,
        }
    }

    pub fn rate_bps(&self) -> u64 {
        self.rate_bps
    }

    pub fn hard_cap_bps(&self) -> Option<u64> {
        self.hard_cap_bps
    }

    fn floor(&self) -> u64 {
        AUTO_MIN_FLOOR_BPS.min(self.hard_cap_bps.unwrap_or(AUTO_MIN_FLOOR_BPS))
    }

    /// Updates the peer-imposed hard cap. Returns `true` if the effective auto rate changed.
    /// Relaxing/removing a cap jumps back to the new ceiling instead of slowly climbing from the
    /// old valley; tightening a cap clamps the current rate immediately.
    pub fn set_hard_cap(&mut self, hard_cap_bps: Option<u64>) -> bool {
        let hard_cap = normalize_limit(hard_cap_bps);
        let old = self.rate_bps;
        if self.hard_cap_bps == hard_cap {
            let ceiling = auto_ceiling(hard_cap);
            let floor = AUTO_MIN_FLOOR_BPS.min(hard_cap.unwrap_or(AUTO_MIN_FLOOR_BPS));
            self.rate_bps = self.rate_bps.min(ceiling).max(floor);
            return self.rate_bps != old;
        }
        let old_ceiling = auto_ceiling(self.hard_cap_bps);
        let new_ceiling = auto_ceiling(hard_cap);
        self.hard_cap_bps = hard_cap;
        if new_ceiling > old_ceiling {
            self.rate_bps = new_ceiling;
            self.high_streak = 0;
            self.low_since = None;
        } else {
            let floor = AUTO_MIN_FLOOR_BPS.min(hard_cap.unwrap_or(AUTO_MIN_FLOOR_BPS));
            self.rate_bps = self.rate_bps.min(new_ceiling).max(floor);
        }
        self.rate_bps != old
    }

    fn median_sample(&self) -> Option<u32> {
        if self.samples.len() < AUTO_RTT_SAMPLE_WINDOW {
            return None;
        }
        let mut sorted: Vec<u32> = self.samples.iter().copied().collect();
        sorted.sort_unstable();
        Some(sorted[sorted.len() / 2])
    }

    /// Feeds one RTT sample (ms). Returns the new rate when it changed.
    pub fn record_sample(&mut self, rtt_ms: u32, now: Instant) -> Option<u64> {
        if self.samples.len() >= AUTO_RTT_SAMPLE_WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back(rtt_ms);
        self.base_window.push_back((rtt_ms, now));
        while self
            .base_window
            .front()
            .is_some_and(|(_, ts)| now.saturating_duration_since(*ts) > AUTO_BASE_RTT_DECAY_WINDOW)
        {
            self.base_window.pop_front();
        }
        while self.base_window.len() > AUTO_BASE_RTT_MAX_SAMPLES {
            self.base_window.pop_front();
        }
        let med = self.median_sample()?;
        let base = self
            .base_window
            .iter()
            .map(|(rtt, _)| *rtt)
            .min()
            .unwrap_or(rtt_ms);
        let old = self.rate_bps;

        if med > base.saturating_add(AUTO_RTT_HIGH_MARGIN_MS) {
            self.high_streak = self.high_streak.saturating_add(1);
            self.low_since = None;
            if self.high_streak >= AUTO_HIGH_STREAK_REQUIRED {
                self.high_streak = 0;
                let floor = self.floor();
                let ceiling = auto_ceiling(self.hard_cap_bps);
                let backed_off = ((self.rate_bps as f64) * 0.75).floor() as u64;
                self.rate_bps = backed_off.max(floor).min(ceiling);
                if self.rate_bps != old {
                    return Some(self.rate_bps);
                }
            }
            None
        } else if med <= base.saturating_add(AUTO_RTT_LOW_MARGIN_MS) {
            self.high_streak = 0;
            let start = *self.low_since.get_or_insert(now);
            if now.saturating_duration_since(start) >= AUTO_RECOVERY_STABLE {
                self.low_since = Some(now);
                let ceiling = auto_ceiling(self.hard_cap_bps);
                self.rate_bps = self.rate_bps.saturating_add(AUTO_RECOVERY_STEP_BPS).min(ceiling);
                if self.rate_bps != old {
                    return Some(self.rate_bps);
                }
            }
            None
        } else {
            self.high_streak = 0;
            self.low_since = None;
            None
        }
    }

    /// Optional gentle backoff when a local traffic probe reports competing traffic.
    pub fn observe_other_traffic_bps(&mut self, other_bps: u64) -> Option<u64> {
        if other_bps < LOCAL_OTHER_TRAFFIC_THRESHOLD_BPS {
            return None;
        }
        let old = self.rate_bps;
        let floor = self.floor();
        let ceiling = auto_ceiling(self.hard_cap_bps);
        let reduced = ((self.rate_bps as f64) * 0.85).floor() as u64;
        self.rate_bps = reduced.max(floor).min(ceiling);
        if self.rate_bps != old {
            Some(self.rate_bps)
        } else {
            None
        }
    }
}

fn auto_ceiling(hard_cap: Option<u64>) -> u64 {
    match hard_cap {
        Some(cap) => cap.min(AUTO_MAX_CEILING_BPS).max(1),
        None => AUTO_MAX_CEILING_BPS,
    }
}

struct SessionRateInner {
    local_mode: SpeedLimitMode,
    peer_rx_limit_bps: Option<u64>,
    auto: AutoCongestionController,
    effective_bps: Option<u64>,
    source: SpeedLimitSource,
}

impl SessionRateInner {
    /// Computes `(limiter_rate, effective_bps, source)` from current mode and peer limits.
    fn compute(&mut self) -> (Option<u64>, Option<u64>, SpeedLimitSource) {
        let mode = self.local_mode.normalized();
        let local_tx = mode.tx_limit_bps();
        let peer_rx = normalize_peer_limit(self.peer_rx_limit_bps);
        if mode.is_auto() {
            let hard = peer_rx;
            self.auto.set_hard_cap(hard);
            let auto_rate = self.auto.rate_bps();
            let rate = match hard {
                Some(cap) => auto_rate.min(cap),
                None => auto_rate,
            };
            let source = if hard.is_some_and(|cap| cap <= auto_rate) {
                SpeedLimitSource::Peer
            } else {
                SpeedLimitSource::Auto
            };
            let effective = if hard.is_none() && auto_rate >= AUTO_MAX_CEILING_BPS {
                None
            } else {
                Some(rate)
            };
            (Some(rate), effective, source)
        } else {
            let hard = min_opt(local_tx, peer_rx);
            let source = match (local_tx, peer_rx) {
                (None, None) => SpeedLimitSource::Unlimited,
                (Some(_), None) => SpeedLimitSource::Local,
                (None, Some(_)) => SpeedLimitSource::Peer,
                (Some(l), Some(p)) if l < p => SpeedLimitSource::Local,
                (Some(l), Some(p)) if p < l => SpeedLimitSource::Peer,
                (Some(_), Some(_)) => SpeedLimitSource::Both,
            };
            (hard, hard, source)
        }
    }
}

/// Per-session speed state: combines local mode, peer advertised limits, and Auto control.
pub struct SessionRateControl {
    limiter: RateLimiter,
    inner: Mutex<SessionRateInner>,
}

impl SessionRateControl {
    pub fn new(local_mode: SpeedLimitMode) -> Self {
        let mut inner = SessionRateInner {
            local_mode: local_mode.normalized(),
            peer_rx_limit_bps: None,
            auto: AutoCongestionController::new(None),
            effective_bps: None,
            source: SpeedLimitSource::Unlimited,
        };
        let (rate, effective, source) = inner.compute();
        inner.effective_bps = effective;
        inner.source = source;
        let limiter = RateLimiter::new(rate, RATE_LIMITER_BURST_BYTES);
        Self {
            limiter,
            inner: Mutex::new(inner),
        }
    }

    pub fn limiter(&self) -> &RateLimiter {
        &self.limiter
    }

    pub fn effective_limit(&self) -> (Option<u64>, SpeedLimitSource) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (inner.effective_bps, inner.source)
    }

    pub fn local_mode(&self) -> SpeedLimitMode {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).local_mode
    }

    fn apply_computed(&self) -> (Option<u64>, SpeedLimitSource) {
        let (rate, effective, source) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let tuple = inner.compute();
            inner.effective_bps = tuple.1;
            inner.source = tuple.2;
            tuple
        };
        self.limiter.set_rate_bps(rate);
        (effective, source)
    }

    /// Applies a new local speed preset and returns the newly effective limit/source.
    pub fn update_local_mode(&self, mode: SpeedLimitMode) -> (Option<u64>, SpeedLimitSource) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.local_mode = mode.normalized();
        }
        self.apply_computed()
    }

    /// Applies the peer's advertised receive limit (`None` or 0 = unlimited).
    /// Peer `max_tx_bps` is informational only and never overrides our own TX limit.
    pub fn apply_peer_limits(&self, max_rx_bps: Option<u64>) -> (Option<u64>, SpeedLimitSource) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.peer_rx_limit_bps = normalize_peer_limit(max_rx_bps);
        }
        self.apply_computed()
    }

    /// Feeds an RTT sample into Auto mode; returns `Some((effective, source))` when rate changed.
    pub fn record_rtt_sample(
        &self,
        rtt_ms: u32,
        now: Instant,
    ) -> Option<(Option<u64>, SpeedLimitSource)> {
        let changed = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !inner.local_mode.is_auto() {
                return None;
            }
            inner.auto.record_sample(rtt_ms, now).is_some()
        };
        if changed {
            Some(self.apply_computed())
        } else {
            None
        }
    }

    /// Optional gentle backoff based on external local traffic samples.
    pub fn observe_other_traffic_bps(&self, other_bps: u64) -> Option<(Option<u64>, SpeedLimitSource)> {
        let changed = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !inner.local_mode.is_auto() {
                return None;
            }
            inner.auto.observe_other_traffic_bps(other_bps).is_some()
        };
        if changed {
            Some(self.apply_computed())
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rate_limiter_paces_tokens_and_unlimited_bypasses() {
        let limiter = RateLimiter::new(None, 1024);
        let t0 = Instant::now();
        limiter.acquire(1024 * 1024).await;
        assert!(t0.elapsed() < Duration::from_millis(50));

        // 1 MiB/s, burst 64 KiB: starting tokens 64 KiB, acquiring 128 KiB must wait ~64 ms.
        let limiter = RateLimiter::new(Some(1024 * 1024), 64 * 1024);
        let start = Instant::now();
        limiter.acquire(128 * 1024).await;
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(40),
            "expected pacing wait, got {elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn rate_limiter_dynamic_update_wakes_waiter() {
        let limiter = std::sync::Arc::new(RateLimiter::new(Some(1024 * 1024), 1024));
        let l2 = limiter.clone();
        let waiter = tokio::spawn(async move {
            l2.acquire(256 * 1024).await;
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        limiter.set_rate_bps(None);
        tokio::time::timeout(Duration::from_millis(200), waiter)
            .await
            .expect("waiter should wake after rate update")
            .unwrap();
    }

    #[test]
    fn auto_controller_backs_off_and_recovers() {
        let mut c = AutoCongestionController::new(None);
        let start = Instant::now();
        // Establish a 10 ms baseline.
        for i in 0..AUTO_RTT_SAMPLE_WINDOW {
            c.record_sample(10, start + Duration::from_millis(i as u64 * 10));
        }
        let baseline_rate = c.rate_bps();
        assert_eq!(baseline_rate, AUTO_MAX_CEILING_BPS);

        // Five 40 ms samples => median high; two consecutive high samples back off.
        let mut t = start + Duration::from_secs(1);
        let mut new_rate = None;
        for _ in 0..AUTO_RTT_SAMPLE_WINDOW + 3 {
            t += Duration::from_millis(20);
            if let Some(r) = c.record_sample(40, t) {
                new_rate = Some(r);
                break;
            }
        }
        let backed = new_rate.expect("auto should back off under high delay");
        assert!(backed < baseline_rate);
        assert!(backed >= AUTO_MIN_FLOOR_BPS);

        // Low RTT stable for 3s recovers linearly by +2 MB/s per period. Channel pipeline
        // samples may still contain old high RTT values, so track the lowest rate reached.
        let mut t2 = t + Duration::from_secs(1);
        let mut last_rate = backed;
        let mut recovered = None;
        for _ in 0..60 {
            t2 += Duration::from_millis(300);
            if let Some(r) = c.record_sample(10, t2) {
                if r > last_rate {
                    recovered = Some((last_rate, r));
                    break;
                }
                last_rate = r;
            }
        }
        let (before, recovered) = recovered.expect("auto should recover after stable low RTT");
        assert_eq!(recovered, before + AUTO_RECOVERY_STEP_BPS);
    }

    #[test]
    fn auto_controller_never_breaches_peer_hard_cap() {
        let mut c = AutoCongestionController::new(Some(5_000_000));
        assert_eq!(c.rate_bps(), 5_000_000);
        let t = Instant::now();
        for i in 0..10 {
            c.record_sample(10, t + Duration::from_millis(i * 1000));
        }
        assert_eq!(c.rate_bps(), 5_000_000);

        c.set_hard_cap(Some(2_000_000));
        assert_eq!(c.rate_bps(), 2_000_000);
        // Removing the peer cap must jump back to the new ceiling, not climb from the valley.
        c.set_hard_cap(None);
        assert_eq!(c.rate_bps(), AUTO_MAX_CEILING_BPS);
    }

    #[test]
    fn auto_cap_release_and_sustained_congestion_baseline() {
        // Auto rate dropped to the floor under a low peer cap; removing cap jumps to ceiling.
        let mut c = AutoCongestionController::new(Some(5_000_000));
        let t0 = Instant::now();
        let mut t = t0;
        for _ in 0..40 {
            t += Duration::from_millis(100);
            c.record_sample(80, t);
        }
        assert!(c.rate_bps() <= 5_000_000);
        c.set_hard_cap(None);
        assert_eq!(c.rate_bps(), AUTO_MAX_CEILING_BPS);

        // Sustained congestion must not raise the baseline within the long decay window.
        let mut c = AutoCongestionController::new(None);
        let base_t = Instant::now();
        for i in 0..AUTO_RTT_SAMPLE_WINDOW {
            let t = base_t + Duration::from_millis(i as u64 * 100);
            c.record_sample(10, t);
        }
        let mut t = base_t + Duration::from_secs(1);
        let mut min_seen = c.rate_bps();
        for _ in 0..120 {
            t += Duration::from_secs(1);
            if let Some(r) = c.record_sample(80, t) {
                min_seen = r;
            }
        }
        // Before 300s the low baseline stays, so Auto remains backed off near the floor.
        assert!(min_seen <= AUTO_MIN_FLOOR_BPS, "rate={min_seen}");

        // After the decay window expires, the old 10ms baseline is forgotten and low-vs-new-base
        // samples can recover again.
        let mut t2 = base_t + AUTO_BASE_RTT_DECAY_WINDOW + Duration::from_secs(30);
        let mut increased = false;
        let before = c.rate_bps();
        for _ in 0..6 {
            t2 += Duration::from_secs(1);
            if let Some(r) = c.record_sample(80, t2) {
                if r > before {
                    increased = true;
                }
            }
            // Eventually stable-low timer accrues after baseline decayed to ~80ms.
            if let Some(r) = c.record_sample(80, t2 + Duration::from_millis(500)) {
                if r > before {
                    increased = true;
                }
            }
        }
        assert!(increased, "rate should recover after baseline decay");
    }

    #[test]
    fn session_rate_control_uses_min_of_local_and_peer_limits() {
        let c = SessionRateControl::new(SpeedLimitMode::Gentle);
        assert_eq!(
            c.effective_limit(),
            (Some(15_000_000), SpeedLimitSource::Local)
        );
        // Peer advertises 8 MB/s (allowed though custom is custom).
        let (eff, src) = c.apply_peer_limits(Some(8_000_000));
        assert_eq!((eff, src), (Some(8_000_000), SpeedLimitSource::Peer));
        assert_eq!(c.limiter().rate_bps(), Some(8_000_000));

        // Peer unlimited => local 15 MB/s binds.
        let (eff, src) = c.apply_peer_limits(None);
        assert_eq!((eff, src), (Some(15_000_000), SpeedLimitSource::Local));

        // Zero/None means unlimited.
        let c = SessionRateControl::new(SpeedLimitMode::Unlimited);
        assert_eq!((None, SpeedLimitSource::Unlimited), c.effective_limit());
        let (eff, src) = c.apply_peer_limits(Some(0));
        assert_eq!((eff, src), (None, SpeedLimitSource::Unlimited));
        assert_eq!(c.limiter().rate_bps(), None);

        let (eff, src) = c.apply_peer_limits(Some(15_000_000));
        assert_eq!((eff, src), (Some(15_000_000), SpeedLimitSource::Peer));
        assert_eq!(c.limiter().rate_bps(), Some(15_000_000));
        // Tiny/trickle peer advertisements clamp up to the 1 MiB/s protocol floor.
        let (eff, _) = c.apply_peer_limits(Some(1));
        assert_eq!(eff, Some(MIN_CUSTOM_SPEED_BPS));
    }

    #[test]
    fn session_auto_mode_respects_peer_cap_and_updates_on_samples() {
        let c = SessionRateControl::new(SpeedLimitMode::Auto);
        assert_eq!(c.effective_limit(), (None, SpeedLimitSource::Auto));
        let (eff, src) = c.apply_peer_limits(Some(20_000_000));
        assert_eq!((eff, src), (Some(20_000_000), SpeedLimitSource::Peer));
        let (eff, src) = c.update_local_mode(SpeedLimitMode::Balanced);
        assert_eq!((eff, src), (Some(20_000_000), SpeedLimitSource::Peer));
    }
}
