use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::sync::{lock, wait_while};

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
        let count = lock(&self.semaphore.count);
        let mut count = wait_while(&self.semaphore.changed, count, timeout, |count| {
            count.available == 0
        });
        count.available = count.available.checked_sub(1)?;
        count.in_use += 1;
        Some(Permit {
            semaphore: Arc::clone(&self.semaphore),
        })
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
