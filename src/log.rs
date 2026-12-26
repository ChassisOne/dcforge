//! Log output on stderr in upstream's formats: plain text, text for terminals, and JSON events.

use crate::js::{stringify, Obj};
use serde_json::Value;
use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level {
    Trace = 1,
    Debug = 2,
    Info = 3,
    Warning = 4,
    Error = 5,
    /// Above all messages.
    Silent = 6,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Format {
    Text,
    Json,
}

struct Inner {
    level: Level,
    format: Format,
    terminal: bool,
    start: u64,
    secrets: Vec<String>,
}

#[derive(Clone)]
pub struct Log {
    inner: Arc<Inner>,
    channel: Option<&'static str>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl Log {
    pub fn new(level: Level, format: Format, mut secrets: Vec<String>) -> Self {
        secrets.retain(|s| !s.is_empty());
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        let terminal = std::io::stdout().is_terminal();
        Log {
            inner: Arc::new(Inner {
                level,
                format,
                terminal,
                start: now(),
                secrets,
            }),
            channel: None,
        }
    }

    /// A log that drops everything.
    pub fn silent() -> Self {
        Log::new(Level::Silent, Format::Text, Vec::new())
    }

    /// The log for the output of lifecycle commands.
    pub fn lifecycle(&self) -> Self {
        Log {
            inner: self.inner.clone(),
            channel: Some("postCreate"),
        }
    }

    pub fn is_json(&self) -> bool {
        self.inner.format == Format::Json
    }

    pub fn has_secrets(&self) -> bool {
        !self.inner.secrets.is_empty()
    }

    /// Whether child processes can write to our stderr directly instead of through the log.
    pub fn passes_through(&self) -> bool {
        !self.is_json()
            && !self.has_secrets()
            && self.inner.terminal
            && std::io::stderr().is_terminal()
    }

    /// The length of the end of the text that could be the start of a secret.
    pub fn secret_start(&self, text: &str) -> usize {
        let start = |secret: &String| {
            let ends = secret.char_indices().map(|(i, _)| i).rev();
            ends.into_iter().find(|&i| text.ends_with(&secret[..i]))
        };
        let starts = self.inner.secrets.iter().filter_map(start);
        starts.max().unwrap_or(0)
    }

    pub fn mask(&self, text: &str) -> String {
        self.inner
            .secrets
            .iter()
            .fold(text.to_owned(), |t, s| t.replace(s, "********"))
    }

    fn emit(&self, kind: &str, level: Level, text: &str, started: Option<u64>) {
        let time = now();
        let text = self.mask(text);
        if self.is_json() {
            let mut e = Obj::new();
            e.insert("type".into(), kind.into());
            e.insert("level".into(), (level as u8).into());
            e.insert("timestamp".into(), time.into());
            e.insert("text".into(), text.into());
            if let Some(started) = started {
                e.insert("startTimestamp".into(), started.into());
            }
            return self.emit_json(e);
        }
        if level < self.inner.level || (kind == "stop" && self.inner.level > Level::Debug) {
            return;
        }
        let label = match kind {
            "start" => "Start: ".to_owned(),
            "stop" => format!("Stop ({} ms): ", time - started.unwrap_or(time)),
            _ => String::new(),
        };
        let line = if !self.inner.terminal {
            let text = strip_escapes(&text);
            format!("[{}] {label}{}\n", iso_time(time), strip_line_end(&text))
        } else if kind == "raw" {
            text
        } else {
            let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
            let elapsed = time - self.inner.start;
            format!("[{elapsed} ms] {label}{}\r\n", strip_line_end(&text))
        };
        write_stderr(&line);
    }

    fn emit_json(&self, mut event: Obj) {
        if let Some(channel) = self.channel {
            event.insert("channel".into(), channel.into());
        }
        write_stderr(&(stringify(&Value::Object(event)) + "\n"));
    }

    pub fn write(&self, text: &str, level: Level) {
        self.emit("text", level, text, None);
    }

    pub fn debug(&self, text: &str) {
        self.write(text, Level::Debug);
    }

    pub fn error(&self, text: &str) {
        self.write(text, Level::Error);
    }

    /// Output of a command that is passed on as is.
    pub fn raw(&self, text: &str) {
        self.emit("raw", Level::Info, text, None);
    }

    pub fn start(&self, text: &str, level: Level) -> u64 {
        self.emit("start", level, text, None);
        now()
    }

    pub fn stop(&self, text: &str, started: u64, level: Level) {
        self.emit("stop", level, text, Some(started));
    }

    /// Progress is only reported in the JSON format.
    pub fn progress(&self, name: &str, status: &str, detail: Option<&str>) {
        if !self.is_json() {
            return;
        }
        let mut e = Obj::new();
        e.insert("type".into(), "progress".into());
        e.insert("name".into(), name.into());
        e.insert("status".into(), status.into());
        if let Some(detail) = detail {
            e.insert("stepDetail".into(), self.mask(detail).into());
        }
        self.emit_json(e);
    }
}

fn write_stderr(text: &str) {
    // Nothing useful can be done when stderr is closed.
    let _ = std::io::stderr().lock().write_all(text.as_bytes());
}

fn strip_line_end(text: &str) -> &str {
    let text = text.strip_suffix('\n').unwrap_or(text);
    text.strip_suffix('\r').unwrap_or(text)
}

/// Removes CSI sequences.
fn strip_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("\x1b[") {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 2..];
        match tail.find(|c: char| !(' '..='?').contains(&c)) {
            Some(end) if ('@'..='~').contains(&tail[end..].chars().next().unwrap()) => {
                rest = &tail[end + 1..];
            }
            _ => {
                out.push_str("\x1b[");
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Formats milliseconds since the epoch like `Date.prototype.toISOString`.
fn iso_time(ms: u64) -> String {
    let (days, day_ms) = ((ms / 86_400_000) as i64, ms % 86_400_000);
    // Civil from days, see https://howardhinnant.github.io/date_algorithms.html.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (h, m, s) = (day_ms / 3_600_000, day_ms / 60_000 % 60, day_ms / 1000 % 60);
    format!(
        "{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{:03}Z",
        day_ms % 1000
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_time() {
        assert_eq!(iso_time(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_time(1_709_210_096_789), "2024-02-29T12:34:56.789Z");
    }

    #[test]
    fn finds_starts_of_secrets() {
        let secrets = vec!["secret".into(), "a\nb".into()];
        let log = Log::new(Level::Error, Format::Text, secrets);
        assert_eq!(log.secret_start("x sec"), 3);
        assert_eq!(log.secret_start("x\na\n"), 2);
        assert_eq!(log.secret_start("x secret"), 0);
        assert_eq!(log.secret_start("x"), 0);
        assert_eq!(log.mask("a\nb secret"), "******** ********");
    }

    #[test]
    fn strips_escapes() {
        assert_eq!(strip_escapes("\x1b[1ma\x1b[38;2;1;2;3mb\x1b[0m"), "ab");
    }
}
