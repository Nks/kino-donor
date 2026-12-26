use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::shutdown::Stop;

const MIN_CHUNK: usize = 32 * 1024;
const MAX_CHUNK: usize = 256 * 1024;
const MIN_WAIT_SECONDS: f64 = 0.005;
const THROUGHPUT_WINDOW: Duration = Duration::from_secs(300);
const MIN_SAMPLE_BYTES: u64 = 1_048_576;
const MIN_SAMPLE_WALL: Duration = Duration::from_millis(50);

#[derive(Debug)]
struct Bucket {
    tokens: f64,
    last: Instant,
}

#[derive(Debug)]
struct RateInner {
    enabled: bool,
    rate_bps: f64,
    capacity: f64,
    bucket: Mutex<Bucket>,
}

#[derive(Debug, Clone)]
pub struct RateLimiter {
    inner: Arc<RateInner>,
}

impl RateLimiter {
    pub fn new(mbps: f64, enabled: bool) -> Self {
        let rate_bps = if mbps.is_finite() {
            (mbps * 1_000_000.0 / 8.0).max(0.0)
        } else {
            0.0
        };
        let enabled = enabled && rate_bps > 0.0;
        let capacity = if enabled {
            (rate_bps * 0.05).max(256.0 * 1024.0)
        } else {
            0.0
        };
        Self {
            inner: Arc::new(RateInner {
                enabled,
                rate_bps,
                capacity,
                bucket: Mutex::new(Bucket {
                    tokens: capacity,
                    last: Instant::now(),
                }),
            }),
        }
    }

    pub fn enabled(&self) -> bool {
        self.inner.enabled && self.inner.rate_bps > 0.0
    }

    pub fn rate_bps(&self) -> f64 {
        self.inner.rate_bps
    }

    pub fn chunk_size(&self) -> usize {
        if !self.enabled() {
            return MAX_CHUNK;
        }
        ((self.inner.rate_bps * 0.05) as usize).clamp(MIN_CHUNK, MAX_CHUNK)
    }

    pub fn consume(&self, n: usize, stop: &Stop) -> f64 {
        if !self.enabled() || n == 0 {
            return 0.0;
        }
        let mut slept = 0.0;
        let mut remaining = n;
        let step_cap = (self.inner.capacity as usize).max(MIN_CHUNK);
        while remaining > 0 {
            if stop.is_set() {
                break;
            }
            let chunk = remaining.min(step_cap);
            let wait_seconds = {
                let mut bucket = lock(&self.inner.bucket);
                let now = Instant::now();
                let elapsed = now.saturating_duration_since(bucket.last).as_secs_f64();
                bucket.tokens =
                    (bucket.tokens + elapsed * self.inner.rate_bps).min(self.inner.capacity);
                bucket.last = now;
                bucket.tokens -= chunk as f64;
                if bucket.tokens < 0.0 {
                    -bucket.tokens / self.inner.rate_bps
                } else {
                    0.0
                }
            };
            remaining -= chunk;
            if wait_seconds >= MIN_WAIT_SECONDS {
                let wait = duration_from_seconds(wait_seconds);
                let _ = stop.wait(wait);
                slept += wait_seconds;
            }
        }
        slept
    }
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    start: Instant,
    end: Instant,
    bytes: u64,
}

#[derive(Debug, Clone)]
pub struct Throughput {
    samples: Arc<Mutex<VecDeque<Sample>>>,
}

impl Throughput {
    pub fn new() -> Self {
        Self {
            samples: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    pub fn record<T>(&self, bytes: T, start: Instant, end: Instant)
    where
        T: TryInto<u64>,
    {
        let bytes = match bytes.try_into() {
            Ok(bytes) => bytes,
            Err(_) => return,
        };
        if bytes == 0 || end <= start {
            return;
        }
        let elapsed = end.saturating_duration_since(start);
        if elapsed < MIN_SAMPLE_WALL && bytes < MIN_SAMPLE_BYTES {
            return;
        }
        let mut samples = lock(&self.samples);
        if let Some(cutoff) = end.checked_sub(THROUGHPUT_WINDOW) {
            samples.retain(|sample| sample.end >= cutoff);
        }
        samples.push_back(Sample { start, end, bytes });
    }

    pub fn observed_mbps(&self) -> Option<f64> {
        self.observed_mbps_at(Instant::now())
    }

    pub fn observed_mbps_at(&self, now: Instant) -> Option<f64> {
        let (mut samples, total_bytes) = {
            let mut stored = lock(&self.samples);
            if let Some(cutoff) = now.checked_sub(THROUGHPUT_WINDOW) {
                stored.retain(|sample| sample.end >= cutoff);
            }
            let total_bytes = stored.iter().fold(0_u128, |total, sample| {
                total.saturating_add(u128::from(sample.bytes))
            });
            (stored.iter().copied().collect::<Vec<_>>(), total_bytes)
        };
        if samples.is_empty() || total_bytes < u128::from(MIN_SAMPLE_BYTES) {
            return None;
        }
        samples.sort_by(|left, right| left.start.cmp(&right.start));
        let mut intervals = samples.into_iter().map(|sample| (sample.start, sample.end));
        let (mut current_start, mut current_end) = intervals.next()?;
        let mut merged_wall = Duration::ZERO;
        for (start, end) in intervals {
            if start <= current_end {
                if end > current_end {
                    current_end = end;
                }
            } else {
                merged_wall = merged_wall
                    .saturating_add(current_end.saturating_duration_since(current_start));
                current_start = start;
                current_end = end;
            }
        }
        merged_wall =
            merged_wall.saturating_add(current_end.saturating_duration_since(current_start));
        let wall_seconds = merged_wall.as_secs_f64();
        if wall_seconds < MIN_SAMPLE_WALL.as_secs_f64() {
            return None;
        }
        let mbps = (total_bytes as f64 * 8.0) / (wall_seconds * 1_000_000.0);
        Some((mbps * 100.0).round() / 100.0)
    }
}

impl Default for Throughput {
    fn default() -> Self {
        Self::new()
    }
}

fn duration_from_seconds(seconds: f64) -> Duration {
    Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
