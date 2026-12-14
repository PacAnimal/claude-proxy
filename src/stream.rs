//! `OpenAI` chat completion chunks -> Anthropic server-sent events.

use std::collections::HashMap;
use std::convert::Infallible;
use std::time::Duration;

use bytes::Bytes;
use futures::future::BoxFuture;
use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::anthropic::{ToolCall, Usage, message_id};
use crate::error::{self, ProxyError};
use crate::openai::Chunk;
use crate::requestlog::RequestLog;
use crate::response::{stop_reason, tool_input};
use crate::upstream::ChunkStream;

/// Silence after which a ping goes out. Some upstreams send a tool call's arguments only once complete, so writing a
/// big file can leave the stream silent for minutes, and something between here and the client gives up on it.
pub const PING_EVERY: Duration = Duration::from_secs(15);
/// how long to wait after `finish_reason` for the usage chunk
const DRAIN_FOR: Duration = Duration::from_secs(30);

/// Reviews the streamed tool calls before the reply ends; its value goes on `message_delta` as `safeguard_results`.
pub type Review = Box<dyn FnOnce(Vec<ToolCall>) -> BoxFuture<'static, Value> + Send>;

#[must_use]
pub fn sse(event: &Value) -> Bytes {
    Bytes::from(format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap_or("message")))
}

#[must_use]
pub fn ping() -> Value {
    json!({"type": "ping"})
}

#[must_use]
pub fn message_start(model: &str) -> Value {
    json!({"type": "message_start", "message": {
        "id": message_id(), "type": "message", "role": "assistant", "model": model, "content": [],
        "stop_reason": null, "stop_sequence": null, "usage": Usage::default().to_json(),
    }})
}

#[must_use]
pub fn message_end(stop_reason: &str, usage: Usage, safeguard_results: Option<Value>) -> [Value; 2] {
    let mut delta = json!({"stop_reason": stop_reason, "stop_sequence": null});
    if let Some(results) = safeguard_results {
        delta["safeguard_results"] = results;
    }
    [json!({"type": "message_delta", "delta": delta, "usage": usage.to_json()}), json!({"type": "message_stop"})]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sequential {
    Thinking,
    Text,
}

struct OpenTool {
    index: u32,
    id: String,
    name: String,
    arguments: String,
    closed: bool,
}

/// Content block bookkeeping for one streamed reply.
#[derive(Default)]
pub struct Translator {
    next_index: u32,
    /// the open thinking or text block; a change of kind closes it
    sequential: Option<(Sequential, u32)>,
    /// tool blocks by upstream tool call index, open until the reply ends
    tools: HashMap<u32, OpenTool>,
    done_tools: Vec<OpenTool>,
    usage: Usage,
    finish_reason: Option<String>,
    text_started: bool,
}

impl Translator {
    pub fn push(&mut self, chunk: Chunk, out: &mut Vec<Value>) {
        if let Some(usage) = chunk.usage {
            self.usage = usage.to_anthropic();
        }
        for choice in chunk.choices {
            // reasoning goes before the answer; any that follows text is left out
            if let Some(reasoning) = choice.delta.reasoning_content.filter(|r| !r.is_empty() && !self.text_started) {
                let index = self.sequential_block(Sequential::Thinking, out);
                out.push(json!({"type": "content_block_delta", "index": index, "delta": {"type": "thinking_delta", "thinking": reasoning}}));
            }
            if let Some(text) = choice.delta.content.filter(|t| !t.is_empty()) {
                self.text_started = true;
                let index = self.sequential_block(Sequential::Text, out);
                out.push(json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": text}}));
            }
            for call in choice.delta.tool_calls.into_iter().flatten() {
                let function = call.function.unwrap_or_default();
                // some upstreams reuse index 0 for every call and tell them apart by id
                let new_call = match (self.tools.get(&call.index), &call.id) {
                    (None, _) => true,
                    (Some(open), Some(id)) => !id.is_empty() && *id != open.id,
                    (Some(_), None) => false,
                };
                if new_call {
                    self.close_sequential(out);
                    if let Some(mut previous) = self.tools.remove(&call.index) {
                        out.push(json!({"type": "content_block_stop", "index": previous.index}));
                        previous.closed = true;
                        self.done_tools.push(previous);
                    }
                    let open = OpenTool {
                        index: self.take_index(),
                        id: call.id.filter(|i| !i.is_empty()).unwrap_or_else(|| format!("toolu_{}", crate::anthropic::short_id())),
                        name: function.name.clone().unwrap_or_default(),
                        arguments: String::new(),
                        closed: false,
                    };
                    out.push(json!({"type": "content_block_start", "index": open.index, "content_block": {"type": "tool_use", "id": open.id, "name": open.name, "input": {}}}));
                    self.tools.insert(call.index, open);
                }
                let open = self.tools.get_mut(&call.index).expect("opened above");
                if let Some(arguments) = function.arguments.filter(|a| !a.is_empty()) {
                    open.arguments.push_str(&arguments);
                    out.push(json!({"type": "content_block_delta", "index": open.index, "delta": {"type": "input_json_delta", "partial_json": arguments}}));
                }
            }
            if let Some(reason) = choice.finish_reason {
                self.finish_reason.get_or_insert(reason);
            }
        }
    }

    #[must_use]
    pub fn finished(&self) -> bool {
        self.finish_reason.is_some()
    }

    /// closes every open block; returns the stop reason, the usage and the tool calls made
    pub fn close(&mut self, out: &mut Vec<Value>) -> (&'static str, Usage, Vec<ToolCall>) {
        self.close_sequential(out);
        if self.next_index == 0 {
            // a reply always carries a block, even an empty one
            let index = self.sequential_block(Sequential::Text, out);
            out.push(json!({"type": "content_block_stop", "index": index}));
            self.sequential = None;
        }
        let mut tools: Vec<OpenTool> = self.done_tools.drain(..).chain(self.tools.drain().map(|(_, t)| t)).collect();
        tools.sort_by_key(|t| t.index);
        for tool in tools.iter().filter(|t| !t.closed) {
            out.push(json!({"type": "content_block_stop", "index": tool.index}));
        }
        let calls = tools.into_iter().map(|t| ToolCall { id: t.id, name: t.name, input: tool_input(&t.arguments) }).collect();
        (stop_reason(self.finish_reason.as_deref()), self.usage, calls)
    }

    fn sequential_block(&mut self, kind: Sequential, out: &mut Vec<Value>) -> u32 {
        match self.sequential {
            Some((open, index)) if open == kind => index,
            _ => {
                self.close_sequential(out);
                let index = self.take_index();
                let block = match kind {
                    Sequential::Thinking => json!({"type": "thinking", "thinking": "", "signature": ""}),
                    Sequential::Text => json!({"type": "text", "text": ""}),
                };
                out.push(json!({"type": "content_block_start", "index": index, "content_block": block}));
                self.sequential = Some((kind, index));
                index
            }
        }
    }

    fn close_sequential(&mut self, out: &mut Vec<Value>) {
        if let Some((_, index)) = self.sequential.take() {
            out.push(json!({"type": "content_block_stop", "index": index}));
        }
    }

    fn take_index(&mut self) -> u32 {
        self.next_index += 1;
        self.next_index - 1
    }
}

/// A stream's items, with None whenever it has been silent for `every`.
pub fn with_pings<S: Stream + Unpin>(mut stream: S, every: Duration) -> impl Stream<Item = Option<S::Item>> {
    async_stream::stream! {
        loop {
            match timeout(every, stream.next()).await {
                Ok(Some(item)) => yield Some(item),
                Ok(None) => break,
                Err(_) => yield None,
            }
        }
    }
}

/// Waits for `future`, yielding pings while it runs.
pub fn ping_while<T: Send + 'static>(future: BoxFuture<'static, T>) -> impl Stream<Item = Option<T>> {
    with_pings(Box::pin(futures::stream::once(future)), PING_EVERY)
}

/// Anthropic SSE for an upstream chunk stream. The request is logged once its outcome is known, or as a client
/// disconnect if the client leaves first.
pub fn events(chunks: ChunkStream, model: String, review: Option<Review>, log: RequestLog) -> impl Stream<Item = Result<Bytes, Infallible>> {
    async_stream::stream! {
        let mut log = log.on_drop(499, Usage::default(), "client_disconnected");
        yield Ok(sse(&message_start(&model)));
        yield Ok(sse(&ping()));
        let mut translator = Translator::default();
        let mut pinged = std::pin::pin!(with_pings(chunks, PING_EVERY));
        let mut out = Vec::new();
        while let Some(item) = pinged.next().await {
            match item {
                None => yield Ok(sse(&ping())),
                Some(Ok(chunk)) => {
                    translator.push(chunk, &mut out);
                    for event in out.drain(..) {
                        yield Ok(sse(&event));
                    }
                    if translator.finished() {
                        break;
                    }
                }
                Some(Err(e)) => {
                    // once headers are out, a failure is an `error` event that ends the stream
                    let (status, body) = e.to_anthropic();
                    error::log("stream", &e, status);
                    log.set(status, Usage::default(), "error");
                    yield Ok(sse(&body));
                    return;
                }
            }
        }
        if translator.finished() {
            drain_usage(&mut pinged, &mut translator).await;
        }
        let (stop, usage, calls) = translator.close(&mut out);
        for event in out.drain(..) {
            yield Ok(sse(&event));
        }
        let mut results = None;
        if let Some(review) = review {
            let mut verdicts = std::pin::pin!(ping_while(review(calls)));
            while let Some(item) = verdicts.next().await {
                match item {
                    None => yield Ok(sse(&ping())),
                    Some(value) => results = Some(value),
                }
            }
        }
        log.set(200, usage, stop);
        for event in message_end(stop, usage, results) {
            yield Ok(sse(&event));
        }
    }
}

/// Reads what follows `finish_reason`, for the usage chunk. Bounded, and never fatal: the answer is complete.
async fn drain_usage<S>(stream: &mut S, translator: &mut Translator)
where
    S: Stream<Item = Option<Result<Chunk, ProxyError>>> + Unpin,
{
    let read = async {
        while let Some(item) = stream.next().await {
            match item {
                Some(Ok(chunk)) => translator.push(chunk, &mut Vec::new()),
                Some(Err(e)) => return Err(e),
                None => {}
            }
        }
        Ok(())
    };
    match timeout(DRAIN_FOR, read).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!("stream ended badly after its answer, usage may be missing: {e}"),
        Err(_) => tracing::warn!("no end to the stream {DRAIN_FOR:?} after its answer, usage may be missing"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn chunk(delta: &Value, finish: Option<&str>) -> Result<Chunk, ProxyError> {
        serde_json::from_value(json!({"choices": [{"delta": delta, "finish_reason": finish}]})).map_err(|e| ProxyError::transport(e.to_string()))
    }

    /// an upstream that sends `items`, each after its pause, and records whether it was dropped
    fn upstream(items: Vec<(Duration, Result<Chunk, ProxyError>)>, then_hang: bool, dropped: Arc<AtomicBool>) -> ChunkStream {
        struct Flag(Arc<AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        Box::pin(async_stream::stream! {
            let _flag = Flag(dropped);
            for (pause, item) in items {
                tokio::time::sleep(pause).await;
                yield item;
            }
            if then_hang {
                std::future::pending::<()>().await;
            }
        })
    }

    async fn collect(chunks: ChunkStream, review: Option<Review>) -> Vec<Value> {
        let log = RequestLog::new("stream", "m".into(), 1, 0);
        events(chunks, "m".into(), review, log)
            .map(|b| {
                let b = b.unwrap();
                let text = std::str::from_utf8(&b).unwrap();
                serde_json::from_str(text.split("data: ").nth(1).unwrap().trim()).unwrap()
            })
            .collect()
            .await
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_stream_gets_pings_and_loses_nothing() {
        let dropped = Arc::new(AtomicBool::new(false));
        let items = vec![
            (Duration::ZERO, chunk(&json!({"content": "a"}), None)),
            (Duration::from_secs(40), chunk(&json!({"content": "b"}), None)),
            (Duration::ZERO, chunk(&json!({}), Some("stop"))),
        ];
        let out = collect(upstream(items, false, dropped.clone()), None).await;
        assert!(out.iter().filter(|e| e["type"] == "ping").count() >= 3);
        assert_eq!(out.iter().filter_map(|e| e["delta"]["text"].as_str()).collect::<String>(), "ab");
        assert_eq!(out.last().unwrap()["type"], "message_stop");
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn an_upstream_that_never_ends_after_its_answer_is_closed_after_the_drain() {
        let dropped = Arc::new(AtomicBool::new(false));
        let items = vec![(Duration::ZERO, chunk(&json!({"content": "hi"}), None)), (Duration::ZERO, chunk(&json!({}), Some("stop")))];
        let out = collect(upstream(items, true, dropped.clone()), None).await;
        assert_eq!(out.last().unwrap()["type"], "message_stop");
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn usage_sent_after_finish_reason_is_reported() {
        let usage = Ok(serde_json::from_value(json!({"choices": [], "usage": {"prompt_tokens": 17, "completion_tokens": 3}})).unwrap());
        let items = vec![(Duration::ZERO, chunk(&json!({"content": "hi"}), Some("stop"))), (Duration::ZERO, usage)];
        let out = collect(upstream(items, false, Arc::default()), None).await;
        let end = out.iter().find(|e| e["type"] == "message_delta").unwrap();
        assert_eq!((end["usage"]["input_tokens"].as_u64(), end["usage"]["output_tokens"].as_u64()), (Some(17), Some(3)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_after_the_answer_still_ends_the_message() {
        let items = vec![(Duration::ZERO, chunk(&json!({"content": "hi"}), Some("stop"))), (Duration::ZERO, Err(ProxyError::transport("reset")))];
        let out = collect(upstream(items, false, Arc::default()), None).await;
        assert_eq!(out.last().unwrap()["type"], "message_stop");
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_after_streaming_started_is_an_anthropic_error_event() {
        let dropped = Arc::new(AtomicBool::new(false));
        let refusal = ProxyError::new(400, "upstream: prompt is too long: 5 tokens > 1 maximum");
        let out = collect(upstream(vec![(Duration::from_secs(10), Err(refusal))], false, dropped.clone()), None).await;
        assert_eq!(
            out.last().unwrap(),
            &json!({"type": "error", "error": {"type": "invalid_request_error", "message": "prompt is too long: 5 tokens > 1 maximum"}})
        );
        assert!(out.iter().all(|e| e["type"] != "message_stop"));
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_leaving_mid_stream_closes_the_upstream_and_logs_once() {
        crate::requestlog::capture();
        let dropped = Arc::new(AtomicBool::new(false));
        let log = RequestLog::new("stream", "m".into(), 1, 0);
        let mut stream = Box::pin(events(upstream(vec![], true, dropped.clone()), "m".into(), None, log));
        // message_start, ping, then a ping for the silent upstream: by now it is open
        for _ in 0..3 {
            stream.next().await.unwrap().unwrap();
        }
        assert!(!dropped.load(Ordering::SeqCst));
        drop(stream);
        assert!(dropped.load(Ordering::SeqCst));
        let lines = crate::requestlog::captured();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("stream 499 m ") && lines[0].ends_with("stop=client_disconnected"), "{lines:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_review_is_pinged_through_and_its_results_end_the_message() {
        let items = vec![
            (Duration::ZERO, chunk(&json!({"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "Bash", "arguments": "{\"command\":"}}]}), None)),
            (Duration::ZERO, chunk(&json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"ls\"}"}}]}), Some("tool_calls"))),
        ];
        let review: Review = Box::new(|calls| {
            async move {
                tokio::time::sleep(Duration::from_secs(40)).await;
                json!(calls.iter().map(|c| format!("{}:{}", c.id, c.input["command"].as_str().unwrap())).collect::<Vec<_>>())
            }
            .boxed()
        });
        let out = collect(upstream(items, false, Arc::default()), Some(review)).await;
        let end = out.iter().position(|e| e["type"] == "message_delta").unwrap();
        assert!(out[..end].iter().rev().take(2).all(|e| e["type"] == "ping"));
        assert_eq!(out[end]["delta"]["safeguard_results"], json!(["c1:ls"]));
    }

    #[test]
    fn a_reply_with_no_content_still_has_a_text_block() {
        let mut translator = Translator::default();
        let mut out = Vec::new();
        translator.push(serde_json::from_value(json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})).unwrap(), &mut out);
        translator.close(&mut out);
        assert_eq!(out.iter().map(|e| e["type"].as_str().unwrap()).collect::<Vec<_>>(), ["content_block_start", "content_block_stop"]);
    }

    #[test]
    fn reasoning_after_the_text_has_started_is_left_out() {
        let mut translator = Translator::default();
        let mut out = Vec::new();
        for delta in [json!({"reasoning_content": "a"}), json!({"content": "b"}), json!({"reasoning_content": "c"}), json!({"content": "d"})] {
            translator.push(serde_json::from_value(json!({"choices": [{"delta": delta}]})).unwrap(), &mut out);
        }
        translator.close(&mut out);
        let starts: Vec<&str> = out.iter().filter(|e| e["type"] == "content_block_start").map(|e| e["content_block"]["type"].as_str().unwrap()).collect();
        assert_eq!(starts, ["thinking", "text"]);
        assert!(!out.iter().any(|e| e["delta"]["thinking"] == "c"));
    }

    #[test]
    fn calls_that_share_an_index_are_told_apart_by_id() {
        let mut translator = Translator::default();
        let mut out = Vec::new();
        for id in ["a", "b"] {
            translator.push(
                serde_json::from_value(json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": id, "function": {"name": "X", "arguments": "{}"}}]}}]}))
                    .unwrap(),
                &mut out,
            );
        }
        let (_, _, calls) = translator.close(&mut out);
        assert_eq!(calls.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        let stops: Vec<u64> = out.iter().filter(|e| e["type"] == "content_block_stop").map(|e| e["index"].as_u64().unwrap()).collect();
        assert_eq!(stops, [0, 1]);
    }
}
