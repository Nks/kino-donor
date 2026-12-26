use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Debug)]
struct Count {
    available: usize,
    in_use: usize,
}

#[derive(Debug)]
struct Semaphore {
    count: Mutex<Count>,
    changed: Condvar,
}

#[derive(Debug, Clone)]
pub struct Permits {
    semaphore: Arc<Semaphore>,
}

#[derive(Debug)]
pub struct Permit {
    semaphore: Arc<Semaphore>,
}

impl Permits {
    pub fn new(n: usize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore {
                count: Mutex::new(Count {
                    available: n,
                    in_use: 0,
                }),
                changed: Condvar::new(),
            }),
        }
    }

    pub fn acquire(&self, timeout: Duration) -> Option<Permit> {
        let started = Instant::now();
        let mut count = lock(&self.semaphore.count);
        loop {
            if count.available > 0 {
                count.available -= 1;
                count.in_use += 1;
                return Some(Permit {
                    semaphore: Arc::clone(&self.semaphore),
                });
            }
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                return None;
            }
            let (next, result) = self
                .semaphore
                .changed
                .wait_timeout(count, timeout - elapsed)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            count = next;
            if result.timed_out() && count.available == 0 {
                return None;
            }
        }
    }

    pub fn in_use(&self) -> usize {
        lock(&self.semaphore.count).in_use
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        {
            let mut count = lock(&self.semaphore.count);
            count.available = count.available.saturating_add(1);
            count.in_use = count.in_use.saturating_sub(1);
        }
        self.semaphore.changed.notify_one();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
