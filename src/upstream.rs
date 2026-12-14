//! The OpenAI-compatible upstream.

use std::pin::Pin;
use std::time::Duration;

use futures::{Stream, StreamExt};
use serde_json::Value;

use crate::error::ProxyError;
use crate::openai::{ChatCompletion, ChatRequest, Chunk};

pub type ChunkStream = Pin<Box<dyn Stream<Item = Result<Chunk, ProxyError>> + Send>>;

#[derive(Clone)]
pub struct Upstream {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl Upstream {
    pub fn new(base_url: &str, api_key: &str) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder().connect_timeout(Duration::from_secs(30)).build()?;
        Ok(Self { http, base_url: base_url.trim_end_matches('/').to_string(), api_key: api_key.to_string() })
    }

    #[must_use]
    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    #[must_use]
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    async fn post(&self, request: &ChatRequest) -> Result<reqwest::Response, ProxyError> {
        let response = self
            .http
            .post(format!("{}/chat/completions", self.base_url))
            .bearer_auth(&self.api_key)
            .json(request)
            .send()
            .await
            .map_err(|e| ProxyError::transport(format!("upstream request failed: {e}")))?;
        let status = response.status().as_u16();
        if status >= 400 {
            let body = response.text().await.unwrap_or_default();
            return Err(ProxyError::new(status, format!("upstream HTTP {status}: {}", error_message(&body))));
        }
        Ok(response)
    }

    pub async fn complete(&self, request: &ChatRequest) -> Result<ChatCompletion, ProxyError> {
        let owned;
        let request = if request.stream {
            owned = ChatRequest { stream: false, stream_options: None, ..request.clone() };
            &owned
        } else {
            request
        };
        let body = self.post(request).await?.text().await.map_err(|e| ProxyError::transport(format!("upstream reply failed: {e}")))?;
        let value: Value = serde_json::from_str(&body).map_err(|e| ProxyError::new(502, format!("upstream sent no JSON ({e}): {}", clip(&body))))?;
        if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
            return Err(stream_error(error));
        }
        serde_json::from_value(value).map_err(|e| ProxyError::new(502, format!("unexpected upstream reply: {e}")))
    }

    pub async fn stream(&self, request: &ChatRequest) -> Result<ChunkStream, ProxyError> {
        let response = self.post(request).await?;
        Ok(chunks(response.bytes_stream().map(|b| b.map_err(|e| ProxyError::transport(format!("upstream stream failed: {e}"))))))
    }
}

/// Chat completion chunks from an SSE byte stream. An `{"error": ...}` event fails the stream; `[DONE]` ends it.
pub fn chunks<S>(bytes: S) -> ChunkStream
where
    S: Stream<Item = Result<bytes::Bytes, ProxyError>> + Send + 'static,
{
    Box::pin(async_stream::stream! {
        let mut bytes = Box::pin(bytes);
        let mut buffer: Vec<u8> = Vec::new();
        let mut data = String::new();
        // bytes of `buffer` already searched for a newline
        let mut scanned = 0;
        loop {
            while let Some(newline) = buffer[scanned..].iter().position(|b| *b == b'\n').map(|i| scanned + i) {
                scanned = 0;
                let line: Vec<u8> = buffer.drain(..=newline).collect();
                let line = String::from_utf8_lossy(&line);
                let line = line.trim_end_matches(['\r', '\n']);
                if let Some(value) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(value.strip_prefix(' ').unwrap_or(value));
                } else if line.is_empty() && !data.is_empty() {
                    match parse_event(&std::mem::take(&mut data)) {
                        Event::Chunk(chunk) => yield Ok(chunk),
                        Event::Done => return,
                        Event::Error(error) => { yield Err(error); return; }
                        Event::Skip => {}
                    }
                }
            }
            match bytes.next().await {
                Some(Ok(more)) => {
                    scanned = buffer.len();
                    buffer.extend_from_slice(&more);
                }
                Some(Err(error)) => { yield Err(error); return; }
                None => break,
            }
        }
        if !data.is_empty() {
            match parse_event(&data) {
                Event::Chunk(chunk) => yield Ok(chunk),
                Event::Error(error) => yield Err(error),
                Event::Done | Event::Skip => {}
            }
        }
    })
}

enum Event {
    Chunk(Chunk),
    Done,
    Error(ProxyError),
    Skip,
}

fn parse_event(data: &str) -> Event {
    if data.trim() == "[DONE]" {
        return Event::Done;
    }
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        tracing::warn!("skipped an unreadable upstream event: {}", clip(data));
        return Event::Skip;
    };
    if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
        return Event::Error(stream_error(error));
    }
    match serde_json::from_value(value) {
        Ok(chunk) => Event::Chunk(chunk),
        Err(e) => {
            tracing::warn!("skipped an unexpected upstream event ({e}): {}", clip(data));
            Event::Skip
        }
    }
}

/// An error the upstream reported in place of an answer
fn stream_error(error: &Value) -> ProxyError {
    let message = error["message"].as_str().map_or_else(|| error.to_string(), String::from);
    let status = error["code"].as_u64().and_then(|c| u16::try_from(c).ok()).filter(|c| *c >= 400).unwrap_or(match error["type"].as_str() {
        Some("invalid_request_error") => 400,
        Some("rate_limit_error") => 429,
        _ => 500,
    });
    ProxyError::new(status, message)
}

/// the message in an error body: `OpenAI`'s `{"error": {"message"}}`, a `{"detail"}`, or the raw text
fn error_message(body: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return clip(body);
    };
    match (value.get("error"), value.get("detail")) {
        (Some(Value::String(message)), _) => message.clone(),
        (Some(error), _) if error["message"].is_string() => error["message"].as_str().unwrap_or_default().to_string(),
        (_, Some(Value::String(detail))) => detail.clone(),
        (_, Some(detail)) => clip(&detail.to_string()),
        _ => clip(body),
    }
}

fn clip(text: &str) -> String {
    crate::text::head(text, 500).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn read(frames: &[&str]) -> Vec<Result<Chunk, ProxyError>> {
        let parts: Vec<Result<bytes::Bytes, ProxyError>> = frames.iter().map(|f| Ok(bytes::Bytes::from(f.to_string()))).collect();
        chunks(futures::stream::iter(parts)).collect().await
    }

    #[tokio::test]
    async fn events_split_across_reads_are_put_back_together() {
        let out = read(&["data: {\"choices\":[{\"delta\":{\"content\":\"he", "llo\"}}]}\r\n\r\ndata: [DONE]\n\n", "data: {}\n\n"]).await;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].as_ref().unwrap().choices[0].delta.content.as_deref(), Some("hello"));
    }

    #[tokio::test]
    async fn an_error_event_fails_the_stream() {
        let out = read(&["data: {\"error\": {\"type\": \"invalid_request_error\", \"message\": \"prompt is too long: 2 tokens > 1 maximum\"}}\n\n"]).await;
        let error = out[0].as_ref().unwrap_err();
        assert_eq!((error.status, error.message.as_str()), (Some(400), "prompt is too long: 2 tokens > 1 maximum"));
    }

    #[tokio::test]
    async fn comments_and_unknown_events_are_skipped() {
        let out = read(&[": keepalive\n\nevent: x\ndata: not json\n\ndata: {\"usage\":{\"prompt_tokens\":3}}\n\n"]).await;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].as_ref().unwrap().usage.unwrap().prompt_tokens, 3);
    }

    #[test]
    fn error_messages_are_read_from_any_common_shape() {
        assert_eq!(error_message(r#"{"error":{"message":"bad"}}"#), "bad");
        assert_eq!(error_message(r#"{"detail":"nope"}"#), "nope");
        assert!(error_message(r#"{"detail":[{"msg":"List should have at most 2000 items"}]}"#).contains("at most 2000 items"));
        assert_eq!(error_message("plain"), "plain");
    }
}
