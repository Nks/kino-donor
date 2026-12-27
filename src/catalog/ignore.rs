use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use log::warn;

use crate::catalog::fnmatch::Pattern;
use crate::catalog::junk::is_junk;

const MAX_RULES: usize = 1_000;
const MAX_PATTERN_CHARS: usize = 1_024;
const MAX_LOADED_BYTES: usize = 32 * 1024 * 1024;
const ALLOCATION_BYTES: usize = 32;
const MAX_PATH_STEPS: u64 = 10_000_000;
const COMPILE_STEPS: u64 = 24;
const MAX_NAMED_RULES: usize = 20;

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
    source: Source,
    warned: AtomicBool,
    reserved: Reservation,
}

#[derive(Debug, Clone, Copy)]
enum Source {
    Environment,
    File,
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
    Encoding,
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
            Self::Encoding => write!(formatter, "it is not UTF-8 text"),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct KinoIgnore {
    /// The caller applies the rule that an empty root `.kinoignore` does not hide the root.
    pub skip_all: bool,
    pub unusable: bool,
    pub rules: Vec<Rule>,
}

impl KinoIgnore {
    pub fn unreadable() -> Self {
        Self {
            skip_all: true,
            unusable: true,
            rules: Vec::new(),
        }
    }

    fn hidden(scope: &[String]) -> Self {
        Self {
            skip_all: true,
            unusable: true,
            rules: vec![Rule {
                scope: new_scope(scope, Source::File, &LOADED_BYTES),
                pattern: Arc::from("*"),
                wildcard: true,
                anchored: false,
                dir_only: false,
            }],
        }
    }
}

fn new_scope(parts: &[String], source: Source, total: &'static AtomicUsize) -> Arc<Scope> {
    Arc::new(Scope {
        parts: parts.to_vec(),
        source,
        warned: AtomicBool::new(false),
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
                if let Some(valid_bytes) = remaining.get(..valid_up_to)
                    && let Ok(valid) = std::str::from_utf8(valid_bytes)
                {
                    output.push_str(valid);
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

fn split_patterns(raw: &str) -> impl Iterator<Item = &str> {
    raw.split([',', ';', '\n'])
        .map(python_trim)
        .filter(|chunk| !chunk.is_empty())
}

pub fn parse_exclude_patterns(raw: &str) -> Vec<String> {
    let mut output = Vec::new();
    for chunk in split_patterns(raw) {
        let value = chunk.replace('\\', "/");
        if value.starts_with('#') {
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
    let scope = new_scope(&[], Source::Environment, &LOADED_BYTES);
    let patterns = parse_exclude_patterns(raw);
    patterns
        .iter()
        .filter_map(|pattern| parse_pattern_to_rule(pattern, &scope))
        .collect()
}

/// The rules of EXCLUDE_DIRS that no name in the library has matched yet, as the owner wrote them.
pub struct UnmatchedRules {
    rules: Vec<(String, Option<Rule>)>,
}

impl UnmatchedRules {
    pub fn new(raw: &str) -> Self {
        let scope = new_scope(&[], Source::Environment, &LOADED_BYTES);
        let rules = split_patterns(raw)
            .map(|text| (text.to_owned(), parse_pattern_to_rule(text, &scope)))
            .collect();
        Self { rules }
    }

    /// Takes a path that is not published. A folder ends with a slash.
    pub fn saw(&mut self, path: &Path) {
        let Some(path) = path.to_str().filter(|_| !self.rules.is_empty()) else {
            return;
        };
        let lower: Vec<String> = path
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_lowercase)
            .collect();
        let names = Names::new(&lower);
        let mut steps = MAX_PATH_STEPS;
        self.rules.retain(|(_, rule)| {
            let matched = rule
                .as_ref()
                .map(|rule| match_rule(&names, rule, path.ends_with('/'), &mut steps));
            matches!(matched, None | Some(Some(false)))
        });
    }

    pub fn warning(&self) -> Option<String> {
        let named: Vec<String> = self
            .rules
            .iter()
            .take(MAX_NAMED_RULES)
            .map(|(text, _)| format!("\"{text}\""))
            .collect();
        let more = match self.rules.len().saturating_sub(named.len()) {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        (!named.is_empty()).then(|| {
            format!(
                "EXCLUDE_DIRS: no folder and no film matches {}{more}; if you have such a folder, its films are published. \
                 Common reasons: an accent in the name is stored in another way, so copy the name from the output of scan; \
                 brackets stand for one of the characters in them, so write [[]Private] for [Private]; \
                 a path starts at the media folder, so write /Private and not /media/movies/Private; \
                 a rule that starts with # is a comment. \
                 A folder inside a folder that is hidden already stays hidden, but it is not looked at",
                named.join(", ")
            )
        })
    }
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
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    if bytes.contains(&0) || bytes.starts_with(b"\xFF\xFE") || bytes.starts_with(b"\xFE\xFF") {
        return Err(Limit::Encoding);
    }
    if bytes.is_empty() {
        return Ok(KinoIgnore {
            skip_all: true,
            ..KinoIgnore::default()
        });
    }
    let text = decode_utf8_ignore(bytes);
    let scope = new_scope(scope, Source::File, total);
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

struct Names {
    text: String,
    chars: Vec<char>,
    ends: Vec<(usize, usize)>,
}

impl Names {
    fn new(parts: &[String]) -> Self {
        let text = parts.join("/");
        let mut ends = Vec::with_capacity(parts.len());
        let (mut bytes, mut chars) = (0, 0);
        for part in parts {
            bytes += part.len();
            chars += part.chars().count();
            ends.push((bytes, chars));
            bytes += 1;
            chars += 1;
        }
        Self {
            chars: text.chars().collect(),
            text,
            ends,
        }
    }

    fn candidate(&self, index: usize, anchored: bool) -> Option<(&str, &[char])> {
        let (byte_end, char_end) = *self.ends.get(index)?;
        let (byte_start, char_start) = match index.checked_sub(1) {
            Some(previous) if !anchored => {
                let (bytes, chars) = *self.ends.get(previous)?;
                (bytes + 1, chars + 1)
            }
            _ => (0, 0),
        };
        Some((
            self.text.get(byte_start..byte_end)?,
            self.chars.get(char_start..char_end)?,
        ))
    }
}

fn match_rule(names: &Names, rule: &Rule, is_dir: bool, steps: &mut u64) -> Option<bool> {
    let count = if rule.dir_only && !is_dir {
        names.ends.len().saturating_sub(1)
    } else {
        names.ends.len()
    };
    let compiled = if rule.wildcard {
        let length = rule.pattern.len() as u64;
        *steps = steps.checked_sub(length.saturating_mul(COMPILE_STEPS))?;
        Some(Pattern::new(&rule.pattern))
    } else {
        None
    };
    for (text, chars) in (0..count).map_while(|index| names.candidate(index, rule.anchored)) {
        let matched = match &compiled {
            Some(pattern) => pattern.matches_within(chars, steps)?,
            None => {
                *steps = steps.checked_sub(1)?;
                *rule.pattern == *text
            }
        };
        if matched {
            return Some(true);
        }
    }
    Some(false)
}

pub struct PathCheck {
    steps: u64,
    costliest: Option<(u64, Arc<Scope>)>,
}

impl Default for PathCheck {
    fn default() -> Self {
        Self {
            steps: MAX_PATH_STEPS,
            costliest: None,
        }
    }
}

impl PathCheck {
    pub fn excludes(
        &mut self,
        parts: &[&str],
        rules: &[Rule],
        is_dir: bool,
        size: Option<u64>,
    ) -> bool {
        if is_junk(parts, is_dir, size) {
            return true;
        }
        if rules.is_empty() || parts.is_empty() {
            return false;
        }
        let lower: Vec<String> = parts.iter().map(|part| part.to_lowercase()).collect();
        let excluded = rules
            .chunk_by(|left, right| Arc::ptr_eq(&left.scope, &right.scope))
            .map_while(|group| group.first().map(|first| (&first.scope, group)))
            .map(|(scope, group)| self.matches_scope(&lower, scope, group, is_dir))
            .find(|matched| *matched != Some(false));
        match excluded {
            Some(Some(_)) => true,
            Some(None) => {
                self.warn_about_costliest(parts);
                true
            }
            None => false,
        }
    }

    fn matches_scope(
        &mut self,
        lower: &[String],
        scope: &Arc<Scope>,
        rules: &[Rule],
        is_dir: bool,
    ) -> Option<bool> {
        let Some(sub) = lower.strip_prefix(scope.parts.as_slice()) else {
            return Some(false);
        };
        let names = Names::new(sub);
        let before = self.steps;
        let matched = rules
            .iter()
            .map(|rule| match_rule(&names, rule, is_dir, &mut self.steps))
            .find(|matched| *matched != Some(false))
            .unwrap_or(Some(false));
        let used = before.saturating_sub(self.steps);
        if self.costliest.as_ref().is_none_or(|(most, _)| used > *most) {
            self.costliest = Some((used, Arc::clone(scope)));
        }
        matched
    }

    fn warn_about_costliest(&self, parts: &[&str]) {
        let Some((_, scope)) = &self.costliest else {
            return;
        };
        if scope.warned.swap(true, Ordering::Relaxed) {
            return;
        }
        let source = match scope.source {
            Source::Environment => "EXCLUDE_DIRS".to_owned(),
            Source::File => format!(".kinoignore in /{}", scope.parts.join("/")),
        };
        warn!(
            "{source} needs more than {MAX_PATH_STEPS} matching steps for one path; hiding such paths, first {}",
            parts.join("/")
        );
    }
}

pub fn is_excluded(parts: &[&str], rules: &[Rule], is_dir: bool, size: Option<u64>) -> bool {
    PathCheck::default().excludes(parts, rules, is_dir, size)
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
    fn spent(rules: &[Rule], path: &str) -> (bool, u64) {
        let parts: Vec<&str> = path.split('/').collect();
        let mut check = PathCheck::default();
        let excluded = check.excludes(&parts, rules, false, None);
        (excluded, MAX_PATH_STEPS - check.steps)
    }

    #[test]
    fn a_thousand_ordinary_rules_stay_far_below_the_step_limit() {
        let kinds = [
            "*.tmp{}",
            "/films/*/{} extras/",
            "season ??/*{}*",
            "*sample {}*",
            "name {}",
        ];
        let text: String = (0..MAX_RULES)
            .map(|index| {
                let kind = kinds.get(index % kinds.len()).unwrap();
                kind.replace("{}", &index.to_string()) + "\n"
            })
            .collect();
        let rules = parse_kinoignore(text.as_bytes(), &[]).rules;
        assert_eq!(rules.len(), MAX_RULES);
        let path = |name: &str| {
            format!(
                "Films/{}/Season 01/{}/{name}",
                "long title ".repeat(12),
                "part ".repeat(27)
            )
        };
        let long = path("film 01.mkv");
        assert!((290..=310).contains(&long.len()), "{}", long.len());
        let started = std::time::Instant::now();
        let (excluded, steps) = spent(&rules, &long);
        println!("ordinary rules: {steps} steps in {:?}", started.elapsed());
        assert!(!excluded);
        assert!(steps * 10 < MAX_PATH_STEPS, "{steps}");
        assert!(spent(&rules, &path("a sample 998 b.mkv")).0);
        assert!(!spent(&rules, &path("a sample 997 b.mkv")).0);
    }
}
