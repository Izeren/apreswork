// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

pub trait ClockProvider: Send + Sync {
    fn now(&self) -> DateTime<Utc>;

    /// Monotonic time, for durations and deadlines.
    fn instant(&self) -> Instant;

    /// Time from `started` to [`Self::instant`]; zero if `started` is later.
    fn elapsed_since(&self, started: Instant) -> Duration {
        self.instant().saturating_duration_since(started)
    }
}

/// The system clocks, behind the [`ClockProvider`] seam.
#[derive(Debug, Clone, Copy)]
pub struct SystemClock;

impl ClockProvider for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn instant(&self) -> Instant {
        Instant::now()
    }
}
