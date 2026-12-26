use std::io::{self, Write};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use log::{LevelFilter, Log, Metadata, Record};

use crate::config::Config;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogFormat {
    Text,
    Json,
}

struct LoggerState {
    level: LevelFilter,
    format: LogFormat,
}

pub struct Logger {
    state: Mutex<LoggerState>,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();

impl Logger {
    pub fn new(config: &Config) -> Self {
        Self {
            state: Mutex::new(LoggerState {
                level: config.log_level,
                format: LogFormat::from_name(&config.log_format),
            }),
        }
    }

    fn update(&self, config: &Config) {
        let mut state = lock_state(&self.state);
        state.level = config.log_level;
        state.format = LogFormat::from_name(&config.log_format);
    }
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        let state = lock_state(&self.state);
        metadata.level() <= state.level
    }

    fn log(&self, record: &Record<'_>) {
        let state = lock_state(&self.state);
        if record.level() > state.level {
            return;
        }
        let message = record.args().to_string();
        let timestamp = timestamp_now();
        let line = format_record(&message, record.level().as_str(), state.format, &timestamp);
        drop(state);
        let mut output = io::stdout().lock();
        let _ = writeln!(output, "{line}");
        let _ = output.flush();
    }

    fn flush(&self) {
        let _ = io::stdout().flush();
    }
}

impl LogFormat {
    fn from_name(name: &str) -> Self {
        if name.eq_ignore_ascii_case("json") {
            Self::Json
        } else {
            Self::Text
        }
    }
}

pub fn init(config: &Config) {
    let logger = LOGGER.get_or_init(|| Logger::new(config));
    logger.update(config);
    let _ = log::set_logger(logger);
    log::set_max_level(config.log_level);
}

fn lock_state(state: &Mutex<LoggerState>) -> MutexGuard<'_, LoggerState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn format_record(message: &str, level: &str, format: LogFormat, timestamp: &str) -> String {
    match format {
        LogFormat::Text => format!("{timestamp} [donor] {level} {}", escape_text(message)),
        LogFormat::Json => format!(
            "{{\"timestamp\":{},\"level\":{},\"target\":\"donor\",\"message\":{}}}",
            json_string(timestamp),
            json_string(level),
            json_string(message)
        ),
    }
}

fn escape_text(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            '\u{2028}' => output.push_str("\\u2028"),
            '\u{2029}' => output.push_str("\\u2029"),
            ch if ch.is_control() => {
                output.push_str(&format!("\\u{:04x}", ch as u32));
            }
            _ => output.push(ch),
        }
    }
    output
}

fn json_string(value: &str) -> String {
    let mut output = String::with_capacity(value.len() + 2);
    output.push('"');
    for ch in value.chars() {
        match ch {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            '\u{08}' => output.push_str("\\b"),
            '\u{0c}' => output.push_str("\\f"),
            '\u{2028}' => output.push_str("\\u2028"),
            '\u{2029}' => output.push_str("\\u2029"),
            ch if ch.is_control() => {
                output.push_str(&format!("\\u{:04x}", ch as u32));
            }
            _ => output.push(ch),
        }
    }
    output.push('"');
    output
}

fn timestamp_now() -> String {
    timestamp_from_unix(SystemTime::now())
}

fn timestamp_from_unix(time: SystemTime) -> String {
    let total_seconds = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i128::from(duration.as_secs()),
        Err(error) => -i128::from(error.duration().as_secs()),
    };
    let days = total_seconds.div_euclid(86_400);
    let seconds_of_day = total_seconds.rem_euclid(86_400);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}
