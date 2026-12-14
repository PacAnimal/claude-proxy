//! One log line per request, written once its outcome is known.

use std::time::Instant;

use crate::anthropic::Usage;

#[derive(Debug, Clone)]
pub struct RequestLog {
    kind: &'static str,
    model: String,
    messages: usize,
    tools: usize,
    started: Instant,
}

impl RequestLog {
    #[must_use]
    pub fn new(kind: &'static str, model: String, messages: usize, tools: usize) -> Self {
        Self { kind, model, messages, tools, started: Instant::now() }
    }

    #[must_use]
    pub fn line(&self, status: u16, usage: Usage, stop: &str, extra: &str) -> String {
        let cached = if usage.cache_read_input_tokens > 0 { format!(" cached={}", usage.cache_read_input_tokens) } else { String::new() };
        format!("{} in={} out={}{cached} stop={stop}{extra}", self.prefix(status), usage.input_tokens, usage.output_tokens)
    }

    fn prefix(&self, status: u16) -> String {
        format!("{} {status} {} msgs={} tools={} {:.1}s", self.kind, self.model, self.messages, self.tools, self.started.elapsed().as_secs_f64())
    }

    pub fn write(&self, status: u16, usage: Usage, stop: &str) {
        self.write_with(status, usage, stop, "");
    }

    /// the line with `extra` fields appended
    pub fn write_with(&self, status: u16, usage: Usage, stop: &str, extra: &str) {
        emit(&self.line(status, usage, stop, extra));
    }

    pub fn error(&self, status: u16) {
        emit(&self.prefix(status));
    }

    /// Logs with the outcome last `set`, when dropped; starts as `status`, `usage`, `stop`
    #[must_use]
    pub fn on_drop(self, status: u16, usage: Usage, stop: &'static str) -> PendingLog {
        PendingLog { log: self, outcome: (status, usage, stop) }
    }
}

pub struct PendingLog {
    log: RequestLog,
    outcome: (u16, Usage, &'static str),
}

impl PendingLog {
    pub fn set(&mut self, status: u16, usage: Usage, stop: &'static str) {
        self.outcome = (status, usage, stop);
    }
}

impl Drop for PendingLog {
    fn drop(&mut self) {
        let (status, usage, stop) = self.outcome;
        self.log.write(status, usage, stop);
    }
}

/// Writes a request's line. Tests read the lines written on their own thread through `capture`.
fn emit(line: &str) {
    #[cfg(test)]
    CAPTURED.with_borrow_mut(|lines| lines.as_mut().map(|l| l.push(line.to_string())));
    tracing::info!("{line}");
}

#[cfg(test)]
thread_local! {
    static CAPTURED: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

/// Starts capturing request lines on this thread; `captured` returns them.
#[cfg(test)]
pub fn capture() {
    CAPTURED.set(Some(Vec::new()));
}

#[cfg(test)]
#[must_use]
pub fn captured() -> Vec<String> {
    CAPTURED.with_borrow(|lines| lines.clone().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_carries_the_outcome() {
        let log = RequestLog::new("stream", "big".into(), 12, 3);
        let line = log.line(200, Usage { input_tokens: 100, output_tokens: 5, cache_read_input_tokens: 0 }, "end_turn", "");
        assert!(line.starts_with("stream 200 big msgs=12 tools=3 "), "{line}");
        assert!(line.ends_with("in=100 out=5 stop=end_turn"), "{line}");
    }
}
