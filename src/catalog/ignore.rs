use crate::catalog::fnmatch::Pattern;
use crate::catalog::junk::is_junk;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rule {
    pub scope: Vec<String>,
    pub pattern: String,
    pub anchored: bool,
    pub dir_only: bool,
    compiled: Pattern,
    descendants: Pattern,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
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

fn python_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(value) = chars.next() {
        if is_python_line_boundary(value) {
            lines.push(std::mem::take(&mut current));
            if value == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
        } else {
            current.push(value);
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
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

fn parse_pattern_to_rule(raw_pattern: &str, scope: &[String]) -> Option<Rule> {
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
    let compiled = Pattern::new(&cleaned);
    let descendants = Pattern::new(&format!("{cleaned}/*"));
    Some(Rule {
        scope: scope.to_vec(),
        pattern: cleaned,
        anchored,
        dir_only,
        compiled,
        descendants,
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
    let scope = Vec::new();
    let patterns = parse_exclude_patterns(raw);
    patterns
        .iter()
        .filter_map(|pattern| parse_pattern_to_rule(pattern, &scope))
        .collect()
}

pub fn parse_kinoignore(bytes: &[u8], scope: &[String]) -> KinoIgnore {
    if bytes.is_empty() {
        return KinoIgnore {
            skip_all: true,
            rules: Vec::new(),
        };
    }
    let text = decode_utf8_ignore(bytes);
    let mut skip_all = false;
    let mut patterns = Vec::new();
    for raw_line in python_lines(&text) {
        let stripped = python_trim(&raw_line);
        if stripped.is_empty() || stripped.starts_with('#') {
            continue;
        }
        let value = stripped.replace('\\', "/");
        let mut cleaned = value.trim_matches('/').to_string();
        if cleaned.is_empty() {
            continue;
        }
        if cleaned == "*" {
            skip_all = true;
        }
        if value.starts_with('/') {
            cleaned.insert(0, '/');
        }
        if value.ends_with('/') {
            cleaned.push('/');
        }
        patterns.push(cleaned.to_lowercase());
    }
    let rules = patterns
        .iter()
        .filter_map(|pattern| parse_pattern_to_rule(pattern, scope))
        .collect();
    KinoIgnore { skip_all, rules }
}

fn scope_matches(parts: &[String], scope: &[String]) -> bool {
    parts.len() > scope.len()
        && parts
            .iter()
            .zip(scope.iter())
            .all(|(part, expected)| part == expected)
}

fn match_rule(parts: &[String], rule: &Rule, is_dir: bool) -> bool {
    if !scope_matches(parts, &rule.scope) {
        return false;
    }
    let sub: Vec<String> = parts.iter().skip(rule.scope.len()).cloned().collect();
    if rule.anchored {
        let max_dir_index = if is_dir {
            sub.len()
        } else {
            sub.len().saturating_sub(1)
        };
        if !rule.dir_only {
            let joined = sub.join("/");
            if rule.compiled.matches(&joined) || rule.descendants.matches(&joined) {
                return true;
            }
        }
        let mut accumulated = String::new();
        for (index, part) in sub.iter().enumerate() {
            if accumulated.is_empty() {
                accumulated.push_str(part);
            } else {
                accumulated.push('/');
                accumulated.push_str(part);
            }
            if rule.dir_only && index >= max_dir_index {
                break;
            }
            if rule.compiled.matches(&accumulated) {
                return true;
            }
        }
        return false;
    }
    let count = if !is_dir && rule.dir_only {
        sub.len().saturating_sub(1)
    } else {
        sub.len()
    };
    sub.iter()
        .take(count)
        .any(|part| rule.compiled.matches(part))
}

pub fn is_excluded(parts: &[&str], rules: &[Rule], is_dir: bool, size: Option<u64>) -> bool {
    if is_junk(parts, is_dir, size) {
        return true;
    }
    if rules.is_empty() || parts.is_empty() {
        return false;
    }
    let lower: Vec<String> = parts.iter().map(|part| part.to_lowercase()).collect();
    rules.iter().any(|rule| match_rule(&lower, rule, is_dir))
}
