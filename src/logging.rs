use std::io::{self, Write};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::SystemTime;

use jiff::Timestamp;
use log::{Level, LevelFilter, Log, Metadata, Record};

use crate::config::{Config, LogFormat};

struct LoggerState {
    level: LevelFilter,
    format: LogFormat,
    access_log: bool,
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
                format: config.log_format,
                access_log: config.access_log,
            }),
        }
    }

    fn update(&self, config: &Config) {
        let mut state = lock_state(&self.state);
        state.level = config.log_level;
        state.format = config.log_format;
        state.access_log = config.access_log;
    }
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        let state = lock_state(&self.state);
        allows(metadata.level(), metadata.target(), &state) || access_allowed(metadata, &state)
    }

    fn log(&self, record: &Record<'_>) {
        let state = lock_state(&self.state);
        let listed = allows(record.level(), record.target(), &state);
        if !listed && !access_allowed(record.metadata(), &state) {
            return;
        }
        let message = record.args().to_string();
        if !listed && !message.starts_with("access ") {
            return;
        }
        let timestamp = timestamp_now();
        let line = format_record(
            &message,
            record.level().as_str(),
            record.target(),
            state.format,
            &timestamp,
        );
        drop(state);
        let mut output = io::stdout().lock();
        let _ = writeln!(output, "{line}");
        let _ = output.flush();
    }

    fn flush(&self) {
        let _ = io::stdout().flush();
    }
}

fn allows(level: Level, target: &str, state: &LoggerState) -> bool {
    if level > state.level {
        return false;
    }
    own_target(target) || level <= Level::Warn
}

fn access_allowed(metadata: &Metadata<'_>, state: &LoggerState) -> bool {
    state.access_log && metadata.level() == Level::Info && metadata.target() == "kino_donor::serve"
}

fn own_target(target: &str) -> bool {
    target == "kino_donor"
        || target.starts_with("kino_donor::")
        || target == "kino-donor"
        || target.starts_with("kino-donor::")
}

pub fn init(config: &Config) {
    let logger = LOGGER.get_or_init(|| Logger::new(config));
    logger.update(config);
    let _ = log::set_logger(logger);
    log::set_max_level(if config.access_log {
        config.log_level.max(LevelFilter::Info)
    } else {
        config.log_level
    });
}

fn lock_state(state: &Mutex<LoggerState>) -> MutexGuard<'_, LoggerState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn format_record(
    message: &str,
    level: &str,
    target: &str,
    format: LogFormat,
    timestamp: &str,
) -> String {
    match format {
        LogFormat::Text => format!("{timestamp} [donor] {level} {}", escape_text(message)),
        LogFormat::Json => format!(
            "{{\"timestamp\":{},\"level\":{},\"target\":{},\"message\":{}}}",
            json_string(timestamp),
            json_string(level),
            json_string(target),
            json_string(message)
        ),
    }
}

pub fn escape_text(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            ch if is_invisible(ch) => {
                output.push_str(&format!("\\u{:04x}", ch as u32));
            }
            _ => output.push(ch),
        }
    }
    output
}

fn is_invisible(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{ad}'
                | '\u{61c}'
                | '\u{180e}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{feff}'
        )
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
            ch if is_invisible(ch) => {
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
    Timestamp::try_from(time).map_or_else(|_| String::new(), |time| format!("{time:.0}"))
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented
    )]

    use super::{LoggerState, access_allowed, allows, format_record, timestamp_from_unix};
    use crate::config::LogFormat;
    use log::{Level, LevelFilter, Metadata};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn text_escapes_control_characters() {
        let line = format_record(
            "bad\n\r\t\u{0001}\u{2028}\u{202e}\u{2066}\u{200b}\u{feff}",
            "INFO",
            "kino_donor::test",
            LogFormat::Text,
            "2024-02-29T00:00:00Z",
        );
        assert_eq!(
            line,
            "2024-02-29T00:00:00Z [donor] INFO bad\\n\\r\\t\\u0001\\u2028\\u202e\\u2066\\u200b\\ufeff"
        );
    }

    #[test]
    fn json_escapes_control_characters_and_uses_the_real_target() {
        let line = format_record(
            "quote \" slash \\ line\n\u{0001}",
            "WARN",
            "ureq::debug",
            LogFormat::Json,
            "2023-12-31T23:59:59Z",
        );
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            value.get("target").and_then(|value| value.as_str()),
            Some("ureq::debug")
        );
        assert_eq!(
            value.get("message").and_then(|value| value.as_str()),
            Some("quote \" slash \\ line\n\u{0001}")
        );
        assert!(line.contains("\\u0001"));
        assert!(line.contains("\\\""));
    }

    #[test]
    fn external_records_are_limited_to_warn_and_above() {
        let state = LoggerState {
            level: LevelFilter::Trace,
            format: LogFormat::Text,
            access_log: false,
        };
        assert!(allows(Level::Trace, "kino_donor::hub", &state));
        assert!(!allows(Level::Debug, "ureq", &state));
        assert!(!allows(Level::Info, "rustls", &state));
        assert!(allows(Level::Warn, "ureq", &state));
        assert!(allows(Level::Error, "rustls", &state));
        let state = LoggerState {
            level: LevelFilter::Error,
            format: LogFormat::Text,
            access_log: false,
        };
        assert!(!allows(Level::Warn, "ureq", &state));
    }

    #[test]
    fn access_lines_pass_every_level_unless_switched_off() {
        let mut state = LoggerState {
            level: LevelFilter::Off,
            format: LogFormat::Text,
            access_log: true,
        };
        let record = |level, target| Metadata::builder().level(level).target(target).build();
        assert!(access_allowed(
            &record(Level::Info, "kino_donor::serve"),
            &state
        ));
        assert!(!access_allowed(
            &record(Level::Warn, "kino_donor::serve"),
            &state
        ));
        assert!(!access_allowed(
            &record(Level::Info, "kino_donor::hub"),
            &state
        ));
        state.access_log = false;
        assert!(!access_allowed(
            &record(Level::Info, "kino_donor::serve"),
            &state
        ));
    }

    #[test]
    fn timestamps_handle_leap_day_and_year_end() {
        assert_eq!(
            timestamp_from_unix(UNIX_EPOCH + Duration::from_secs(1_709_164_800)),
            "2024-02-29T00:00:00Z"
        );
        assert_eq!(
            timestamp_from_unix(UNIX_EPOCH + Duration::from_secs(1_704_067_199)),
            "2023-12-31T23:59:59Z"
        );
        assert_eq!(
            timestamp_from_unix(UNIX_EPOCH + Duration::from_secs(1_704_067_200)),
            "2024-01-01T00:00:00Z"
        );
        assert_eq!(
            timestamp_from_unix(UNIX_EPOCH - Duration::from_millis(1)),
            "1969-12-31T23:59:59Z"
        );
    }
}
