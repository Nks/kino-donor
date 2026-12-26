#[derive(Debug)]
enum Token {
    Literal(char),
    Any,
    Star,
    Class(Class),
}

#[derive(Debug)]
struct Class {
    negated: bool,
    items: Vec<ClassItem>,
}

#[derive(Debug, Clone, Copy)]
enum ClassItem {
    Char(char),
    Range(char, char),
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

fn char_at(chars: &[char], index: usize) -> Option<char> {
    chars.get(index).copied()
}

fn parse_class(chars: &[char], start: usize) -> Option<(Class, usize)> {
    let mut cursor = start;
    if char_at(chars, cursor) == Some('!') {
        cursor += 1;
    }
    if char_at(chars, cursor) == Some(']') {
        cursor += 1;
    }
    while cursor < chars.len() && char_at(chars, cursor) != Some(']') {
        cursor += 1;
    }
    if cursor >= chars.len() {
        return None;
    }
    let content = chars.get(start..cursor)?;
    let (negated, skip) = if content.first() == Some(&'!') {
        (true, 1)
    } else {
        (false, 0)
    };
    let body: Vec<char> = content.iter().copied().skip(skip).collect();
    let mut items = Vec::new();
    let mut index = 0;
    while index < body.len() {
        let first = char_at(&body, index)?;
        let has_range = index + 2 < body.len()
            && char_at(&body, index + 1) == Some('-')
            && first != '-'
            && char_at(&body, index + 2) != Some('-');
        if has_range {
            let last = char_at(&body, index + 2)?;
            items.push(ClassItem::Range(first, last));
            index += 3;
        } else {
            items.push(ClassItem::Char(first));
            index += 1;
        }
    }
    Some((Class { negated, items }, cursor + 1))
}

fn parse_pattern(pat: &str) -> Vec<Token> {
    let chars: Vec<char> = pat.chars().collect();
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
                index += 1;
            }
            '?' => {
                tokens.push(Token::Any);
                index += 1;
            }
            '[' => {
                if let Some((class, next)) = parse_class(&chars, index + 1) {
                    tokens.push(Token::Class(class));
                    index = next;
                } else {
                    tokens.push(Token::Literal('['));
                    index += 1;
                }
            }
            _ => {
                tokens.push(Token::Literal(current));
                index += 1;
            }
        }
    }
    tokens
}

fn token_matches(token: &Token, value: char) -> bool {
    match token {
        Token::Literal(expected) => *expected == value,
        Token::Any => true,
        Token::Star => false,
        Token::Class(class) => class.matches(value),
    }
}

pub fn fnmatchcase(name: &str, pat: &str) -> bool {
    let name_chars: Vec<char> = name.chars().collect();
    let tokens = parse_pattern(pat);
    let mut name_index = 0;
    let mut token_index = 0;
    let mut star: Option<(usize, usize)> = None;
    while name_index < name_chars.len() {
        let Some(value) = char_at(&name_chars, name_index) else {
            break;
        };
        if let Some(token) = tokens.get(token_index) {
            if matches!(token, Token::Star) {
                star = Some((token_index + 1, name_index));
                token_index += 1;
                continue;
            }
            if token_matches(token, value) {
                name_index += 1;
                token_index += 1;
                continue;
            }
        }
        let Some((star_token, star_name)) = star else {
            return false;
        };
        let Some(next_name) = star_name.checked_add(1) else {
            return false;
        };
        if next_name > name_chars.len() {
            return false;
        }
        token_index = star_token;
        name_index = next_name;
        star = Some((star_token, next_name));
    }
    while matches!(tokens.get(token_index), Some(Token::Star)) {
        token_index += 1;
    }
    tokens.get(token_index).is_none()
}
