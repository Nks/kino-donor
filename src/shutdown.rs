use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

#[derive(Debug)]
struct StopInner {
    set: Mutex<bool>,
    changed: Condvar,
}

#[derive(Debug, Clone)]
pub struct Stop {
    inner: Arc<StopInner>,
}

impl Stop {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(StopInner {
                set: Mutex::new(false),
                changed: Condvar::new(),
            }),
        }
    }

    pub fn request(&self) {
        let mut set = lock(&self.inner.set);
        *set = true;
        drop(set);
        self.inner.changed.notify_all();
    }

    pub fn is_set(&self) -> bool {
        *lock(&self.inner.set)
    }

    pub fn wake(&self) {
        drop(lock(&self.inner.set));
        self.inner.changed.notify_all();
    }

    pub fn wait(&self, timeout: Duration) -> bool {
        self.wait_or(timeout, || false)
    }

    pub fn wait_or(&self, timeout: Duration, woken: impl Fn() -> bool) -> bool {
        let started = Instant::now();
        let mut set = lock(&self.inner.set);
        loop {
            if *set {
                return true;
            }
            let elapsed = started.elapsed();
            if elapsed >= timeout || woken() {
                return false;
            }
            let (next, result) = self
                .inner
                .changed
                .wait_timeout(set, timeout - elapsed)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            set = next;
            if *set {
                return true;
            }
            if result.timed_out() {
                return false;
            }
        }
    }
}

impl Default for Stop {
    fn default() -> Self {
        Self::new()
    }
}

pub fn install_signal_handlers(stop: &Stop) -> io::Result<()> {
    let mut signals = Signals::new([SIGTERM, SIGINT]).map_err(io::Error::other)?;
    let stop = stop.clone();
    std::thread::Builder::new()
        .name("shutdown-signals".to_owned())
        .spawn(move || {
            if signals.forever().next().is_some() {
                stop.request();
            }
        })
        .map(|_| ())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
