#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Literal(char),
    Any,
    Star,
    Class(Class),
    Never,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Class {
    negated: bool,
    items: Vec<ClassItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClassItem {
    Char(char),
    Range(char, char),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClassAtom {
    Literal(char),
    Separator,
}

impl Class {
    fn matches(&self, value: char) -> bool {
        let contained = self.items.iter().any(|item| match item {
            ClassItem::Char(expected) => *expected == value,
            ClassItem::Range(start, end) => *start <= value && value <= *end,
        });
        if self.negated { !contained } else { contained }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pattern {
    tokens: Vec<Token>,
}

impl Pattern {
    pub fn new(pat: &str) -> Self {
        Self {
            tokens: parse_pattern(pat),
        }
    }

    pub fn matches_within(&self, name: &[char], steps: &mut u64) -> Option<bool> {
        let mut token = 0_usize;
        let mut position = 0_usize;
        let mut retry = None;
        while let Some(value) = name.get(position) {
            let current = self.tokens.get(token);
            *steps = steps.checked_sub(token_steps(current))?;
            match current {
                Some(Token::Star) => {
                    token = token.saturating_add(1);
                    retry = Some((token, position));
                }
                Some(expected) if token_matches(expected, *value) => {
                    token = token.saturating_add(1);
                    position = position.saturating_add(1);
                }
                _ => {
                    let Some((after_star, start)) = retry else {
                        return Some(false);
                    };
                    token = after_star;
                    position = start.saturating_add(1);
                    retry = Some((after_star, position));
                }
            }
        }
        let matched = self
            .tokens
            .iter()
            .skip(token)
            .all(|token| matches!(token, Token::Star));
        Some(matched)
    }
}

fn token_steps(token: Option<&Token>) -> u64 {
    match token {
        Some(Token::Class(class)) => (class.items.len() as u64).saturating_add(1),
        _ => 1,
    }
}

fn char_at(chars: &[char], index: usize) -> Option<char> {
    chars.get(index).copied()
}

fn atom_at(atoms: &[ClassAtom], index: usize) -> Option<ClassAtom> {
    atoms.get(index).copied()
}

fn slice_chars(chars: &[char], start: usize, end: usize) -> Vec<char> {
    match chars.get(start..end) {
        Some(slice) => slice.to_vec(),
        None => Vec::new(),
    }
}

fn next_closing_brackets(chars: &[char]) -> Vec<Option<usize>> {
    let mut result = vec![None; chars.len().saturating_add(1)];
    let mut next = None;
    for index in (0..chars.len()).rev() {
        if char_at(chars, index) == Some(']') {
            next = Some(index);
        }
        if let Some(slot) = result.get_mut(index) {
            *slot = next;
        }
    }
    result
}

fn find_hyphen(chars: &[char], mut start: usize, end: usize) -> Option<usize> {
    while start < end {
        if char_at(chars, start) == Some('-') {
            return Some(start);
        }
        start = start.saturating_add(1);
    }
    None
}

fn split_chunks(chars: &[char], start: usize, end: usize) -> Vec<Vec<char>> {
    let mut chunks = Vec::new();
    let mut i = start;
    let mut k = if char_at(chars, start) == Some('!') {
        start.saturating_add(2)
    } else {
        start.saturating_add(1)
    };
    loop {
        let Some(hyphen) = find_hyphen(chars, k, end) else {
            break;
        };
        chunks.push(slice_chars(chars, i, hyphen));
        i = hyphen.saturating_add(1);
        k = hyphen.saturating_add(3);
    }
    let chunk = slice_chars(chars, i, end);
    if chunk.is_empty() {
        if let Some(last) = chunks.last_mut() {
            last.push('-');
        } else {
            chunks.push(vec!['-']);
        }
    } else {
        chunks.push(chunk);
    }
    chunks
}

fn remove_empty_ranges(chunks: &mut Vec<Vec<char>>) {
    let mut k = chunks.len().saturating_sub(1);
    while k > 0 {
        let previous = k - 1;
        let reversed = match (
            chunks.get(previous).and_then(|chunk| chunk.last()),
            chunks.get(k).and_then(|chunk| chunk.first()),
        ) {
            (Some(left), Some(right)) => *left > *right,
            _ => false,
        };
        if reversed {
            let mut left = chunks.remove(previous);
            let right = chunks.remove(previous);
            left.truncate(left.len().saturating_sub(1));
            left.extend(right.into_iter().skip(1));
            chunks.insert(previous, left);
        }
        k -= 1;
    }
}

fn chunks_to_atoms(chunks: &[Vec<char>]) -> Vec<ClassAtom> {
    let mut atoms = Vec::new();
    for (index, chunk) in chunks.iter().enumerate() {
        if index > 0 {
            atoms.push(ClassAtom::Separator);
        }
        atoms.extend(chunk.iter().copied().map(ClassAtom::Literal));
    }
    atoms
}

fn parse_class_items(atoms: &[ClassAtom]) -> Vec<ClassItem> {
    let mut items = Vec::new();
    let mut cursor = 0;
    while cursor < atoms.len() {
        let Some(atom) = atom_at(atoms, cursor) else {
            break;
        };
        cursor = cursor.saturating_add(1);
        let first = match atom {
            ClassAtom::Literal(value) => value,
            ClassAtom::Separator => '-',
        };
        if atom_at(atoms, cursor) == Some(ClassAtom::Separator) {
            cursor = cursor.saturating_add(1);
            let Some(second) = atom_at(atoms, cursor) else {
                items.push(ClassItem::Char(first));
                items.push(ClassItem::Char('-'));
                break;
            };
            cursor = cursor.saturating_add(1);
            let second = match second {
                ClassAtom::Literal(value) => value,
                ClassAtom::Separator => '-',
            };
            items.push(ClassItem::Range(first, second));
        } else {
            items.push(ClassItem::Char(first));
        }
    }
    items
}

fn class_token(atoms: Vec<ClassAtom>) -> Token {
    if atoms.is_empty() {
        return Token::Never;
    }
    if matches!(atoms.as_slice(), [ClassAtom::Literal('!')]) {
        return Token::Any;
    }
    let negated = matches!(atoms.first(), Some(ClassAtom::Literal('!')));
    let body: Vec<ClassAtom> = if negated {
        atoms.iter().skip(1).copied().collect()
    } else {
        atoms
    };
    Token::Class(Class {
        negated,
        items: parse_class_items(&body),
    })
}

fn parse_class(chars: &[char], start: usize, closing: &[Option<usize>]) -> Option<(Token, usize)> {
    let mut cursor = start;
    if char_at(chars, cursor) == Some('!') {
        cursor = cursor.saturating_add(1);
    }
    if char_at(chars, cursor) == Some(']') {
        cursor = cursor.saturating_add(1);
    }
    let end = closing.get(cursor).copied().flatten()?;
    let has_hyphen = match chars.get(start..end) {
        Some(slice) => slice.contains(&'-'),
        None => false,
    };
    let atoms = if has_hyphen {
        let mut chunks = split_chunks(chars, start, end);
        remove_empty_ranges(&mut chunks);
        chunks_to_atoms(&chunks)
    } else {
        slice_chars(chars, start, end)
            .into_iter()
            .map(ClassAtom::Literal)
            .collect()
    };
    Some((class_token(atoms), end.saturating_add(1)))
}

fn parse_pattern(pat: &str) -> Vec<Token> {
    let chars: Vec<char> = pat.chars().collect();
    let closing = next_closing_brackets(&chars);
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let Some(current) = char_at(&chars, index) else {
            break;
        };
        match current {
            '*' => {
                if !matches!(tokens.last(), Some(Token::Star)) {
                    tokens.push(Token::Star);
                }
                index = index.saturating_add(1);
            }
            '?' => {
                tokens.push(Token::Any);
                index = index.saturating_add(1);
            }
            '[' => {
                if let Some((token, next)) = parse_class(&chars, index.saturating_add(1), &closing)
                {
                    tokens.push(token);
                    index = next;
                } else {
                    tokens.push(Token::Literal('['));
                    index = index.saturating_add(1);
                }
            }
            _ => {
                tokens.push(Token::Literal(current));
                index = index.saturating_add(1);
            }
        }
    }
    tokens
}

fn token_matches(token: &Token, value: char) -> bool {
    match token {
        Token::Literal(expected) => *expected == value,
        Token::Any => true,
        Token::Star | Token::Never => false,
        Token::Class(class) => class.matches(value),
    }
}

pub fn fnmatchcase(name: &str, pat: &str) -> bool {
    let name: Vec<char> = name.chars().collect();
    let mut steps = u64::MAX;
    Pattern::new(pat)
        .matches_within(&name, &mut steps)
        .unwrap_or(false)
}
