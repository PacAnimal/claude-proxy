//! Claude Code's `WebSearch`, run by the proxy.
//!
//! `WebSearch` asks for Anthropic's server-side `web_search` tool. The proxy runs that loop itself: the model calls
//! `web_search` as an ordinary function, an MCP search tool answers it, and the reply carries the `server_tool_use`
//! and `web_search_tool_result` blocks Anthropic would have sent.

use std::time::Duration;

use serde_json::{Value, json};

use crate::anthropic::{Block, Message, MessagesRequest, Reply, Role, Tool, Usage, message_id, short_id};
use crate::config::{Config, WebSearchConfig};
use crate::convert;
use crate::error::ProxyError;
use crate::response;
use crate::route::Kind;
use crate::upstream::Upstream;

const MAX_USES: u64 = 8;
const RESULT_COUNT: u64 = 5;
/// asked for when domain filters will throw some hits away
const FILTERED_COUNT: u64 = 10;

#[derive(Clone)]
pub struct WebSearch {
    pub config: WebSearchConfig,
    pub upstream: Upstream,
}

impl WebSearch {
    /// Runs the search loop to its answer.
    pub async fn answer(&self, request: &MessagesRequest, tool: &Tool, config: &Config) -> Result<Reply, ProxyError> {
        let option = |name: &str| tool.options.get(name);
        let domains =
            |name: &str| -> Vec<String> { option(name).and_then(Value::as_array).into_iter().flatten().filter_map(|d| d.as_str().map(String::from)).collect() };
        let (allowed, blocked) = (domains("allowed_domains"), domains("blocked_domains"));
        // 0 or absent means the default
        let max_uses = option("max_uses").and_then(Value::as_u64).filter(|n| *n > 0).unwrap_or(MAX_USES);
        let count = if allowed.is_empty() && blocked.is_empty() { RESULT_COUNT } else { FILTERED_COUNT };

        let mut turn = MessagesRequest { tools: Some(vec![function()]), stream: false, ..request.clone() };
        let (mut content, mut usage, mut uses) = (Vec::new(), Usage::default(), 0);
        for _ in 0..max_uses.saturating_add(2) {
            let chat = convert::chat_request(&turn, Kind::WebSearch, config)?;
            let answer = response::reply(self.upstream.complete(&chat).await?);
            usage.add(answer.usage);
            content.extend(answer.content.iter().filter(|b| b["type"] == "text" && b["text"].as_str().is_some_and(|t| !t.is_empty())).cloned());
            let calls = answer.tool_uses();
            if calls.is_empty() {
                break;
            }
            let mut results = Vec::new();
            for call in &calls {
                let query = call.input["query"].as_str().map_or_else(|| call.input["query"].to_string(), String::from);
                let id = format!("srvtoolu_{}", short_id());
                content.push(json!({"type": "server_tool_use", "id": id, "name": "web_search", "input": {"query": query}}));
                uses += 1;
                let hits = if uses > max_uses {
                    Err(format!("max_uses_exceeded: the limit of {max_uses} searches is reached; answer with what you have"))
                } else {
                    self.search(&query, count).await.map(|hits| hits.into_iter().filter(|h| on_allowed(h, &allowed, &blocked)).collect::<Vec<_>>())
                };
                let (block, result) = match hits {
                    Ok(hits) => {
                        let blocks: Vec<Value> = hits
                            .iter()
                            .map(|h| json!({"type": "web_search_result", "title": h["title"].as_str().unwrap_or_default(), "url": h["url"].as_str().unwrap_or_default(),
                                "encrypted_content": "", "page_age": h.get("published").cloned().unwrap_or(Value::Null)}))
                            .collect();
                        (Value::Array(blocks), Value::Array(hits).to_string())
                    }
                    Err(message) => {
                        let code = if message.starts_with("max_uses_exceeded") {
                            "max_uses_exceeded"
                        } else if message.to_lowercase().contains("rate limit") {
                            "too_many_requests"
                        } else {
                            "unavailable"
                        };
                        tracing::warn!("web search failed ({code}): {}", crate::text::head(&message, 300));
                        (json!({"type": "web_search_tool_result_error", "error_code": code}), format!("Search failed: {message}"))
                    }
                };
                content.push(json!({"type": "web_search_tool_result", "tool_use_id": id, "content": block}));
                results.push(Block::ToolResult { tool_use_id: call.id.clone(), content: Value::String(result) });
            }
            let tool_uses: Vec<Block> = calls.into_iter().map(|c| Block::ToolUse { id: c.id, name: c.name, input: c.input }).collect();
            turn.messages.push(Message::blocks(Role::Assistant, tool_uses));
            turn.messages.push(Message::blocks(Role::User, results));
            turn.tool_choice = Some(json!({"type": "auto"}));
        }
        Ok(Reply { id: message_id(), content, stop_reason: "end_turn".into(), usage })
    }

    async fn search(&self, query: &str, count: u64) -> Result<Vec<Value>, String> {
        let call =
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": self.config.tool, "arguments": {"query": query, "count": count}}});
        let response = self
            .upstream
            .http()
            .post(&self.config.mcp_url)
            .bearer_auth(self.upstream.api_key())
            .header("accept", "application/json, text/event-stream")
            .timeout(Duration::from_secs(self.config.timeout_seconds))
            .json(&call)
            .send()
            .await
            .map_err(|e| format!("search request failed: {e}"))?;
        let status = response.status();
        let body = response.text().await.map_err(|e| format!("search reply failed: {e}"))?;
        if !status.is_success() {
            return Err(format!("search tool answered HTTP {}: {}", status.as_u16(), crate::text::head(&body, 200)));
        }
        mcp_hits(&body)
    }
}

/// the search function the model calls
fn function() -> Tool {
    Tool {
        name: "web_search".into(),
        kind: None,
        description: Some("Search the web. Returns ranked results as JSON: title, URL, snippet and any date.".into()),
        input_schema: Some(json!({"type": "object", "properties": {"query": {"type": "string", "description": "The search query"}}, "required": ["query"]})),
        options: serde_json::Map::default(),
    }
}

/// The hits in an MCP tools/call reply, which comes as SSE or plain JSON.
pub fn mcp_hits(body: &str) -> Result<Vec<Value>, String> {
    let data = body.lines().filter_map(|l| l.strip_prefix("data:")).map(str::trim).next_back();
    let reply: Value = serde_json::from_str(data.unwrap_or(body)).map_err(|e| format!("unreadable search reply: {e}"))?;
    if let Some(error) = reply.get("error") {
        return Err(error["message"].as_str().unwrap_or("search failed").into());
    }
    let text: String = reply["result"]["content"].as_array().into_iter().flatten().filter(|c| c["type"] == "text").filter_map(|c| c["text"].as_str()).collect();
    let result: Value = serde_json::from_str(&text).map_err(|e| format!("unreadable search result: {e}"))?;
    match result.get("error") {
        Some(Value::String(error)) => Err(error.clone()),
        Some(error) if !error.is_null() => Err(error.to_string()),
        _ => Ok(result["results"].as_array().cloned().unwrap_or_default()),
    }
}

fn on_allowed(hit: &Value, allowed: &[String], blocked: &[String]) -> bool {
    let url = hit["url"].as_str().unwrap_or_default();
    (allowed.is_empty() || on_domains(url, allowed)) && !on_domains(url, blocked)
}

#[must_use]
pub fn on_domains(url: &str, domains: &[String]) -> bool {
    let host = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_lowercase)).unwrap_or_default();
    domains.iter().map(|d| d.to_lowercase()).any(|d| {
        let d = d.rsplit("://").next().unwrap_or(&d).split('/').next().unwrap_or_default().trim_matches('.').to_string();
        !d.is_empty() && (host == d || host.ends_with(&format!(".{d}")))
    })
}

/// Anthropic SSE for a finished search reply: each block whole, the query as `input_json_delta` as Anthropic sends it.
#[must_use]
pub fn reply_events(reply: &Reply) -> Vec<Value> {
    let mut events = Vec::new();
    for (index, block) in reply.content.iter().enumerate() {
        match block["type"].as_str() {
            Some("server_tool_use") => {
                let mut start = block.clone();
                start["input"] = json!({});
                events.push(json!({"type": "content_block_start", "index": index, "content_block": start}));
                events.push(
                    json!({"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": block["input"].to_string()}}),
                );
            }
            Some("text") => {
                events.push(json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}));
                events.push(json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": block["text"]}}));
            }
            _ => events.push(json!({"type": "content_block_start", "index": index, "content_block": block})),
        }
        events.push(json!({"type": "content_block_stop", "index": index}));
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_replies_are_read_from_sse_or_json() {
        let hits = json!([{"title": "T", "url": "https://a.example/"}]);
        let payload = json!({"jsonrpc": "2.0", "id": 1, "result": {"content": [{"type": "text", "text": json!({"results": hits}).to_string()}]}});
        assert_eq!(mcp_hits(&format!("event: message\ndata: {payload}\n\n")).unwrap(), hits.as_array().unwrap().clone());
        assert_eq!(mcp_hits(&payload.to_string()).unwrap(), hits.as_array().unwrap().clone());
        let failed = json!({"result": {"content": [{"type": "text", "text": "{\"error\": \"Search request timed out.\"}"}]}});
        assert!(mcp_hits(&failed.to_string()).unwrap_err().contains("timed out"));
    }

    #[test]
    fn domains_match_the_host_and_its_subdomains_only() {
        let d = |s: &[&str]| s.iter().map(std::string::ToString::to_string).collect::<Vec<_>>();
        assert!(on_domains("https://news.example.com/x", &d(&["example.com"])));
        assert!(on_domains("https://example.com", &d(&["https://Example.com/path"])));
        assert!(!on_domains("https://notexample.com", &d(&["example.com"])));
        assert!(!on_domains("not a url", &d(&["example.com"])));
    }
}
