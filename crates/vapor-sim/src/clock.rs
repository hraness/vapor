//! Deterministic virtual clock for Vapor DST simulations.

use std::sync::atomic::{AtomicU64, Ordering};
use vapor_core::Clock;

/// Deterministic virtual clock implementing [`vapor_core::Clock`].
#[derive(Debug)]
pub struct SimClock {
    now_secs: AtomicU64,
}

impl SimClock {
    /// Default starting Unix timestamp used by simulations (2023-11-14T22:13:20Z).
    pub const DEFAULT_START_SECS: u64 = 1_700_000_000;

    /// Creates a new `SimClock` initialized to `start_secs`.
    #[must_use]
    pub const fn new(start_secs: u64) -> Self {
        Self {
            now_secs: AtomicU64::new(start_secs),
        }
    }

    /// Returns the current virtual time in seconds.
    #[must_use]
    pub fn now_secs(&self) -> u64 {
        self.now_secs.load(Ordering::Relaxed)
    }

    /// Advances virtual time by `delta` seconds (saturating at `u64::MAX`) and
    /// returns the new timestamp.
    pub fn advance_secs(&self, delta: u64) -> u64 {
        let mut current = self.now_secs.load(Ordering::Relaxed);
        loop {
            let next = current.saturating_add(delta);
            match self.now_secs.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => current = actual,
            }
        }
    }

    /// Sets virtual time to an exact timestamp.
    pub fn set_secs(&self, secs: u64) {
        self.now_secs.store(secs, Ordering::Relaxed);
    }
}

impl Default for SimClock {
    fn default() -> Self {
        Self::new(Self::DEFAULT_START_SECS)
    }
}

impl Clone for SimClock {
    fn clone(&self) -> Self {
        Self::new(self.now_secs())
    }
}

impl Clock for SimClock {
    fn now_secs(&self) -> u64 {
        SimClock::now_secs(self)
    }
}
