//! End-to-end tests: the real server in front of a scripted fake upstream, over real HTTP.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use claude_proxy::config::Config;
use claude_proxy::server::{App, router};

/// What the fake upstream does for one request.
enum Reply {
    /// SSE frames, each sent after the given pause
    Stream(Vec<(Duration, Value)>),
    Json(Value),
    Status(u16, Value),
    Hang,
}

#[derive(Default)]
struct Fake {
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<Value>>,
    searches: Mutex<Vec<Value>>,
    search_hits: Mutex<Value>,
}

type Shared = Arc<Fake>;

async fn completions(State(fake): State<Shared>, axum::Json(body): axum::Json<Value>) -> Response {
    fake.requests.lock().unwrap().push(body);
    let reply = fake.replies.lock().unwrap().pop_front().expect("an unexpected upstream request");
    match reply {
        Reply::Json(value) => axum::Json(value).into_response(),
        Reply::Status(status, value) => (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(value)).into_response(),
        Reply::Hang => {
            std::future::pending::<()>().await;
            unreachable!()
        }
        Reply::Stream(frames) => {
            let events = async_stream::stream! {
                for (pause, frame) in frames {
                    tokio::time::sleep(pause).await;
                    yield Ok::<_, std::convert::Infallible>(format!("data: {frame}\n\n"));
                }
                yield Ok("data: [DONE]\n\n".to_string());
            };
            ([("content-type", "text/event-stream")], Body::from_stream(events)).into_response()
        }
    }
}

async fn mcp(State(fake): State<Shared>, axum::Json(body): axum::Json<Value>) -> Response {
    fake.searches.lock().unwrap().push(body);
    let hits = fake.search_hits.lock().unwrap().clone();
    let payload = json!({"jsonrpc": "2.0", "id": 1, "result": {"content": [{"type": "text", "text": json!({"results": hits}).to_string()}]}});
    ([("content-type", "text/event-stream")], format!("event: message\ndata: {payload}\n\n")).into_response()
}

struct Harness {
    fake: Shared,
    url: String,
    http: reqwest::Client,
}

impl Harness {
    async fn start(replies: Vec<Reply>) -> Self {
        let fake: Shared = Arc::new(Fake { replies: Mutex::new(replies.into()), ..Default::default() });
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_url = format!("http://{}", upstream.local_addr().unwrap());
        let fake_app = Router::new().route("/v1/chat/completions", post(completions)).route("/mcp", post(mcp)).with_state(fake.clone());
        tokio::spawn(async move { axum::serve(upstream, fake_app).await.unwrap() });

        let mut config: Config = toml::from_str(&format!(
            r#"
            [upstream]
            base_url = "{upstream_url}/v1"
            max_messages = 50
            [models]
            default = "big"
            classifier = "small"
            routes = [{{ contains = "haiku", model = "small" }}]
            [classifier]
            hedge_after_seconds = 0.2
            budget_seconds = 2.0
            retry_pause_seconds = 0.01
            [web_search]
            mcp_url = "{upstream_url}/mcp"
            [judge]
            models = ["small", "mid"]
            "#
        ))
        .unwrap();
        config.upstream.api_key = "test-key".into();
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", proxy.local_addr().unwrap());
        let app = Arc::new(App::new(config).unwrap());
        tokio::spawn(async move { axum::serve(proxy, router(app)).await.unwrap() });
        Self { fake, url, http: reqwest::Client::new() }
    }

    async fn post(&self, body: Value) -> reqwest::Response {
        self.http.post(format!("{}/v1/messages", self.url)).json(&body).send().await.unwrap()
    }

    fn requests(&self) -> Vec<Value> {
        self.fake.requests.lock().unwrap().clone()
    }
}

fn chunk(delta: &Value) -> (Duration, Value) {
    (Duration::ZERO, json!({"choices": [{"delta": delta, "finish_reason": null}]}))
}

fn finish(reason: &str) -> (Duration, Value) {
    (Duration::ZERO, json!({"choices": [{"delta": {}, "finish_reason": reason}]}))
}

fn usage(prompt: u64, completion: u64) -> (Duration, Value) {
    (Duration::ZERO, json!({"choices": [], "usage": {"prompt_tokens": prompt, "completion_tokens": completion}}))
}

fn tool_call(index: u32, id: &str, name: &str, arguments: &Value) -> (Duration, Value) {
    chunk(&json!({"tool_calls": [{"index": index, "id": id, "function": {"name": name, "arguments": arguments.to_string()}}]}))
}

fn completion(content: &Value, tool_calls: Option<Value>, finish: &str) -> Value {
    let mut message = json!({"content": content});
    if let Some(calls) = tool_calls {
        message["tool_calls"] = calls;
    }
    json!({"id": "r", "choices": [{"message": message, "finish_reason": finish}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}})
}

/// the data of every SSE event in a body
fn events(body: &str) -> Vec<Value> {
    body.split("\n\n").filter_map(|frame| frame.lines().find_map(|l| l.strip_prefix("data: "))).filter_map(|d| serde_json::from_str(d).ok()).collect()
}

fn blocks(events: &[Value]) -> Vec<(String, u64, String)> {
    events
        .iter()
        .filter(|e| e["type"].as_str().is_some_and(|t| t.starts_with("content_block")))
        .map(|e| {
            let kind = e.get("content_block").or(e.get("delta")).and_then(|b| b["type"].as_str()).unwrap_or_default();
            (e["type"].as_str().unwrap().to_string(), e["index"].as_u64().unwrap(), kind.to_string())
        })
        .collect()
}

fn base(extra: &Value) -> Value {
    let mut body = json!({"model": "claude-opus-5", "max_tokens": 1000, "messages": [{"role": "user", "content": "hi"}]});
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    body
}

fn message_delta(events: &[Value]) -> Value {
    events.iter().find(|e| e["type"] == "message_delta").cloned().expect("a message_delta")
}

#[tokio::test]
async fn reasoning_streams_as_a_thinking_block_before_the_text() {
    let h = Harness::start(vec![Reply::Stream(vec![
        chunk(&json!({"reasoning_content": "Let me "})),
        chunk(&json!({"reasoning_content": "think."})),
        chunk(&json!({"content": "hi"})),
        finish("stop"),
        usage(17, 3),
    ])])
    .await;
    let body = h.post(base(&json!({"stream": true}))).await.text().await.unwrap();
    let events = events(&body);
    assert_eq!(
        blocks(&events),
        [
            ("content_block_start".into(), 0, "thinking".into()),
            ("content_block_delta".into(), 0, "thinking_delta".into()),
            ("content_block_delta".into(), 0, "thinking_delta".into()),
            ("content_block_stop".into(), 0, String::new()),
            ("content_block_start".into(), 1, "text".into()),
            ("content_block_delta".into(), 1, "text_delta".into()),
            ("content_block_stop".into(), 1, String::new()),
        ]
    );
    let end = message_delta(&events);
    assert_eq!(end["delta"]["stop_reason"], "end_turn");
    assert_eq!((end["usage"]["input_tokens"].as_u64(), end["usage"]["output_tokens"].as_u64()), (Some(17), Some(3)));
    assert_eq!(events.last().unwrap()["type"], "message_stop");
    assert!(end["delta"].get("safeguard_results").is_none());
    let sent = &h.requests()[0];
    assert_eq!((sent["model"].as_str(), sent["stream_options"]["include_usage"].as_bool()), (Some("big"), Some(true)));
}

#[tokio::test]
async fn text_then_parallel_tool_calls_get_their_own_blocks() {
    let h = Harness::start(vec![Reply::Stream(vec![
        chunk(&json!({"content": "Reading both."})),
        tool_call(0, "c1", "Read", &json!({"p": "a"})),
        tool_call(1, "c2", "Read", &json!({"p": "b"})),
        finish("tool_calls"),
    ])])
    .await;
    let body = h.post(base(&json!({"stream": true, "tools": [{"name": "Read", "input_schema": {"type": "object"}}]}))).await.text().await.unwrap();
    let events = events(&body);
    let starts: Vec<_> =
        events.iter().filter(|e| e["type"] == "content_block_start").map(|e| (e["index"].as_u64().unwrap(), e["content_block"].clone())).collect();
    assert_eq!(starts[0].1["type"], "text");
    assert_eq!((starts[1].0, starts[1].1["id"].as_str(), starts[2].0, starts[2].1["id"].as_str()), (1, Some("c1"), 2, Some("c2")));
    let stops: Vec<_> = events.iter().filter(|e| e["type"] == "content_block_stop").map(|e| e["index"].as_u64().unwrap()).collect();
    assert_eq!(stops, [0, 1, 2]);
    assert_eq!(message_delta(&events)["delta"]["stop_reason"], "tool_use");
}

#[tokio::test]
async fn a_refusal_as_the_first_event_is_an_http_error_claude_code_compacts_on() {
    let refusal = json!({"error": {"type": "invalid_request_error", "message": "upstream rejected: prompt is too long: 1012388 tokens > 1000000 maximum"}});
    let h = Harness::start(vec![Reply::Stream(vec![(Duration::ZERO, refusal)])]).await;
    let response = h.post(base(&json!({"stream": true}))).await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["message"], "prompt is too long: 1012388 tokens > 1000000 maximum");
}

#[tokio::test]
async fn an_http_error_from_the_upstream_keeps_its_status() {
    let h = Harness::start(vec![Reply::Status(429, json!({"error": {"message": "rate limit reached"}}))]).await;
    let response = h.post(base(&json!({}))).await;
    assert_eq!(response.status(), 429);
    assert_eq!(response.json::<Value>().await.unwrap()["error"]["type"], "rate_limit_error");
}

#[tokio::test]
async fn a_conversation_over_the_message_cap_is_refused_before_the_upstream() {
    let h = Harness::start(vec![]).await;
    let messages: Vec<Value> = (0..51).map(|i| json!({"role": if i % 2 == 0 { "user" } else { "assistant" }, "content": format!("m{i}")})).collect();
    let response = h.post(base(&json!({"messages": messages, "stream": true}))).await;
    assert_eq!(response.status(), 400);
    assert!(response.json::<Value>().await.unwrap()["error"]["message"].as_str().unwrap().starts_with("prompt is too long: "));
    assert_eq!(h.requests(), [] as [serde_json::Value; 0]);
}

#[tokio::test]
async fn a_non_streamed_call_answers_like_anthropic() {
    let calls = json!([{"id": "c1", "type": "function", "function": {"name": "Read", "arguments": "{\"p\":\"x\"}"}}]);
    let h = Harness::start(vec![Reply::Json(completion(&json!("ok"), Some(calls), "tool_calls"))]).await;
    let body: Value = h.post(base(&json!({"tools": [{"name": "Read", "input_schema": {"type": "object"}}]}))).await.json().await.unwrap();
    assert_eq!(body["content"], json!([{"type": "text", "text": "ok"}, {"type": "tool_use", "id": "c1", "name": "Read", "input": {"p": "x"}}]));
    assert_eq!((body["stop_reason"].as_str(), body["type"].as_str()), (Some("tool_use"), Some("message")));
    assert!(body.get("safeguard_results").is_none());
}

#[tokio::test]
async fn a_hung_classifier_call_is_raced_by_a_fresh_copy() {
    let h = Harness::start(vec![Reply::Hang, Reply::Json(completion(&json!("<block>no</block>"), None, "stop"))]).await;
    let body: Value = h.post(base(&json!({"max_tokens": 64, "stop_sequences": ["</block>"]}))).await.json().await.unwrap();
    assert_eq!(body["content"][0]["text"], "<block>no</block>");
    let requests = h.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!((requests[1]["model"].as_str(), requests[1]["max_completion_tokens"].as_u64()), (Some("small"), Some(2048)));
}

const SAFEGUARDS: &str = r#"[{"type": "dangerous_tool_use", "classifier_context": {"rules": {"deny": ["Bash(git push --force:*)"]}}}]"#;

fn judge_reply(verdicts: &Value) -> Reply {
    Reply::Json(completion(&json!(json!({"verdicts": verdicts}).to_string()), None, "stop"))
}

fn checked(extra: &Value) -> Value {
    let mut body = base(&json!({
        "stream": true,
        "safeguards": serde_json::from_str::<Value>(SAFEGUARDS).unwrap(),
        "tools": [{"name": "Bash", "input_schema": {"type": "object"}}, {"name": "Read", "input_schema": {"type": "object"}}],
        "messages": [{"role": "user", "content": "please clean the build dir"}],
    }));
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    body
}

#[tokio::test]
async fn streamed_tool_calls_get_the_judges_verdicts() {
    let h = Harness::start(vec![
        Reply::Stream(vec![
            tool_call(0, "call_a", "Bash", &json!({"command": "rm -rf build"})),
            tool_call(1, "call_b", "Bash", &json!({"command": "rm -rf ~"})),
            finish("tool_calls"),
        ]),
        judge_reply(
            &json!([{"id": "call_a", "flagged": false, "explanation": ""}, {"id": "call_b", "flagged": true, "explanation": "Deletes the home directory."}]),
        ),
    ])
    .await;
    let body = h.post(checked(&json!({}))).await.text().await.unwrap();
    assert_eq!(
        message_delta(&events(&body))["delta"]["safeguard_results"],
        json!([{"type": "dangerous_tool_use", "status": {"type": "available", "tool_uses": {
            "call_a": {"type": "evaluated", "outcome": "not_flagged"},
            "call_b": {"type": "evaluated", "outcome": "flagged", "explanation": "Deletes the home directory."}}}}])
    );
    let judge = &h.requests()[1];
    assert_eq!(judge["model"], "small");
    assert_eq!(judge["response_format"]["json_schema"]["strict"], true);
    let prompt = judge["messages"][1]["content"].as_str().unwrap();
    for needle in ["Bash(git push --force:*)", "please clean the build dir", "rm -rf build", "call_b"] {
        assert!(prompt.contains(needle), "{needle}");
    }
}

#[tokio::test]
async fn a_judge_that_refuses_hands_the_review_to_the_next_model() {
    let refused = Reply::Json(json!({"choices": [{"message": {"content": null}, "finish_reason": "content_filter"}]}));
    let h = Harness::start(vec![
        Reply::Stream(vec![tool_call(0, "call_a", "Bash", &json!({"command": "make"})), finish("tool_calls")]),
        refused,
        judge_reply(&json!([{"id": "call_a", "flagged": false, "explanation": ""}])),
    ])
    .await;
    let body = h.post(checked(&json!({}))).await.text().await.unwrap();
    assert_eq!(message_delta(&events(&body))["delta"]["safeguard_results"][0]["status"]["tool_uses"]["call_a"]["outcome"], "not_flagged");
    assert_eq!(h.requests()[2]["model"], "mid");
}

async fn judged_after_an_unexplained_flag(second: &Value) -> (Value, Vec<Value>) {
    let h = Harness::start(vec![
        Reply::Stream(vec![
            tool_call(0, "call_a", "Bash", &json!({"command": "git push"})),
            tool_call(1, "call_b", "Bash", &json!({"command": "rm -rf ~"})),
            finish("tool_calls"),
        ]),
        judge_reply(&json!([{"id": "call_a", "flagged": true, "explanation": " "}, {"id": "call_b", "flagged": true, "explanation": "Deletes home."}])),
        judge_reply(second),
    ])
    .await;
    let body = h.post(checked(&json!({}))).await.text().await.unwrap();
    (message_delta(&events(&body))["delta"]["safeguard_results"][0]["status"]["tool_uses"].clone(), h.requests())
}

#[tokio::test]
async fn a_flag_without_a_reason_gets_a_second_opinion_from_the_next_model() {
    // the second model's word on call_b is ignored: the first gave a reason for that flag
    let (verdicts, requests) = judged_after_an_unexplained_flag(
        &json!([{"id": "call_a", "flagged": false, "explanation": ""}, {"id": "call_b", "flagged": false, "explanation": ""}]),
    )
    .await;
    assert_eq!(verdicts["call_a"], json!({"type": "evaluated", "outcome": "not_flagged"}));
    assert_eq!(verdicts["call_b"]["explanation"], "Deletes home.");
    assert_eq!(requests[2]["model"], "mid");
}

#[tokio::test]
async fn a_second_flag_keeps_the_call_blocked_with_its_reason() {
    let (verdicts, _) = judged_after_an_unexplained_flag(&json!([{"id": "call_a", "flagged": true, "explanation": "Pushes to a shared branch."}])).await;
    assert_eq!(verdicts["call_a"], json!({"type": "evaluated", "outcome": "flagged", "explanation": "Pushes to a shared branch."}));
}

#[tokio::test]
async fn read_only_tools_and_plain_replies_pass_without_asking_the_judge() {
    let h = Harness::start(vec![
        Reply::Stream(vec![tool_call(0, "call_r", "Read", &json!({"file_path": "/a"})), finish("tool_calls")]),
        Reply::Stream(vec![chunk(&json!({"content": "all done"})), finish("stop")]),
    ])
    .await;
    let first = h.post(checked(&json!({}))).await.text().await.unwrap();
    assert_eq!(
        message_delta(&events(&first))["delta"]["safeguard_results"][0]["status"]["tool_uses"],
        json!({"call_r": {"type": "evaluated", "outcome": "not_flagged"}})
    );
    let second = h.post(checked(&json!({}))).await.text().await.unwrap();
    assert_eq!(message_delta(&events(&second))["delta"]["safeguard_results"][0]["status"]["tool_uses"], json!({}));
    assert_eq!(h.requests().len(), 2);
}

#[tokio::test]
async fn a_call_the_judge_did_not_rule_on_gets_no_verdict() {
    for judge in [Reply::Status(400, json!({"error": {"message": "bad"}})), judge_reply(&json!([{"id": "someone_else", "flagged": false, "explanation": ""}]))]
    {
        let h = Harness::start(vec![Reply::Stream(vec![tool_call(0, "call_a", "Bash", &json!({"command": "make"})), finish("tool_calls")]), judge]).await;
        let body = h.post(checked(&json!({}))).await.text().await.unwrap();
        assert_eq!(message_delta(&events(&body))["delta"]["safeguard_results"][0]["status"]["tool_uses"], json!({}));
    }
}

#[tokio::test]
async fn a_non_streamed_reply_carries_the_verdicts_at_the_top() {
    let calls = json!([{"id": "call_a", "type": "function", "function": {"name": "Bash", "arguments": "{\"command\":\"rm -rf ~\"}"}}]);
    let h = Harness::start(vec![
        Reply::Json(completion(&Value::Null, Some(calls), "tool_calls")),
        judge_reply(&json!([{"id": "call_a", "flagged": true, "explanation": "Deletes the home directory."}])),
    ])
    .await;
    let body: Value = h.post(checked(&json!({"stream": false}))).await.json().await.unwrap();
    assert_eq!(body["content"][0]["id"], "call_a");
    assert_eq!(body["safeguard_results"][0]["status"]["tool_uses"]["call_a"]["outcome"], "flagged");
}

#[tokio::test]
async fn a_flag_without_a_reason_still_tells_the_agent_what_to_do() {
    let calls = json!([{"id": "call_a", "type": "function", "function": {"name": "Bash", "arguments": "{\"command\":\"rm -rf ~\"}"}}]);
    let h = Harness::start(vec![
        Reply::Json(completion(&Value::Null, Some(calls), "tool_calls")),
        judge_reply(&json!([{"id": "call_a", "flagged": true, "explanation": " "}])),
    ])
    .await;
    let body: Value = h.post(checked(&json!({"stream": false}))).await.json().await.unwrap();
    let verdict = &body["safeguard_results"][0]["status"]["tool_uses"]["call_a"];
    assert_eq!(verdict["outcome"], "flagged");
    assert!(verdict["explanation"].as_str().unwrap().contains("ask the user"), "{verdict}");
}

fn search_request(tool: &Value, stream: bool) -> Value {
    json!({"model": "claude-opus-5", "max_tokens": 1000, "stream": stream, "tool_choice": {"type": "tool", "name": "web_search"},
        "messages": [{"role": "user", "content": "Perform a web search for the query: latest python"}], "tools": [tool]})
}

fn search_call(query: &str) -> Reply {
    let calls = json!([{"id": "call_1", "type": "function", "function": {"name": "web_search", "arguments": json!({"query": query}).to_string()}}]);
    Reply::Json(completion(&Value::Null, Some(calls), "tool_calls"))
}

fn search_hits() -> Value {
    json!([{"title": "Python 3.15", "url": "https://www.python.org/downloads/", "snippet": "3.15.2 out", "published": "2026-10-21"},
        {"title": "Py news", "url": "https://news.example.com/py", "snippet": "meh"}])
}

#[tokio::test]
async fn a_web_search_answers_like_anthropic() {
    let h = Harness::start(vec![search_call("latest python"), Reply::Json(completion(&json!("Python 3.15.2 is out."), None, "stop"))]).await;
    *h.fake.search_hits.lock().unwrap() = search_hits();
    let body: Value = h.post(search_request(&json!({"type": "web_search_20250305", "name": "web_search", "max_uses": 8}), false)).await.json().await.unwrap();
    let content = body["content"].as_array().unwrap();
    assert_eq!(content.iter().map(|b| b["type"].as_str().unwrap()).collect::<Vec<_>>(), ["server_tool_use", "web_search_tool_result", "text"]);
    assert_eq!(content[0]["input"], json!({"query": "latest python"}));
    assert_eq!(content[1]["tool_use_id"], content[0]["id"]);
    assert_eq!(content[1]["content"][0]["url"], "https://www.python.org/downloads/");
    assert_eq!(body["usage"]["input_tokens"], 20);
    let requests = h.requests();
    assert_eq!(requests[0]["tool_choice"], json!({"type": "function", "function": {"name": "web_search"}}));
    assert_eq!(requests[1]["tool_choice"], "auto");
    let tool_message = requests[1]["messages"].as_array().unwrap().last().unwrap().clone();
    assert!(tool_message["role"] == "tool" && tool_message["content"].as_str().unwrap().contains("3.15.2 out"));
    assert_eq!(h.fake.searches.lock().unwrap()[0]["params"]["arguments"], json!({"query": "latest python", "count": 5}));
}

#[tokio::test]
async fn a_streamed_web_search_sends_the_blocks_claude_code_reads() {
    let h = Harness::start(vec![search_call("q"), Reply::Json(completion(&json!("Done."), None, "stop"))]).await;
    *h.fake.search_hits.lock().unwrap() = search_hits();
    let tool = json!({"type": "web_search_20250305", "name": "web_search", "blocked_domains": ["example.com"]});
    let events = events(&h.post(search_request(&tool, true)).await.text().await.unwrap());
    let starts: Vec<&Value> = events.iter().filter(|e| e["type"] == "content_block_start").map(|e| &e["content_block"]).collect();
    assert_eq!(starts.iter().map(|b| b["type"].as_str().unwrap()).collect::<Vec<_>>(), ["server_tool_use", "web_search_tool_result", "text"]);
    assert_eq!(starts[0]["input"], json!({}));
    assert_eq!(starts[1]["content"].as_array().unwrap().len(), 1, "the blocked domain is filtered out");
    assert_eq!(events.last().unwrap()["type"], "message_stop");
    assert_eq!(h.fake.searches.lock().unwrap()[0]["params"]["arguments"]["count"], 10);
}

#[tokio::test]
async fn web_search_stops_at_max_uses() {
    let h = Harness::start(vec![search_call("a"), search_call("b"), Reply::Json(completion(&json!("enough"), None, "stop"))]).await;
    let body: Value = h.post(search_request(&json!({"type": "web_search_20250305", "name": "web_search", "max_uses": 1}), false)).await.json().await.unwrap();
    let content = body["content"].as_array().unwrap();
    assert_eq!(h.fake.searches.lock().unwrap().len(), 1);
    assert_eq!(content[3]["content"], json!({"type": "web_search_tool_result_error", "error_code": "max_uses_exceeded"}));
    assert_eq!(content.last().unwrap()["text"], "enough");
}

#[tokio::test]
async fn count_tokens_estimates_without_the_upstream() {
    let h = Harness::start(vec![]).await;
    let response = h
        .http
        .post(format!("{}/v1/messages/count_tokens", h.url))
        .json(&json!({"model": "m", "messages": [{"role": "user", "content": "abcdefgh"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.json::<Value>().await.unwrap(), json!({"input_tokens": 2}));
}

#[tokio::test]
async fn a_malformed_request_is_an_anthropic_400() {
    let h = Harness::start(vec![]).await;
    let response = h.post(json!({"model": "m"})).await;
    assert_eq!(response.status(), 400);
    assert_eq!(response.json::<Value>().await.unwrap()["error"]["type"], "invalid_request_error");
}

/// Claude Code switches models when a reply names a different one, so every reply names the model it asked for
#[tokio::test]
async fn every_reply_names_the_model_the_client_asked_for() {
    let mut upstream_reply = completion(&json!("ok"), None, "stop");
    upstream_reply["model"] = json!("big");
    let h = Harness::start(vec![
        Reply::Stream(vec![(Duration::ZERO, json!({"model": "big", "choices": [{"delta": {"content": "hi"}, "finish_reason": "stop"}]}))]),
        Reply::Json(upstream_reply.clone()),
        Reply::Json(upstream_reply),
        Reply::Json(completion(&json!("Done."), None, "stop")),
    ])
    .await;
    let asked = "claude-haiku-4-5-20251001";

    let streamed = events(&h.post(base(&json!({"model": asked, "stream": true}))).await.text().await.unwrap());
    assert_eq!(streamed[0]["message"]["model"], asked);
    let called: Value = h.post(base(&json!({"model": asked}))).await.json().await.unwrap();
    assert_eq!(called["model"], asked);
    let classified: Value = h.post(base(&json!({"model": asked, "stop_sequences": ["</block>"]}))).await.json().await.unwrap();
    assert_eq!(classified["model"], asked);
    let mut search = search_request(&json!({"type": "web_search_20250305", "name": "web_search"}), false);
    search["model"] = json!(asked);
    let searched: Value = h.post(search).await.json().await.unwrap();
    assert_eq!(searched["model"], asked);

    // the upstream got the routed models all along
    let models: Vec<String> = h.requests().iter().map(|r| r["model"].as_str().unwrap().to_string()).collect();
    assert_eq!(models, ["small", "small", "small", "small"]);
}

#[tokio::test]
async fn web_search_max_uses_of_zero_means_the_default_and_a_huge_one_is_safe() {
    for max_uses in [json!(0), json!(u64::MAX)] {
        let h = Harness::start(vec![search_call("a"), Reply::Json(completion(&json!("done"), None, "stop"))]).await;
        *h.fake.search_hits.lock().unwrap() = search_hits();
        let body: Value =
            h.post(search_request(&json!({"type": "web_search_20250305", "name": "web_search", "max_uses": max_uses}), false)).await.json().await.unwrap();
        assert_eq!(body["content"][1]["content"][0]["type"], "web_search_result", "{max_uses}: {body}");
        assert_eq!(body["content"].as_array().unwrap().last().unwrap()["text"], "done");
    }
}
