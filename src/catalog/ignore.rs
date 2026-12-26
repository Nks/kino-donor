use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use log::warn;

use crate::catalog::fnmatch::Pattern;
use crate::catalog::junk::is_junk;

const MAX_RULES: usize = 1_000;
const MAX_PATTERN_CHARS: usize = 1_024;
const MAX_LOADED_BYTES: usize = 32 * 1024 * 1024;
const ALLOCATION_BYTES: usize = 32;

static LOADED_BYTES: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone)]
pub struct Rule {
    scope: Arc<Scope>,
    pattern: Arc<str>,
    wildcard: bool,
    anchored: bool,
    dir_only: bool,
}

#[derive(Debug)]
struct Scope {
    parts: Vec<String>,
    reserved: Reservation,
}

#[derive(Debug)]
struct Reservation {
    total: &'static AtomicUsize,
    bytes: AtomicUsize,
}

impl Reservation {
    fn new(total: &'static AtomicUsize) -> Self {
        Self {
            total,
            bytes: AtomicUsize::new(0),
        }
    }

    fn grow(&self, bytes: usize) -> Result<(), Limit> {
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        let before = self.total.fetch_add(bytes, Ordering::Relaxed);
        if before.saturating_add(bytes) > MAX_LOADED_BYTES {
            return Err(Limit::Memory);
        }
        Ok(())
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.total
            .fetch_sub(self.bytes.load(Ordering::Relaxed), Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Limit {
    Rules,
    PatternLength,
    Memory,
}

impl fmt::Display for Limit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rules => write!(formatter, "more than {MAX_RULES} rules"),
            Self::PatternLength => write!(
                formatter,
                "a pattern longer than {MAX_PATTERN_CHARS} characters"
            ),
            Self::Memory => write!(
                formatter,
                "all loaded rules need more than {} MiB",
                MAX_LOADED_BYTES / (1024 * 1024)
            ),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct KinoIgnore {
    /// The caller applies the rule that an empty root `.kinoignore` does not hide the root.
    pub skip_all: bool,
    pub rules: Vec<Rule>,
}

impl KinoIgnore {
    pub fn unreadable() -> Self {
        Self {
            skip_all: true,
            rules: Vec::new(),
        }
    }

    fn hidden(scope: &[String]) -> Self {
        Self {
            skip_all: true,
            rules: vec![Rule {
                scope: new_scope(scope, &LOADED_BYTES),
                pattern: Arc::from("*"),
                wildcard: true,
                anchored: false,
                dir_only: false,
            }],
        }
    }
}

fn new_scope(parts: &[String], total: &'static AtomicUsize) -> Arc<Scope> {
    Arc::new(Scope {
        parts: parts.to_vec(),
        reserved: Reservation::new(total),
    })
}

fn is_python_whitespace(value: char) -> bool {
    value.is_whitespace() || matches!(value, '\u{001c}'..='\u{001f}')
}

fn python_trim(value: &str) -> &str {
    value.trim_matches(is_python_whitespace)
}

fn is_python_line_boundary(value: char) -> bool {
    matches!(
        value,
        '\n' | '\r'
            | '\u{000b}'
            | '\u{000c}'
            | '\u{001c}'
            | '\u{001d}'
            | '\u{001e}'
            | '\u{0085}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

fn decode_utf8_ignore(bytes: &[u8]) -> String {
    let mut output = String::new();
    let mut remaining = bytes;
    while !remaining.is_empty() {
        match std::str::from_utf8(remaining) {
            Ok(valid) => {
                output.push_str(valid);
                break;
            }
            Err(error) => {
                let valid_up_to = error.valid_up_to();
                if let Some(valid_bytes) = remaining.get(..valid_up_to) {
                    if let Ok(valid) = std::str::from_utf8(valid_bytes) {
                        output.push_str(valid);
                    }
                }
                let skip = match error.error_len() {
                    Some(length) => length,
                    None => remaining.len().saturating_sub(valid_up_to),
                };
                if skip == 0 {
                    break;
                }
                let next = valid_up_to.saturating_add(skip);
                remaining = match remaining.get(next..) {
                    Some(rest) => rest,
                    None => break,
                };
            }
        }
    }
    output
}

fn parse_pattern_to_rule(raw_pattern: &str, scope: &Arc<Scope>) -> Option<Rule> {
    let value = python_trim(raw_pattern).replace('\\', "/");
    if value.is_empty() || value.starts_with('#') {
        return None;
    }
    let dir_only = value.ends_with('/');
    let leading_slash = value.starts_with('/');
    let cleaned = value.trim_matches('/').to_lowercase();
    if cleaned.is_empty() {
        return None;
    }
    let anchored = leading_slash || cleaned.contains('/');
    Some(Rule {
        scope: Arc::clone(scope),
        wildcard: cleaned.contains(['*', '?', '[']),
        pattern: Arc::from(cleaned),
        anchored,
        dir_only,
    })
}

pub fn parse_exclude_patterns(raw: &str) -> Vec<String> {
    let mut output = Vec::new();
    for chunk in raw.split([',', ';', '\n']) {
        let value = python_trim(chunk).replace('\\', "/");
        if value.is_empty() || value.starts_with('#') {
            continue;
        }
        let mut cleaned = value.trim_matches('/').to_string();
        if cleaned.is_empty() {
            continue;
        }
        if value.starts_with('/') {
            cleaned.insert(0, '/');
        }
        if value.ends_with('/') {
            cleaned.push('/');
        }
        output.push(cleaned.to_lowercase());
    }
    output
}

pub fn parse_env(raw: &str) -> Vec<Rule> {
    let scope = new_scope(&[], &LOADED_BYTES);
    let patterns = parse_exclude_patterns(raw);
    patterns
        .iter()
        .filter_map(|pattern| parse_pattern_to_rule(pattern, &scope))
        .collect()
}

pub fn parse_kinoignore(bytes: &[u8], scope: &[String]) -> KinoIgnore {
    match parse_within_limits(bytes, scope, &LOADED_BYTES) {
        Ok(ignore) => ignore,
        Err(limit) => {
            warn!(
                "ignoring unusable .kinoignore in /{}: {limit}; hiding its folder",
                scope.join("/")
            );
            KinoIgnore::hidden(scope)
        }
    }
}

fn parse_within_limits(
    bytes: &[u8],
    scope: &[String],
    total: &'static AtomicUsize,
) -> Result<KinoIgnore, Limit> {
    if bytes.is_empty() {
        return Ok(KinoIgnore {
            skip_all: true,
            rules: Vec::new(),
        });
    }
    let text = decode_utf8_ignore(bytes);
    let scope = new_scope(scope, total);
    let mut ignore = KinoIgnore::default();
    for line in text.split(is_python_line_boundary) {
        let Some(rule) = parse_pattern_to_rule(line, &scope) else {
            continue;
        };
        if ignore.rules.len() >= MAX_RULES {
            return Err(Limit::Rules);
        }
        if rule.pattern.chars().count() > MAX_PATTERN_CHARS {
            return Err(Limit::PatternLength);
        }
        if ignore.rules.is_empty() {
            scope.reserved.grow(scope_bytes(&scope.parts))?;
        }
        scope.reserved.grow(rule_bytes(&rule))?;
        ignore.skip_all |= &*rule.pattern == "*";
        ignore.rules.push(rule);
    }
    ignore.rules.shrink_to_fit();
    Ok(ignore)
}

fn scope_bytes(parts: &[String]) -> usize {
    parts
        .iter()
        .map(|part| part.len() + size_of::<String>() + ALLOCATION_BYTES)
        .sum::<usize>()
        + size_of::<Scope>()
        + ALLOCATION_BYTES
}

fn rule_bytes(rule: &Rule) -> usize {
    rule.pattern.len() + 2 * size_of::<Rule>() + ALLOCATION_BYTES
}

fn match_scope(parts: &[String], rules: &[Rule], is_dir: bool) -> bool {
    rules
        .first()
        .and_then(|rule| parts.strip_prefix(rule.scope.parts.as_slice()))
        .is_some_and(|sub| rules.iter().any(|rule| match_rule(sub, rule, is_dir)))
}

fn match_rule(sub: &[String], rule: &Rule, is_dir: bool) -> bool {
    let count = if rule.dir_only && !is_dir {
        sub.len().saturating_sub(1)
    } else {
        sub.len()
    };
    let compiled = rule.wildcard.then(|| Pattern::new(&rule.pattern));
    let matches = |name: &str| match &compiled {
        Some(pattern) => pattern.matches(name),
        None => *rule.pattern == *name,
    };
    if !rule.anchored {
        return sub.iter().take(count).any(|part| matches(part));
    }
    let mut accumulated = String::new();
    for part in sub.iter().take(count) {
        if !accumulated.is_empty() {
            accumulated.push('/');
        }
        accumulated.push_str(part);
        if matches(&accumulated) {
            return true;
        }
    }
    false
}

pub fn is_excluded(parts: &[&str], rules: &[Rule], is_dir: bool, size: Option<u64>) -> bool {
    if is_junk(parts, is_dir, size) {
        return true;
    }
    if rules.is_empty() || parts.is_empty() {
        return false;
    }
    let lower: Vec<String> = parts.iter().map(|part| part.to_lowercase()).collect();
    rules
        .chunk_by(|left, right| Arc::ptr_eq(&left.scope, &right.scope))
        .any(|group| match_scope(&lower, group, is_dir))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn loaded_rules_are_counted_until_the_last_copy_is_gone() {
        static TOTAL: AtomicUsize = AtomicUsize::new(0);
        let scope = ["films".to_owned()];
        let first = parse_within_limits(b"one\ntwo\n", &scope, &TOTAL).unwrap();
        let used = TOTAL.load(Ordering::Relaxed);
        assert!(used > 0);
        let copy = first.clone();
        drop(first);
        assert_eq!(TOTAL.load(Ordering::Relaxed), used);
        drop(copy);
        assert_eq!(TOTAL.load(Ordering::Relaxed), 0);

        TOTAL.store(MAX_LOADED_BYTES - 1, Ordering::Relaxed);
        assert_eq!(
            parse_within_limits(b"one\n", &scope, &TOTAL).unwrap_err(),
            Limit::Memory
        );
        assert_eq!(TOTAL.load(Ordering::Relaxed), MAX_LOADED_BYTES - 1);
    }
}
