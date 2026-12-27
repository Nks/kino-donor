use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::sync::{lock, wait_while};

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
        let set = lock(&self.inner.set);
        *wait_while(&self.inner.changed, set, timeout, |set| !*set && !woken())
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
