//! Log lines like `time=… level=INFO msg="http request" status=200` on the
//! standard output, with a level that can change while the program runs.

use std::{
    fmt::Write as _,
    io::Write as _,
    sync::atomic::{AtomicU8, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use tracing::{
    Event, Level, Metadata, Subscriber,
    field::{Field, Visit},
    span,
    subscriber::Interest,
};

use crate::config::LogLevel;

static LEVEL: AtomicU8 = AtomicU8::new(LogLevel::Info as u8);

struct Logger;

/// Called once, by `main`.
pub fn install(level: LogLevel) {
    set_level(level);
    let _ = tracing::subscriber::set_global_default(Logger);
}

pub fn set_level(level: LogLevel) {
    LEVEL.store(level as u8, Ordering::Relaxed);
}

fn is_enabled(level: &Level, target: &str) -> bool {
    let rank = match *level {
        Level::ERROR => LogLevel::Error,
        Level::WARN => LogLevel::Warn,
        Level::INFO => LogLevel::Info,
        _ => LogLevel::Debug,
    };
    // Libraries only get to report problems.
    let ours = target.starts_with("flaresolverr");
    rank as u8 <= LEVEL.load(Ordering::Relaxed)
        && *level != Level::TRACE
        && (ours || rank <= LogLevel::Warn)
}

impl Subscriber for Logger {
    /// Not "always" or "never", which would be remembered for good.
    fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
        Interest::sometimes()
    }

    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        is_enabled(metadata.level(), metadata.target())
    }

    fn event(&self, event: &Event<'_>) {
        let mut line = Line::default();
        event.record(&mut line);
        let text = format!(
            "time={} level={} msg={}{}\n",
            timestamp(SystemTime::now()),
            event.metadata().level(),
            quote(&line.message),
            line.fields
        );
        let _ = std::io::stdout().lock().write_all(text.as_bytes());
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

#[derive(Default)]
struct Line {
    message: String,
    fields: String,
}

impl Line {
    fn add(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            let _ = write!(self.fields, " {}={}", field.name(), quote(value));
        }
    }
}

impl Visit for Line {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.add(field, value);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.add(field, &format!("{value:?}"));
    }
}

/// A value stays bare unless it would break the line or the next field.
fn quote(value: &str) -> String {
    let special = |c: char| c.is_whitespace() || c.is_control() || matches!(c, '"' | '=');
    if value.is_empty() || value.contains(special) {
        format!("{value:?}")
    } else {
        value.to_string()
    }
}

/// RFC 3339 in UTC, to the millisecond.
fn timestamp(now: SystemTime) -> String {
    let now = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let (days, seconds) = (now.as_secs() / 86_400, now.as_secs() % 86_400);
    // Counting from 1 March of year 0 puts the leap day at the end of a year.
    let days = days + 719_468;
    let era_day = days % 146_097;
    let year = (era_day - era_day / 1_460 + era_day / 36_524 - era_day / 146_096) / 365;
    let year_day = era_day - (365 * year + year / 4 - year / 100);
    let month = (5 * year_day + 2) / 153;
    let day = year_day - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = days / 146_097 * 400 + year + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        now.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn dates() {
        for (seconds, want) in [
            (0, "1970-01-01T00:00:00.007Z"),
            (951_782_399, "2000-02-28T23:59:59.007Z"),
            (951_782_400, "2000-02-29T00:00:00.007Z"),
            (1_735_689_599, "2024-12-31T23:59:59.007Z"),
            (4_107_542_400, "2100-03-01T00:00:00.007Z"),
        ] {
            let time = UNIX_EPOCH + Duration::from_millis(seconds * 1000 + 7);
            assert_eq!(timestamp(time), want);
        }
    }

    #[test]
    fn values_never_break_the_line() {
        assert_eq!(quote("plain/1.0"), "plain/1.0");
        assert_eq!(quote(""), r#""""#);
        assert_eq!(quote("a b"), r#""a b""#);
        assert_eq!(quote("a=\"b\"\n"), r#""a=\"b\"\n""#);
    }

    #[test]
    fn libraries_are_quiet_and_the_level_can_change() {
        let ours = "flaresolverr::browser";
        assert!(is_enabled(&Level::INFO, ours) && !is_enabled(&Level::DEBUG, ours));
        assert!(is_enabled(&Level::WARN, "hyper") && !is_enabled(&Level::INFO, "hyper"));
        set_level(LogLevel::Debug);
        assert!(is_enabled(&Level::DEBUG, ours) && !is_enabled(&Level::DEBUG, "hyper"));
        set_level(LogLevel::Error);
        assert!(!is_enabled(&Level::WARN, ours) && is_enabled(&Level::ERROR, ours));
        set_level(LogLevel::Info);
    }
}
