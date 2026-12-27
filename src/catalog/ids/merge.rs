use std::borrow::Borrow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::hash::{Hash, Hasher};
use std::path::{Component, Path};
use std::sync::Arc;

use crate::types::ProviderIds;

/// Rough sizes of what a load keeps, with the room that a growing map takes for itself.
pub const ENTRY_BYTES: usize = 56;
pub const IDS_BYTES: usize = 160;
const VIDEO_BYTES: usize = 288;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderIndexEntry {
    pub ids: Arc<ProviderIds>,
    pub size: Option<u64>,
}

/// The end of a path. The keys of one video share its text.
#[derive(Debug, Clone)]
pub struct Key {
    path: Arc<str>,
    start: usize,
}

impl Key {
    fn as_str(&self) -> &str {
        self.path.get(self.start..).unwrap_or_default()
    }
}

impl From<&str> for Key {
    fn from(path: &str) -> Self {
        Self {
            path: path.into(),
            start: 0,
        }
    }
}

impl Borrow<str> for Key {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl Hash for Key {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for Key {}

#[derive(Debug, Clone, Default)]
pub struct ProviderIndex {
    by_path: HashMap<Key, Option<ProviderIndexEntry>>,
    by_base: HashMap<Key, Option<ProviderIndexEntry>>,
}

impl ProviderIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_path(
        &mut self,
        key: Key,
        ids: &Arc<ProviderIds>,
        size: Option<u64>,
        strict_single: bool,
    ) {
        add_unique(&mut self.by_path, key, ids, size, strict_single);
    }

    pub fn add_base(
        &mut self,
        key: Key,
        ids: &Arc<ProviderIds>,
        size: Option<u64>,
        strict_single: bool,
    ) {
        add_unique(&mut self.by_base, key, ids, size, strict_single);
    }

    /// Returns about how much memory the video takes.
    pub fn add_video(&mut self, path: &str, ids: &Arc<ProviderIds>, size: Option<u64>) -> usize {
        let (triple, pair, base) = path_suffix_keys(path);
        let whole = Key::from(triple.as_str());
        let end = |part: &str| Key {
            start: triple.len() - part.len(),
            ..whole.clone()
        };
        if !pair.is_empty() && pair != triple {
            self.add_path(end(&pair), ids, size, false);
        }
        self.add_base(end(&base), ids, size, true);
        self.add_path(whole, ids, size, false);
        VIDEO_BYTES + triple.len()
    }

    pub fn lookup(&self, path: &str, size: u64) -> Option<ProviderIds> {
        let (triple, pair, base) = path_suffix_keys(path);
        if let Some(entry) = self.by_path.get(triple.as_str()).and_then(Option::as_ref) {
            return Some(ProviderIds::clone(&entry.ids));
        }
        if size > 0 {
            if let Some(entry) = self.by_path.get(pair.as_str()).and_then(Option::as_ref)
                && entry.size == Some(size)
            {
                return Some(ProviderIds::clone(&entry.ids));
            }
            if let Some(entry) = self.by_base.get(base.as_str()).and_then(Option::as_ref)
                && entry.size == Some(size)
            {
                return Some(ProviderIds::clone(&entry.ids));
            }
        }
        None
    }

    pub fn lookup_in_root(&self, root: &Path, relative: &str, size: u64) -> Option<ProviderIds> {
        let relative = Path::new(relative);
        if relative.as_os_str().is_empty()
            || relative.is_absolute()
            || relative.components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return None;
        }
        let path = root.join(relative);
        self.lookup(path.to_str()?, size)
    }

    pub fn path_entries(&self) -> impl Iterator<Item = (&str, &ProviderIndexEntry)> + '_ {
        self.by_path
            .iter()
            .filter_map(|(key, entry)| entry.as_ref().map(|entry| (key.as_str(), entry)))
    }

    pub fn base_entries(&self) -> impl Iterator<Item = (&str, &ProviderIndexEntry)> + '_ {
        self.by_base
            .iter()
            .filter_map(|(key, entry)| entry.as_ref().map(|entry| (key.as_str(), entry)))
    }
}

pub fn merge(sources: &[ProviderIds]) -> ProviderIds {
    let mut merged = ProviderIds::default();
    for source in sources {
        if source.is_empty() || conflicts(&merged, source) {
            continue;
        }
        if merged.imdb.is_none() {
            merged.imdb = source.imdb.clone();
        }
        if merged.tmdb.is_none() {
            merged.tmdb = source.tmdb.clone();
        }
        if merged.tvdb.is_none() {
            merged.tvdb = source.tvdb.clone();
        }
    }
    merged
}

pub fn path_suffix_keys(file_path: &str) -> (String, String, String) {
    let normalized = file_path.replace('\\', "/");
    let parts: Vec<String> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .map(casefold)
        .collect();
    let mut reversed = parts.iter().rev();
    let Some(base) = reversed.next().cloned() else {
        return (String::new(), String::new(), String::new());
    };
    let second = reversed.next().cloned();
    let third = reversed.next().cloned();
    let pair = match second.as_ref() {
        Some(parent) => format!("{parent}/{base}"),
        None => base.clone(),
    };
    let triple = match (third.as_ref(), second.as_ref()) {
        (Some(grandparent), Some(parent)) => format!("{grandparent}/{parent}/{base}"),
        _ => pair.clone(),
    };
    (triple, pair, base)
}

fn add_unique(
    store: &mut HashMap<Key, Option<ProviderIndexEntry>>,
    key: Key,
    ids: &Arc<ProviderIds>,
    size: Option<u64>,
    strict_single: bool,
) {
    if key.as_str().is_empty() {
        return;
    }
    let size = size.filter(|value| *value > 0);
    match store.entry(key) {
        Entry::Vacant(free) => {
            free.insert(Some(ProviderIndexEntry {
                ids: Arc::clone(ids),
                size,
            }));
        }
        Entry::Occupied(mut taken) => {
            let conflict = taken.get().as_ref().is_some_and(|existing| {
                strict_single
                    || existing.ids != *ids
                    || (size.is_some() && existing.size.is_some() && existing.size != size)
            });
            if conflict {
                taken.insert(None);
            }
        }
    }
}

fn conflicts(merged: &ProviderIds, source: &ProviderIds) -> bool {
    field_conflicts(&merged.imdb, &source.imdb)
        || field_conflicts(&merged.tmdb, &source.tmdb)
        || field_conflicts(&merged.tvdb, &source.tvdb)
}

fn field_conflicts(left: &Option<String>, right: &Option<String>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left != right,
        _ => false,
    }
}

fn casefold(value: &str) -> String {
    let mut folded = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\u{00df}' | '\u{1e9e}' => folded.push_str("ss"),
            '\u{03c2}' => folded.push('\u{03c3}'),
            _ => folded.extend(character.to_lowercase()),
        }
    }
    folded
}
