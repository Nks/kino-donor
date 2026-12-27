use std::collections::HashMap;
use std::collections::hash_map::{Entry as Slot, RandomState};
use std::hash::BuildHasher;
use std::ops::RangeInclusive;
use std::path::{Component, Path};

use crate::types::ProviderIds;

/// The numbers of one film in 24 bytes. Each one is its digits with a 1 in front, which keeps the
/// zeros at its start; 0 stands for no number.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Numbers {
    imdb: u32,
    tmdb: u64,
    tvdb: u64,
}

impl Numbers {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Takes over the numbers that are valid.
    pub fn overlay(&mut self, source: &ProviderIds) {
        let digits = |text: &Option<String>| packed(text.as_deref()?, 1..=10);
        let imdb = source.imdb.as_deref();
        let imdb = imdb.and_then(|text| packed(text.strip_prefix("tt")?, 7..=8));
        self.imdb = imdb.and_then(|n| n.try_into().ok()).unwrap_or(self.imdb);
        self.tmdb = digits(&source.tmdb).unwrap_or(self.tmdb);
        self.tvdb = digits(&source.tvdb).unwrap_or(self.tvdb);
    }
}

impl From<&ProviderIds> for Numbers {
    fn from(ids: &ProviderIds) -> Self {
        let mut numbers = Self::default();
        numbers.overlay(ids);
        numbers
    }
}

impl From<Numbers> for ProviderIds {
    fn from(numbers: Numbers) -> Self {
        let digits = |number: u64| number.to_string().strip_prefix('1').map(str::to_owned);
        Self {
            imdb: digits(numbers.imdb.into()).map(|digits| format!("tt{digits}")),
            tmdb: digits(numbers.tmdb),
            tvdb: digits(numbers.tvdb),
        }
    }
}

fn packed(digits: &str, length: RangeInclusive<usize>) -> Option<u64> {
    let is_number = length.contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit());
    is_number.then(|| format!("1{digits}").parse().ok())?
}

/// An entry without numbers says that more than one video has this key.
#[derive(Debug, Clone, Copy)]
struct Entry {
    numbers: Numbers,
    size: u64,
}

/// Finds the numbers of a video by the end of its path. It keeps a hash in the place of the text,
/// with a random start value, so that nobody can prepare two paths with the same hash.
#[derive(Debug, Default)]
pub struct ProviderIndex {
    hasher: RandomState,
    by_path: HashMap<u64, Entry>,
    by_base: HashMap<u64, Entry>,
}

impl ProviderIndex {
    /// So many videos fill the tables up to the point where they would double their size. They
    /// take 32 MB then.
    pub const MAX_VIDEOS: usize = 229_376;

    /// A size of 0 is an unknown size.
    pub fn add_path(&mut self, key: &str, numbers: Numbers, size: u64, strict_single: bool) {
        if !key.is_empty() {
            let key = self.hasher.hash_one(key);
            add_unique(
                &mut self.by_path,
                key,
                Entry { numbers, size },
                strict_single,
            );
        }
    }

    pub fn add_base(&mut self, key: &str, numbers: Numbers, size: u64, strict_single: bool) {
        if !key.is_empty() {
            let key = self.hasher.hash_one(key);
            add_unique(
                &mut self.by_base,
                key,
                Entry { numbers, size },
                strict_single,
            );
        }
    }

    pub fn add_video(&mut self, path: &str, numbers: Numbers, size: u64) {
        let (triple, pair, base) = path_suffix_keys(path);
        if pair != triple {
            self.add_path(&pair, numbers, size, false);
        }
        self.add_base(&base, numbers, size, true);
        self.add_path(&triple, numbers, size, false);
    }

    pub fn lookup(&self, path: &str, size: u64) -> Option<ProviderIds> {
        let (triple, pair, base) = path_suffix_keys(path);
        let known = |store: &HashMap<u64, Entry>, key: String| {
            let entry = store.get(&self.hasher.hash_one(key)).copied();
            entry.filter(|entry| !entry.numbers.is_empty())
        };
        let same_size = |entry: &Entry| size > 0 && entry.size == size;
        known(&self.by_path, triple)
            .or_else(|| known(&self.by_path, pair).filter(same_size))
            .or_else(|| known(&self.by_base, base).filter(same_size))
            .map(|entry| entry.numbers.into())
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

fn add_unique(store: &mut HashMap<u64, Entry>, key: u64, new: Entry, strict_single: bool) {
    match store.entry(key) {
        Slot::Vacant(free) => {
            free.insert(new);
        }
        Slot::Occupied(mut taken) => {
            let old = taken.get_mut();
            let other_size = new.size > 0 && old.size > 0 && old.size != new.size;
            if strict_single || old.numbers != new.numbers || other_size {
                old.numbers = Numbers::default();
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
