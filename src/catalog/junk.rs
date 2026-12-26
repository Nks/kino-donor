const SMALL_FILE_SIZE: u64 = 100 * 1024 * 1024;
const SAMPLE: &str = "sample";

fn is_python_whitespace(value: char) -> bool {
    value.is_whitespace() || matches!(value, '\u{001c}'..='\u{001f}')
}

fn is_sample_separator(value: char) -> bool {
    matches!(value, '.' | '_' | '-') || is_python_whitespace(value)
}

fn is_junk_component(low: &str) -> bool {
    matches!(
        low,
        "@eadir"
            | "#recycle"
            | "$recycle.bin"
            | "system volume information"
            | "sample"
            | "samples"
            | "extras"
            | "featurettes"
            | "trailers"
    )
}

fn lowercase_stem(name: &str) -> String {
    let basename = match name.rsplit('/').next() {
        Some(value) => value,
        None => name,
    };
    let Some(dot_index) = basename.rfind('.') else {
        return name.to_lowercase();
    };
    let has_non_dot_before = basename
        .char_indices()
        .take_while(|(index, _)| *index < dot_index)
        .any(|(_, value)| value != '.');
    if !has_non_dot_before {
        return name.to_lowercase();
    }
    let basename_start = name.len().saturating_sub(basename.len());
    let stem_end = basename_start.saturating_add(dot_index);
    match name.get(..stem_end) {
        Some(stem) => stem.to_lowercase(),
        None => name.to_lowercase(),
    }
}

fn python_dollar_at(stem: &str, end: usize) -> bool {
    match stem.get(end..) {
        Some(suffix) => suffix.is_empty() || suffix == "\n",
        None => false,
    }
}

fn has_sample_suffix(stem: &str) -> bool {
    if stem == SAMPLE {
        return true;
    }
    stem.match_indices(SAMPLE).any(|(start, _)| {
        let left_ok = match stem.get(..start) {
            Some(prefix) if !prefix.is_empty() => {
                prefix.chars().next_back().is_some_and(is_sample_separator)
            }
            _ => false,
        };
        left_ok && python_dollar_at(stem, start + SAMPLE.len())
    })
}

fn has_bounded_sample(stem: &str) -> bool {
    stem.match_indices(SAMPLE).any(|(start, _)| {
        let left_ok = match stem.get(..start) {
            Some("") => true,
            Some(prefix) => prefix.chars().next_back().is_some_and(is_sample_separator),
            None => false,
        };
        let right_ok = match stem.get(start + SAMPLE.len()..) {
            Some(suffix) => {
                suffix.is_empty()
                    || suffix == "\n"
                    || suffix.chars().next().is_some_and(is_sample_separator)
            }
            None => false,
        };
        left_ok && right_ok
    })
}

pub fn is_junk(parts: &[&str], is_dir: bool, size: Option<u64>) -> bool {
    for part in parts {
        let low = part.to_lowercase();
        if part.is_empty() || part.starts_with('.') || is_junk_component(&low) {
            return true;
        }
    }
    if !is_dir {
        if let Some(name) = parts.last() {
            let stem = lowercase_stem(name);
            if has_sample_suffix(&stem) {
                return true;
            }
            if size.is_some_and(|value| value < SMALL_FILE_SIZE) && has_bounded_sample(&stem) {
                return true;
            }
        }
    }
    false
}
