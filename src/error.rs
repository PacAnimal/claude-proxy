//! Errors in the shape Anthropic's API reports them.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

/// Claude Code compacts the conversation on exactly this text in a 400, and retries anything else.
static PROMPT_TOO_LONG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"prompt is too long: \d+ tokens > \d+ maximum").unwrap());

/// refusals that are part of normal operation, logged without alarm
static EXPECTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)prompt is too long|characters, more than the|at most \d+ items|rate limit|overloaded|usage limits").unwrap());

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct ProxyError {
    /// HTTP status, or None when the upstream never answered
    pub status: Option<u16>,
    pub message: String,
}

impl ProxyError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self { status: Some(status), message: message.into() }
    }

    pub fn transport(message: impl Into<String>) -> Self {
        Self { status: None, message: message.into() }
    }

    /// worth sending again: no answer, a server error, or a rate limit
    #[must_use]
    pub fn retryable(&self) -> bool {
        self.status.is_none_or(|s| s >= 500 || s == 429)
    }

    pub fn expected(&self) -> bool {
        EXPECTED.is_match(&self.message)
    }

    /// the status and body to send the client
    pub fn to_anthropic(&self) -> (u16, Value) {
        let (status, message) = match PROMPT_TOO_LONG.find(&self.message) {
            Some(m) => (400, m.as_str().to_string()),
            None => (self.status.filter(|s| *s >= 400).unwrap_or(500), self.message.clone()),
        };
        let kind = match status {
            400 => "invalid_request_error",
            401 => "authentication_error",
            403 => "permission_error",
            404 => "not_found_error",
            413 => "request_too_large",
            429 => "rate_limit_error",
            529 => "overloaded_error",
            _ => "api_error",
        };
        (status, json!({"type": "error", "error": {"type": kind, "message": message}}))
    }

    /// a conversation too big to send in one request, reported so Claude Code compacts it
    #[must_use]
    pub fn too_many_messages(count: usize, limit: usize, context_tokens: u64) -> Self {
        Self::new(
            400,
            format!(
                "prompt is too long: {} tokens > {context_tokens} maximum ({count} messages, more than the upstream's {limit})",
                context_tokens + count as u64
            ),
        )
    }
}

impl IntoResponse for ProxyError {
    fn into_response(self) -> Response {
        let (status, body) = self.to_anthropic();
        (StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), axum::Json(body)).into_response()
    }
}

/// one line for an expected refusal, an error for anything else
pub fn log(kind: &str, error: &ProxyError, status: u16) {
    let reason = error.message.split_whitespace().collect::<Vec<_>>().join(" ");
    let reason = crate::text::head(&reason, 300);
    if error.expected() {
        tracing::warn!("{kind} {status} refused upstream: {reason}");
    } else {
        tracing::error!("{kind} {status} failed: {reason}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_too_long_becomes_the_400_claude_code_compacts_on() {
        let e = ProxyError::new(500, "upstream rejected model 'm' (HTTP 400): prompt is too long: 1012388 tokens > 1000000 maximum");
        assert_eq!(
            e.to_anthropic(),
            (400, json!({"type": "error", "error": {"type": "invalid_request_error", "message": "prompt is too long: 1012388 tokens > 1000000 maximum"}}))
        );
    }

    #[test]
    fn other_errors_keep_an_anthropic_shape() {
        for (status, kind) in [(Some(429), "rate_limit_error"), (Some(503), "api_error"), (None, "api_error"), (Some(200), "api_error")] {
            let (code, body) = ProxyError { status, message: "boom".into() }.to_anthropic();
            assert!(code >= 400);
            assert_eq!(body["error"]["type"], kind);
        }
    }

    #[test]
    fn too_many_messages_becomes_the_prompt_too_long_claude_code_compacts_on() {
        let (status, body) = ProxyError::too_many_messages(2002, 2000, 1_000_000).to_anthropic();
        assert_eq!(status, 400);
        let message = body["error"]["message"].as_str().unwrap();
        assert!(PROMPT_TOO_LONG.is_match(message) && message.len() == PROMPT_TOO_LONG.find(message).unwrap().len());
        let numbers: Vec<u64> = message.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect();
        assert!(numbers[0] > numbers[1]);
    }

    #[test]
    fn only_server_errors_rate_limits_and_silence_are_retryable() {
        assert!(ProxyError::transport("reset").retryable());
        assert!(ProxyError::new(502, "x").retryable() && ProxyError::new(429, "x").retryable());
        assert!(!ProxyError::new(400, "x").retryable());
    }

    #[test]
    fn expected_refusals_are_recognised() {
        assert!(ProxyError::new(400, "prompt is too long: 2 tokens > 1 maximum").expected());
        assert!(!ProxyError::new(500, "something odd").expected());
    }
}
