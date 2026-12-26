use std::collections::HashMap;
use std::path::{Component, Path};

use crate::types::ProviderIds;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderIndexEntry {
    pub ids: ProviderIds,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct ProviderIndex {
    by_path: HashMap<String, Option<ProviderIndexEntry>>,
    by_base: HashMap<String, Option<ProviderIndexEntry>>,
}

impl ProviderIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_path(
        &mut self,
        key: &str,
        ids: &ProviderIds,
        size: Option<u64>,
        strict_single: bool,
    ) {
        add_unique(&mut self.by_path, key, ids, size, strict_single);
    }

    pub fn add_base(
        &mut self,
        key: &str,
        ids: &ProviderIds,
        size: Option<u64>,
        strict_single: bool,
    ) {
        add_unique(&mut self.by_base, key, ids, size, strict_single);
    }

    pub fn add_video(&mut self, path: &str, ids: &ProviderIds, size: Option<u64>) {
        let (triple, pair, base) = path_suffix_keys(path);
        self.add_path(&triple, ids, size, false);
        if !pair.is_empty() && pair != triple {
            self.add_path(&pair, ids, size, false);
        }
        self.add_base(&base, ids, size, true);
    }

    pub fn lookup(&self, path: &str, size: u64) -> Option<ProviderIds> {
        let (triple, pair, base) = path_suffix_keys(path);
        if let Some(entry) = self.by_path.get(&triple).and_then(Option::as_ref) {
            return Some(entry.ids.clone());
        }
        if size > 0 {
            if let Some(entry) = self.by_path.get(&pair).and_then(Option::as_ref) {
                if entry.size == Some(size) {
                    return Some(entry.ids.clone());
                }
            }
            if let Some(entry) = self.by_base.get(&base).and_then(Option::as_ref) {
                if entry.size == Some(size) {
                    return Some(entry.ids.clone());
                }
            }
        }
        None
    }

    pub fn lookup_in_root(
        &self,
        root: &Path,
        relative: &str,
        size: u64,
    ) -> Option<ProviderIds> {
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

    pub fn path_len(&self) -> usize {
        self.by_path.values().flatten().count()
    }

    pub fn base_len(&self) -> usize {
        self.by_base.values().flatten().count()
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

pub fn index_path_keys(file_path: &str) -> (String, String) {
    let (_, pair, base) = path_suffix_keys(file_path);
    (pair, base)
}

fn add_unique(
    store: &mut HashMap<String, Option<ProviderIndexEntry>>,
    key: &str,
    ids: &ProviderIds,
    size: Option<u64>,
    strict_single: bool,
) {
    if key.is_empty() {
        return;
    }
    let size = size.filter(|value| *value > 0);
    if !store.contains_key(key) {
        store.insert(
            key.to_owned(),
            Some(ProviderIndexEntry {
                ids: ids.clone(),
                size,
            }),
        );
        return;
    }
    let conflict = match store.get(key) {
        Some(Some(existing)) => {
            strict_single
                || existing.ids.ne(ids)
                || (size.is_some() && existing.size.is_some() && existing.size != size)
        }
        _ => false,
    };
    if conflict {
        store.insert(key.to_owned(), None);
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
