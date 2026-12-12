//! The retry policy (#48): when a failed request is tried again, how long to wait first, and
//! when to give up. Every value is a starting value to tune by measurement, not a requirement
//! (PO decision on #48, from report section 5.5 and V1's settings).
//!
//! - **Inside a download:** a failed request is retried under a new lease after an exponential
//!   wait with full jitter (a random wait between zero and the doubled value). A server that
//!   throttles is given at least what it asks for in `Retry-After`. When it doesn't say, the wait
//!   starts at [`RetryPolicy::first_throttled_wait`] and doubles up to
//!   [`RetryPolicy::throttled_wait`] (#652).
//! - **Bounded:** a download gives up after [`RetryPolicy::failures_in_a_row`] failures with no new
//!   byte in between. A permanent failure is never retried.
//! - **The whole download:** one that still fails is started again, at most
//!   [`RetryPolicy::download_retries`] times (V1's `app_retries`), after V1's waits.

use std::time::Duration;

use velocity_child::supervisor::doubled;
use velocity_core::domain::FailureClass;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    /// The first wait after a transient failure, doubled after each one in a row.
    pub first_wait: Duration,
    /// The longest wait after a transient failure.
    pub max_wait: Duration,
    /// The wait after a first `429` or `503` that gives no `Retry-After`, doubled after each
    /// one in a row up to [`Self::throttled_wait`] (#652).
    pub first_throttled_wait: Duration,
    /// The longest wait after a `429` or `503` that gives no `Retry-After`, and the first wait
    /// before trying a server again that refuses this computer after throttling it (#247).
    pub throttled_wait: Duration,
    /// The longest `Retry-After` honoured; a longer one is cut to this.
    pub max_retry_after: Duration,
    /// Failures in a row, with no new byte in between, after which the download fails.
    pub failures_in_a_row: u32,
    /// No byte from the network for this long: the download shows Stalled.
    pub stalled_after: Duration,
    /// No byte from the network on a request for this long: the request is reset and retried.
    pub reset_after: Duration,
    /// The least a request must bring, in bytes per second over [`Self::stalled_after`], to count
    /// as moving (#292). One that brings less is silent for [`Self::stalled_after`] and
    /// [`Self::reset_after`], however often a few bytes arrive. Not while a speed limit holds the
    /// request back: then any byte counts.
    pub least_rate_bps: u64,
    /// How many times a failed download is started again.
    pub download_retries: u32,
    /// The wait before the first restart of a failed download, doubled after each one.
    pub first_download_wait: Duration,
    /// The same after a throttled failure.
    pub first_throttled_download_wait: Duration,
    /// The longest wait before a restart.
    pub max_download_wait: Duration,
    /// How long a download that fails for network trouble keeps being started again after its
    /// [`Self::download_retries`], counted from when it last got a byte (#317).
    pub ride_out: Duration,
}

impl RetryPolicy {
    /// The starting values (PO decision on #48).
    pub const DEFAULT: RetryPolicy = RetryPolicy {
        first_wait: Duration::from_secs(1),
        max_wait: Duration::from_secs(60),
        // A server that caps transfers at once frees a place in seconds; one that blocks quick
        // refusals (proof.ovh.net: 6 to 9 in a few seconds, #247) sees 4 in 75 s (PO decision on
        // #652).
        first_throttled_wait: Duration::from_secs(5),
        throttled_wait: Duration::from_secs(60),
        max_retry_after: Duration::from_secs(600),
        failures_in_a_row: 5,
        stalled_after: Duration::from_secs(15),
        reset_after: Duration::from_secs(30),
        // V1's `lowest_speed_limit_kib` floor, 1 KiB/s: 15 KiB in 15 s (PO decision on #257). A
        // starting value, not a measurement.
        least_rate_bps: 1024,
        download_retries: 2,
        first_download_wait: Duration::from_secs(5),
        first_throttled_download_wait: Duration::from_secs(60),
        max_download_wait: Duration::from_secs(15 * 60),
        // A Wi-Fi drop, a router restart or waking from sleep (PO decision on #317).
        ride_out: Duration::from_secs(5 * 60),
    };

    /// The wait before retrying after failure number `failures` in a row (from 1), or `None` when
    /// the download should give up. `retry_after` is what the server asked for, if anything.
    pub fn wait(
        &self,
        class: FailureClass,
        failures: u32,
        retry_after: Option<Duration>,
        rng: &mut fastrand::Rng,
    ) -> Option<Duration> {
        if class == FailureClass::Permanent || failures >= self.failures_in_a_row {
            return None;
        }
        let bound = doubled(self.first_wait, failures).min(self.max_wait);
        // Full jitter: anywhere from zero to the bound, so clients that failed together don't
        // come back together.
        let jittered = Duration::from_nanos(rng.u64(..=bound.as_nanos() as u64));
        Some(match class {
            FailureClass::Throttled => retry_after
                .map_or_else(
                    || doubled(self.first_throttled_wait, failures).min(self.throttled_wait),
                    |asked| asked.min(self.max_retry_after),
                )
                .max(jittered),
            _ => jittered,
        })
    }

    /// [`Self::download_wait`], but a throttling server's own `Retry-After`, when its last answer
    /// gave one, is waited instead of the policy's (#597, RFC 9110 §10.2.3), at most
    /// [`Self::max_retry_after`].
    pub fn restart_wait(
        &self,
        class: FailureClass,
        attempt: u32,
        failing_for: Duration,
        asked: Option<Duration>,
    ) -> Option<Duration> {
        let wait = self.download_wait(class, attempt, failing_for)?;
        Some(match (class, asked) {
            (FailureClass::Throttled, Some(asked)) => asked.min(self.max_retry_after),
            _ => wait,
        })
    }

    /// Every try a download makes before it stays failed: [`Self::failures_in_a_row`] in each of
    /// its first start and [`Self::download_retries`] restarts.
    pub fn tries(&self) -> u32 {
        self.failures_in_a_row
            .saturating_mul(self.download_retries.saturating_add(1))
    }

    /// What a wait says comes next: try number `next` (from 1) of [`Self::tries`], one count
    /// across the starts (PO decision on #597); past them, the ride-out (#317).
    pub fn next_try(&self, next: u32) -> String {
        let tries = self.tries();
        if next <= tries {
            format!("Trying again ({next} of {tries}).")
        } else {
            let minutes = self.ride_out.as_secs().div_ceil(60);
            let unit = if minutes == 1 { "minute" } else { "minutes" };
            format!("Retrying automatically for up to {minutes} {unit}.")
        }
    }

    /// The wait before restart number `attempt` (from 1) of a download that failed with `class`
    /// and has had no new byte for `failing_for`, or `None` when it stays failed. Network trouble
    /// is ridden out for [`Self::ride_out`], trying at least every [`Self::max_wait`] (#317).
    pub fn download_wait(
        &self,
        class: FailureClass,
        attempt: u32,
        failing_for: Duration,
    ) -> Option<Duration> {
        let first = match class {
            FailureClass::Permanent => return None,
            FailureClass::Throttled => self.first_throttled_download_wait,
            FailureClass::Transient => self.first_download_wait,
        };
        let wait = doubled(first, attempt).min(self.max_download_wait);
        if attempt <= self.download_retries {
            Some(wait)
        } else if class == FailureClass::Transient && failing_for < self.ride_out {
            Some(wait.min(self.max_wait))
        } else {
            None
        }
    }
}

/// The connections a download keeps after a server throttled it: half, no more than the
/// `serving` requests the server was still answering (#247), and at least one.
pub fn after_throttling(connections: u32, serving: u32) -> u32 {
    (connections / 2).min(serving).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use FailureClass::{Permanent, Throttled, Transient};

    const P: RetryPolicy = RetryPolicy::DEFAULT;

    /// A seeded generator, with the seed in any failure message (`.claude/rules/testing.md`).
    fn rng() -> (fastrand::Rng, u64) {
        let seed = fastrand::u64(..);
        (fastrand::Rng::with_seed(seed), seed)
    }

    #[test]
    fn a_restart_waits_what_a_throttling_server_asked() {
        // #597: a 503 with `Retry-After: 20` was waited 60 s between starts.
        let asked = Some(Duration::from_secs(20));
        assert_eq!(P.restart_wait(Throttled, 1, Duration::ZERO, asked), asked);
        assert_eq!(
            P.restart_wait(
                Throttled,
                1,
                Duration::ZERO,
                Some(Duration::from_secs(3600))
            ),
            Some(P.max_retry_after)
        );
        assert_eq!(
            P.restart_wait(Throttled, 1, Duration::ZERO, None),
            P.download_wait(Throttled, 1, Duration::ZERO)
        );
        // Only a throttle's wait is the server's; the budget stays the policy's.
        assert_eq!(
            P.restart_wait(Transient, 1, Duration::ZERO, asked),
            P.download_wait(Transient, 1, Duration::ZERO)
        );
        assert_eq!(P.restart_wait(Throttled, 3, Duration::ZERO, asked), None);
    }

    #[test]
    fn transient_waits_spread_up_to_a_doubling_bound() {
        let (mut rng, seed) = rng();
        for failures in 1..P.failures_in_a_row {
            let bound = (P.first_wait * 2u32.pow(failures - 1)).min(P.max_wait);
            let waits: Vec<Duration> = (0..2000)
                .map(|_| {
                    P.wait(Transient, failures, None, &mut rng)
                        .expect("a retry")
                })
                .collect();
            let (low, high) = (waits.iter().min().unwrap(), waits.iter().max().unwrap());
            assert!(
                *high <= bound,
                "seed {seed}, failure {failures}: {high:?} > {bound:?}"
            );
            // Full jitter: the waits cover the whole range, not just near the bound.
            assert!(
                *low < bound / 10,
                "seed {seed}, failure {failures}: {low:?}"
            );
            assert!(
                *high > bound * 9 / 10,
                "seed {seed}, failure {failures}: {high:?}"
            );
        }
    }

    #[test]
    fn the_wait_never_passes_its_cap() {
        let (mut rng, seed) = rng();
        let p = RetryPolicy {
            failures_in_a_row: 1000,
            ..P
        };
        for failures in [10, 64, 999] {
            let wait = p
                .wait(Transient, failures, None, &mut rng)
                .expect("a retry");
            assert!(
                wait <= p.max_wait,
                "seed {seed}, failure {failures}: {wait:?}"
            );
        }
    }

    #[test]
    fn a_throttling_server_gets_at_least_what_it_asked_for_up_to_the_cap() {
        let (mut rng, seed) = rng();
        for _ in 0..200 {
            let asked = Duration::from_secs(5);
            let wait = P.wait(Throttled, 1, Some(asked), &mut rng).unwrap();
            assert!(wait >= asked, "seed {seed}: {wait:?}");
            let wait = P.wait(Throttled, 1, None, &mut rng).unwrap();
            assert!(wait >= P.first_throttled_wait, "seed {seed}: {wait:?}");
            let wait = P
                .wait(Throttled, 1, Some(Duration::from_secs(86_400)), &mut rng)
                .unwrap();
            assert_eq!(wait, P.max_retry_after, "seed {seed}");
        }
    }

    #[test]
    fn a_throttle_that_names_no_wait_starts_short_and_doubles_to_a_minute() {
        // #652 (PO decision): a 429 with no Retry-After from a server that only caps transfers at
        // once cost a 100 MB download 60 s. Now 5 s, then 10, 20 and 40, never past 60.
        let (mut rng, seed) = rng();
        let p = RetryPolicy {
            failures_in_a_row: 10,
            ..P
        };
        // The jitter after failure n is at most 2^(n-1) s, always less than this wait.
        for (failures, secs) in [(1, 5), (2, 10), (3, 20), (4, 40), (5, 60), (9, 60)] {
            for _ in 0..200 {
                let wait = p.wait(Throttled, failures, None, &mut rng).unwrap();
                assert_eq!(
                    wait,
                    Duration::from_secs(secs),
                    "seed {seed}, failure {failures}"
                );
            }
        }
    }

    #[test]
    fn retries_are_bounded_and_never_follow_a_permanent_failure() {
        let (mut rng, _) = rng();
        assert!(P
            .wait(Transient, P.failures_in_a_row - 1, None, &mut rng)
            .is_some());
        assert_eq!(P.wait(Transient, P.failures_in_a_row, None, &mut rng), None);
        assert_eq!(P.wait(Throttled, P.failures_in_a_row, None, &mut rng), None);
        assert_eq!(P.wait(Permanent, 1, None, &mut rng), None);
    }

    #[test]
    fn a_failed_download_is_restarted_twice_with_v1s_waits() {
        // Failing for the whole ride-out already: only the counted restarts are left (#317).
        let secs = |class, attempt| {
            P.download_wait(class, attempt, P.ride_out)
                .map(|d| d.as_secs())
        };
        assert_eq!(
            (secs(Transient, 1), secs(Transient, 2)),
            (Some(5), Some(10))
        );
        assert_eq!(
            (secs(Throttled, 1), secs(Throttled, 2)),
            (Some(60), Some(120))
        );
        assert_eq!(secs(Transient, 3), None);
        assert_eq!(secs(Permanent, 1), None);
        let many = RetryPolicy {
            download_retries: 20,
            ..P
        };
        assert_eq!(
            many.download_wait(Throttled, 20, P.ride_out),
            Some(P.max_download_wait)
        );
    }

    #[test]
    fn a_network_failure_keeps_restarting_for_about_five_minutes() {
        // #317 (PO decision): a minute without network failed a download after its 2 restarts.
        assert_eq!(P.ride_out, Duration::from_secs(5 * 60));
        let secs = |attempt, failing: u64| {
            P.download_wait(Transient, attempt, Duration::from_secs(failing))
                .map(|d| d.as_secs())
        };
        assert_eq!(secs(3, 60), Some(20));
        // Never more than a minute between tries, so a network that is back is noticed soon.
        assert_eq!(secs(6, 200), Some(60));
        assert_eq!(secs(6, 300), None, "the ride-out is over");
        // Only network trouble is ridden out: a throttling server isn't asked more often.
        assert_eq!(P.download_wait(Throttled, 3, Duration::ZERO), None);
        assert_eq!(P.download_wait(Permanent, 1, Duration::ZERO), None);
    }

    #[test]
    fn throttling_halves_the_connections_down_to_one() {
        assert_eq!(after_throttling(8, u32::MAX), 4);
        assert_eq!(after_throttling(3, u32::MAX), 1);
        assert_eq!(after_throttling(1, u32::MAX), 1);
    }

    #[test]
    fn throttling_keeps_no_more_than_the_server_was_serving() {
        // proof.ovh.net serves one request and refuses the rest (#247).
        assert_eq!(after_throttling(8, 1), 1);
        assert_eq!(after_throttling(8, 3), 3);
        assert_eq!(after_throttling(8, 0), 1);
    }
}
