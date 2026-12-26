use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::types::Kind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub size: u64,
    pub mtime_ns: i64,
    pub offset: u64,
    pub probe_failed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Index {
    entries: HashMap<(Kind, Box<str>), Entry>,
}

impl Index {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, kind: Kind, rel: impl Into<Box<str>>, entry: Entry) -> Option<Entry> {
        self.entries.insert((kind, rel.into()), entry)
    }

    pub fn get(&self, kind: Kind, rel: &str) -> Option<Entry> {
        self.entries.get(&(kind, Box::from(rel))).copied()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn count(&self, kind: Kind) -> usize {
        self.entries
            .keys()
            .filter(|(entry_kind, _)| *entry_kind == kind)
            .count()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&(Kind, Box<str>), &Entry)> {
        self.entries.iter()
    }
}

#[derive(Debug)]
struct SharedState {
    index: Mutex<Option<Arc<Index>>>,
    ready: Condvar,
}

#[derive(Debug, Clone)]
pub struct SharedIndex {
    state: Arc<SharedState>,
}

impl SharedIndex {
    pub fn new() -> Self {
        Self {
            state: Arc::new(SharedState {
                index: Mutex::new(None),
                ready: Condvar::new(),
            }),
        }
    }

    pub fn load(&self) -> Arc<Index> {
        lock(&self.state.index)
            .clone()
            .unwrap_or_else(|| Arc::new(Index::new()))
    }

    pub fn store(&self, index: Index) {
        let mut current = lock(&self.state.index);
        *current = Some(Arc::new(index));
        drop(current);
        self.state.ready.notify_all();
    }

    pub fn is_ready(&self) -> bool {
        lock(&self.state.index).is_some()
    }

    pub fn wait_ready(&self, timeout: Duration) -> bool {
        let started = Instant::now();
        let mut current = lock(&self.state.index);
        loop {
            if current.is_some() {
                return true;
            }
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                return false;
            }
            let (next, result) = self
                .state
                .ready
                .wait_timeout(current, timeout - elapsed)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            current = next;
            if current.is_some() {
                return true;
            }
            if result.timed_out() {
                return false;
            }
        }
    }
}

impl Default for SharedIndex {
    fn default() -> Self {
        Self::new()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented
    )]

    use super::*;

    fn entry() -> Entry {
        Entry {
            size: 42,
            mtime_ns: 7,
            offset: 9,
            probe_failed: false,
        }
    }

    #[test]
    fn indexes_by_kind_and_path() {
        let mut index = Index::new();
        index.insert(Kind::Movies, "movie.mkv", entry());
        index.insert(Kind::Tv, "movie.mkv", entry());
        assert_eq!(index.len(), 2);
        assert_eq!(index.count(Kind::Movies), 1);
        assert_eq!(index.count(Kind::Tv), 1);
        assert_eq!(index.get(Kind::Movies, "movie.mkv"), Some(entry()));
        assert_eq!(index.get(Kind::Tv, "missing.mkv"), None);
        assert_eq!(index.iter().count(), 2);
    }

    #[test]
    fn shared_index_becomes_ready_on_store() {
        let shared = SharedIndex::new();
        assert!(!shared.is_ready());
        assert!(!shared.wait_ready(Duration::from_millis(1)));
        let mut index = Index::new();
        index.insert(Kind::Movies, Box::<str>::from("movie.mkv"), entry());
        shared.store(index);
        assert!(shared.is_ready());
        assert!(shared.wait_ready(Duration::ZERO));
        assert_eq!(shared.load().len(), 1);
    }
}
