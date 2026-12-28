use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const STANDSTILL: Duration = Duration::from_secs(300);

/// Counts the steps of the scanner, so that another thread can see whether it goes on.
#[derive(Debug, Clone, Default)]
pub struct Progress(Arc<Steps>);

#[derive(Debug, Default)]
struct Steps {
    count: AtomicU64,
    at_work: AtomicBool,
}

impl Progress {
    pub fn step(&self) {
        self.0.count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_at_work(&self, at_work: bool) {
        self.0.at_work.store(at_work, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Turn {
    StandsStill,
    GoesOn,
}

#[derive(Debug)]
pub struct ProgressWatch {
    progress: Progress,
    limit: Duration,
    seen: u64,
    since: Instant,
    stands_still: bool,
}

impl ProgressWatch {
    pub fn new(progress: Progress, limit: Duration) -> Self {
        Self {
            progress,
            limit,
            seen: 0,
            since: Instant::now(),
            stands_still: false,
        }
    }

    /// Reports each standstill and its end once.
    pub fn look(&mut self) -> Option<Turn> {
        let Steps { count, at_work } = &*self.progress.0;
        let count = count.load(Ordering::Relaxed);
        if count != self.seen || !at_work.load(Ordering::Relaxed) {
            self.seen = count;
            self.since = Instant::now();
            return std::mem::take(&mut self.stands_still).then_some(Turn::GoesOn);
        }
        if self.stands_still || self.since.elapsed() < self.limit {
            return None;
        }
        self.stands_still = true;
        Some(Turn::StandsStill)
    }
}
