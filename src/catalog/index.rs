use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::sync::lock;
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

#[derive(Debug, Clone, Default)]
pub struct SharedIndex {
    current: Arc<Mutex<Option<Arc<Index>>>>,
}

impl SharedIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn load(&self) -> Arc<Index> {
        lock(&self.current).clone().unwrap_or_default()
    }

    pub fn store(&self, index: Index) {
        *lock(&self.current) = Some(Arc::new(index));
    }

    pub fn is_ready(&self) -> bool {
        lock(&self.current).is_some()
    }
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
        let mut index = Index::new();
        index.insert(Kind::Movies, Box::<str>::from("movie.mkv"), entry());
        shared.store(index);
        assert!(shared.is_ready());
        assert_eq!(shared.load().len(), 1);
    }
}
