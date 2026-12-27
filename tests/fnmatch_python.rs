#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use kino_donor::catalog::fnmatch::fnmatchcase;
use serde::Serialize;

const FIXED_SEED: u64 = 0x4d59_5df4_d0f3_3173;
const CASE_COUNT: usize = 20_000;
const ALPHABET: &[char] = &[
    'a', 'b', 'z', '-', '!', ']', '[', '*', '?', '/', '\\', '^', '\n', 'ж', 'Ж',
];
const PYTHON_SCRIPT: &str = r#"import fnmatch
import json
import sys
cases = [json.loads(line) for line in sys.stdin]
for case in cases:
    print(json.dumps(fnmatch.fnmatchcase(case["name"], case["pattern"])))
"#;

#[derive(Serialize)]
struct Case {
    name: String,
    pattern: String,
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { 1 } else { seed })
    }

    fn next(&mut self) -> u64 {
        let mut value = self.0;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        self.0 = value;
        value
    }

    fn below(&mut self, upper: usize) -> usize {
        (self.next() % upper as u64) as usize
    }
}

fn random_text(rng: &mut Rng, max_len: usize) -> String {
    let len = rng.below(max_len.saturating_add(1));
    (0..len)
        .map(|_| {
            let index = rng.below(ALPHABET.len());
            match ALPHABET.get(index) {
                Some(value) => *value,
                None => 'a',
            }
        })
        .collect()
}

fn make_cases(seed: u64) -> Vec<Case> {
    let mut rng = Rng::new(seed);
    (0..CASE_COUNT)
        .map(|_| Case {
            name: random_text(&mut rng, 12),
            pattern: random_text(&mut rng, 16),
        })
        .collect()
}

fn random_seed() -> u64 {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() ^ u64::from(duration.subsec_nanos()))
        .unwrap_or(0);
    time ^ u64::from(std::process::id())
}

fn python_answers(cases: &[Case], random_seed: u64) -> Vec<bool> {
    let mut input = String::new();
    for case in cases {
        let line = serde_json::to_string(case)
            .unwrap_or_else(|error| panic!("random seed={random_seed}: {error}"));
        input.push_str(&line);
        input.push('\n');
    }
    let mut child = Command::new("python3")
        .arg("-c")
        .arg(PYTHON_SCRIPT)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|error| panic!("random seed={random_seed}: {error}"));
    {
        let mut stdin = child
            .stdin
            .take()
            .unwrap_or_else(|| panic!("random seed={random_seed}: missing stdin"));
        stdin
            .write_all(input.as_bytes())
            .unwrap_or_else(|error| panic!("random seed={random_seed}: {error}"));
        stdin
            .flush()
            .unwrap_or_else(|error| panic!("random seed={random_seed}: {error}"));
    }
    let stdout = child
        .stdout
        .take()
        .unwrap_or_else(|| panic!("random seed={random_seed}: missing stdout"));
    let answers = BufReader::new(stdout)
        .lines()
        .map(|line| {
            let line = line.unwrap_or_else(|error| panic!("random seed={random_seed}: {error}"));
            serde_json::from_str::<bool>(&line)
                .unwrap_or_else(|error| panic!("random seed={random_seed}: {error}"))
        })
        .collect::<Vec<_>>();
    let status = child
        .wait()
        .unwrap_or_else(|error| panic!("random seed={random_seed}: {error}"));
    assert!(
        status.success(),
        "random seed={random_seed}: python3 failed"
    );
    answers
}

#[test]
fn python_fnmatch_parity() {
    let random_seed = random_seed();
    let mut cases = make_cases(FIXED_SEED);
    cases.extend(make_cases(random_seed));
    let answers = python_answers(&cases, random_seed);
    assert_eq!(
        answers.len(),
        cases.len(),
        "random seed={random_seed}: answer count differs"
    );
    for (case, expected) in cases.iter().zip(answers.iter()) {
        let actual = fnmatchcase(&case.name, &case.pattern);
        assert_eq!(
            actual, *expected,
            "random seed={random_seed}, fixed seed={FIXED_SEED}, name={:?}, pattern={:?}",
            case.name, case.pattern
        );
    }
}
