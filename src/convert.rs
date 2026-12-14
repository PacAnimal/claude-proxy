//! Anthropic Messages request -> `OpenAI` chat completions request.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::anthropic::{Block, Content, Message, MessagesRequest, Role, System, Tool};
use crate::config::Config;
use crate::error::ProxyError;
use crate::openai::{ChatContent, ChatMessage, ChatRequest, ChatRole, FunctionCall, ImageUrl, Part, ToolCall};
use crate::route::{self, Kind};

const GOAL_CHECK_TRUNCATED_NOTE: &str = "[Earlier conversation truncated to fit the hook evaluator's time limit — {} earlier messages omitted. \
Evaluate the condition against the recent transcript below; if the required evidence may be in the omitted prefix, \
return {\"ok\": false, \"reason\": \"insufficient evidence in transcript\"}.]";

/// The upstream request for `request`, already routed, trimmed and split to the upstream's limits.
pub fn chat_request(request: &MessagesRequest, kind: Kind, config: &Config) -> Result<ChatRequest, ProxyError> {
    let tools: Vec<Value> = request.tools.iter().flatten().filter_map(function_tool).collect();
    let mut messages = system_message(request.system.as_ref()).into_iter().collect::<Vec<_>>();
    messages.extend(chat_messages(&request.messages, !tools.is_empty()));

    let mut max_tokens = request.max_tokens;
    match kind {
        Kind::Classifier => max_tokens = max_tokens.max(config.classifier.min_output_tokens),
        Kind::GoalCheck => messages = trim_goal_check(messages, config.goal_check.max_chars),
        Kind::Main | Kind::WebSearch => {}
    }
    if let Some(limit) = config.upstream.max_message_chars {
        messages = split_oversized(messages, limit);
    }
    if let Some(limit) = config.upstream.max_messages.filter(|limit| messages.len() > *limit) {
        return Err(ProxyError::too_many_messages(messages.len(), limit, config.upstream.context_tokens));
    }

    let response_format =
        route::json_schema(request).map(|schema| json!({"type": "json_schema", "json_schema": {"name": "output", "schema": schema, "strict": true}}));
    let tool_choice = if tools.is_empty() { None } else { request.tool_choice.as_ref().map(tool_choice) };
    Ok(ChatRequest {
        model: route::model(&config.models, &request.model, kind),
        messages,
        max_completion_tokens: max_tokens,
        temperature: request.temperature,
        top_p: request.top_p,
        stop: request.stop_sequences.clone().filter(|s| !s.is_empty()),
        stream: request.stream,
        stream_options: request.stream.then(|| json!({"include_usage": true})),
        tools: (!tools.is_empty()).then_some(tools),
        tool_choice,
        response_format,
    })
}

fn system_message(system: Option<&System>) -> Option<ChatMessage> {
    let text = system?.texts().join("\n\n");
    let text = text.trim();
    (!text.is_empty()).then(|| ChatMessage::new(ChatRole::System, text))
}

/// A client tool as an `OpenAI` function. Server tools (a `type` and no schema) have nothing to call and are left out.
fn function_tool(tool: &Tool) -> Option<Value> {
    if tool.input_schema.is_none() && tool.kind.as_deref().is_some_and(|k| k != "custom") {
        return None;
    }
    let parameters = tool.input_schema.clone().unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    Some(json!({"type": "function", "function": {"name": tool.name, "description": tool.description.clone().unwrap_or_default(), "parameters": parameters}}))
}

fn tool_choice(choice: &Value) -> Value {
    match choice["type"].as_str() {
        Some("any") => json!("required"),
        Some("none") => json!("none"),
        Some("tool") if choice["name"].is_string() => json!({"type": "function", "function": {"name": choice["name"]}}),
        _ => json!("auto"),
    }
}

/// Messages with tool calls kept as real `tool_calls` and `tool` messages. Some upstreams refuse those in a request
/// without tools (compaction, summaries), so then they go as plain text instead.
#[must_use]
pub fn chat_messages(history: &[Message], structured_tools: bool) -> Vec<ChatMessage> {
    let mut out = Vec::new();
    let mut tool_names: HashMap<&str, &str> = HashMap::new();
    for message in history {
        let blocks = match &message.content {
            Content::Text(text) => {
                let text = if message.role == Role::Assistant { strip_fake_tool_calls(text) } else { text.clone() };
                out.push(ChatMessage::new(role(message.role), if text.is_empty() { "...".into() } else { text }));
                continue;
            }
            Content::Blocks(blocks) => blocks,
        };
        let (mut texts, mut images, mut calls) = (Vec::new(), Vec::new(), Vec::new());
        for block in blocks {
            match block {
                Block::Text { text } => {
                    let text = if message.role == Role::Assistant { strip_fake_tool_calls(text) } else { text.clone() };
                    if !text.is_empty() {
                        texts.push(text);
                    }
                }
                Block::Image { source } => images.push(image_part(source)),
                Block::ToolUse { id, name, input } if structured_tools => calls.push(ToolCall {
                    id: id.clone(),
                    kind: "function".into(),
                    function: FunctionCall { name: name.clone(), arguments: input.to_string() },
                }),
                Block::ToolUse { id, name, input } => {
                    tool_names.insert(id, name);
                    texts.push(format!("(called {name}: {input})"));
                }
                Block::ToolResult { tool_use_id, content } => {
                    let (mut text, result_images) = tool_result_parts(content);
                    if !result_images.is_empty() {
                        text = if text.is_empty() { "[image attached below]".into() } else { format!("{text}\n[image attached below]") };
                        images.extend(result_images);
                    }
                    let text = if text.is_empty() { "(empty)".to_string() } else { text };
                    if structured_tools {
                        // tool results must directly follow the assistant turn that called them
                        out.push(ChatMessage::tool(tool_use_id, text));
                    } else {
                        texts.push(format!("({} result)\n{text}", tool_names.get(tool_use_id.as_str()).unwrap_or(&"tool")));
                    }
                }
                Block::Other => {}
            }
        }
        let text = texts.join("\n");
        match message.role {
            Role::Assistant => out.push(ChatMessage {
                role: ChatRole::Assistant,
                content: match (text.is_empty(), calls.is_empty()) {
                    (false, _) => Some(text.into()),
                    (true, false) => None,
                    (true, true) => Some("...".into()),
                },
                tool_calls: (!calls.is_empty()).then_some(calls),
                tool_call_id: None,
            }),
            Role::User if !images.is_empty() => {
                let mut parts = if text.is_empty() { vec![] } else { vec![Part::Text { text }] };
                parts.extend(images);
                out.push(ChatMessage::new(ChatRole::User, parts));
            }
            Role::User | Role::System if !text.is_empty() => out.push(ChatMessage::new(role(message.role), text)),
            Role::User | Role::System => {}
        }
    }
    out
}

fn role(role: Role) -> ChatRole {
    match role {
        Role::User => ChatRole::User,
        Role::Assistant => ChatRole::Assistant,
        Role::System => ChatRole::System,
    }
}

#[must_use]
pub fn image_part(source: &Value) -> Part {
    let url = if source["type"] == "base64" {
        format!("data:{};base64,{}", source["media_type"].as_str().unwrap_or("image/png"), source["data"].as_str().unwrap_or_default())
    } else {
        source["url"].as_str().unwrap_or_default().to_string()
    };
    Part::ImageUrl { image_url: ImageUrl { url } }
}

/// A `tool_result`'s content as text, and its images.
pub fn tool_result_parts(content: &Value) -> (String, Vec<Part>) {
    let items = match content {
        Value::Null => return (String::new(), vec![]),
        Value::String(text) => return (text.clone(), vec![]),
        Value::Array(items) => items.as_slice(),
        other => std::slice::from_ref(other),
    };
    let (mut texts, mut images) = (Vec::new(), Vec::new());
    for item in items {
        match item {
            Value::Object(o) if o.get("type").is_some_and(|t| t == "image") => images.push(image_part(&item["source"])),
            Value::Object(o) => texts.push(o.get("text").and_then(Value::as_str).map_or_else(|| item.to_string(), String::from)),
            Value::String(text) => texts.push(text.clone()),
            other => texts.push(other.to_string()),
        }
    }
    (texts.join("\n"), images)
}

/// The head of `[Tool: X (ID: ...)]\nInput: {...}`, the text some proxies flattened tool calls into. A model that
/// sees it in its history writes calls that way instead of calling the tool, so it is cut from assistant turns.
static FAKE_TOOL_CALL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[Tool: [^\]\n]*\(ID: [^)\n]*\)\]\nInput: ").unwrap());

pub fn strip_fake_tool_calls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(head) = FAKE_TOOL_CALL.find(rest) {
        out.push_str(&rest[..head.start()]);
        // the call's input runs to the next call, a blank line, or the end
        let tail = &rest[head.end()..];
        let end = [tail.find("\n[Tool: "), tail.find("\n\n")].into_iter().flatten().min().unwrap_or(tail.len());
        rest = &tail[end..];
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// Keeps the system prompt, the condition (the last message) and the newest transcript within `max_chars`,
/// starting on a user turn that carries a truncation note.
pub fn trim_goal_check(messages: Vec<ChatMessage>, max_chars: usize) -> Vec<ChatMessage> {
    let head_len = usize::from(messages.first().is_some_and(|m| m.role == ChatRole::System));
    if messages.len() <= head_len + 1 {
        return messages;
    }
    let fixed: usize = messages[..head_len].iter().chain(messages.last()).map(ChatMessage::chars).sum();
    let transcript = &messages[head_len..messages.len() - 1];
    let mut budget = max_chars.saturating_sub(fixed);
    if transcript.iter().map(ChatMessage::chars).sum::<usize>() <= budget {
        return messages;
    }
    let mut start = transcript.len();
    while start > 0 && transcript[start - 1].chars() <= budget {
        start -= 1;
        budget -= transcript[start].chars();
    }
    while start < transcript.len() && transcript[start].role != ChatRole::User {
        start += 1;
    }
    let note = GOAL_CHECK_TRUNCATED_NOTE.replacen("{}", &start.to_string(), 1);
    let mut kept = transcript[start..].to_vec();
    match kept.first_mut() {
        Some(first) => {
            first.content = Some(match first.content.take() {
                Some(ChatContent::Parts(parts)) => ChatContent::Parts(std::iter::once(Part::Text { text: note }).chain(parts).collect()),
                Some(ChatContent::Text(text)) => format!("{note}\n\n{text}").into(),
                None => note.into(),
            });
        }
        None => kept.push(ChatMessage::new(ChatRole::User, note)),
    }
    tracing::warn!("goal check: dropped the oldest {start} of {} transcript messages", transcript.len());
    let mut out = messages[..head_len].to_vec();
    out.extend(kept);
    out.extend(messages.last().cloned());
    out
}

/// Splits user and tool text over `limit` characters into consecutive messages.
///
/// A tool message keeps its `tool_call_id` on the first piece; the rest become user messages placed after the last
/// tool result of that turn, since tool results must directly follow their calls. Assistant turns are left alone.
pub fn split_oversized(messages: Vec<ChatMessage>, limit: usize) -> Vec<ChatMessage> {
    let chunk = limit.saturating_sub(1_000).max(1);
    let mut out = Vec::with_capacity(messages.len());
    let mut deferred = Vec::new();
    for message in messages {
        if message.role != ChatRole::Tool {
            out.append(&mut deferred);
        }
        if !matches!(message.role, ChatRole::User | ChatRole::Tool) || message.chars() - images_chars(&message) <= limit {
            out.push(message);
            continue;
        }
        match (message.role, message.content) {
            (ChatRole::Tool, Some(ChatContent::Text(text))) => {
                let mut pieces = split_text(&text, chunk).into_iter();
                tracing::warn!("split a {}-character tool message for the upstream", text.chars().count());
                out.push(ChatMessage { content: pieces.next().map(Into::into), ..message });
                deferred.extend(pieces.map(|p| ChatMessage::new(ChatRole::User, p)));
            }
            (_, Some(ChatContent::Text(text))) => {
                tracing::warn!("split a {}-character user message for the upstream", text.chars().count());
                out.extend(split_text(&text, chunk).into_iter().map(|p| ChatMessage::new(ChatRole::User, p)));
            }
            (_, Some(ChatContent::Parts(parts))) => {
                // the text parts are joined and split; images ride along on the last piece
                let (texts, images): (Vec<Part>, Vec<Part>) = parts.into_iter().partition(|p| matches!(p, Part::Text { .. }));
                let text = texts.into_iter().map(|p| if let Part::Text { text } = p { text } else { unreachable!() }).collect::<Vec<_>>().join("\n");
                tracing::warn!("split a {}-character user message for the upstream", text.chars().count());
                let mut pieces = split_text(&text, chunk);
                let last = pieces.pop().unwrap_or_default();
                out.extend(pieces.into_iter().map(|p| ChatMessage::new(ChatRole::User, p)));
                out.push(ChatMessage::new(ChatRole::User, std::iter::once(Part::Text { text: last }).chain(images).collect::<Vec<_>>()));
            }
            (role, content) => out.push(ChatMessage { role, content, tool_calls: None, tool_call_id: None }),
        }
    }
    out.append(&mut deferred);
    out
}

fn images_chars(message: &ChatMessage) -> usize {
    match &message.content {
        Some(ChatContent::Parts(parts)) => parts.iter().filter(|p| matches!(p, Part::ImageUrl { .. })).count() * crate::openai::IMAGE_CHARS,
        _ => 0,
    }
}

fn split_text(text: &str, chunk: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    chars.chunks(chunk).map(|c| c.iter().collect()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ModelsConfig, Route};

    fn config() -> Config {
        let mut config: Config = toml::from_str(
            r#"
            [upstream]
            base_url = "http://upstream/v1"
            max_message_chars = 1000000
            max_messages = 2000
            [models]
            default = "big"
            "#,
        )
        .unwrap();
        config.models = ModelsConfig {
            default: Some("big".into()),
            routes: vec![Route { contains: "haiku".into(), model: "small".into() }],
            classifier: Some("small".into()),
            goal_check: Some("mid".into()),
        };
        config
    }

    fn convert(body: &Value) -> Value {
        let mut base = json!({"model": "claude-opus-5", "max_tokens": 64000});
        base.as_object_mut().unwrap().extend(body.as_object().unwrap().clone());
        let request: MessagesRequest = serde_json::from_value(base).unwrap();
        serde_json::to_value(chat_request(&request, Kind::of(&request), &config()).unwrap()).unwrap()
    }

    fn read_tool() -> Value {
        json!([{"name": "Read", "description": "", "input_schema": {"type": "object", "properties": {}}}])
    }

    fn tool_turns(last_text: &str) -> Value {
        json!([
            {"role": "user", "content": "read x"},
            {"role": "assistant", "content": [{"type": "text", "text": "Reading."}, {"type": "tool_use", "id": "t1", "name": "Read", "input": {"p": "x"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "body"}, {"type": "text", "text": last_text}]},
        ])
    }

    fn goal_schema() -> Value {
        json!({"type": "object", "properties": {"ok": {"type": "boolean"}, "reason": {"type": "string"}}, "required": ["ok", "reason"]})
    }

    #[test]
    fn a_system_turn_among_the_messages_goes_on_as_a_system_message() {
        let out = convert(&json!({"messages": [
            {"role": "user", "content": "hi"},
            {"role": "system", "content": "note"},
            {"role": "system", "content": [{"type": "text", "text": "block note"}]},
        ]}));
        assert_eq!(out["messages"][1], json!({"role": "system", "content": "note"}));
        assert_eq!(out["messages"][2], json!({"role": "system", "content": "block note"}));
    }

    #[test]
    fn thinking_blocks_are_dropped() {
        let out = convert(&json!({"messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [{"type": "thinking", "thinking": "", "signature": "x"}, {"type": "redacted_thinking", "data": "y"}, {"type": "text", "text": "hello"}]},
        ]}));
        assert_eq!(out["messages"][1], json!({"role": "assistant", "content": "hello"}));
    }

    #[test]
    fn tool_calls_become_real_tool_calls_and_results() {
        let out = convert(&json!({"messages": tool_turns("next?"), "tools": read_tool()}));
        let m = &out["messages"];
        assert_eq!(m[1]["tool_calls"], json!([{"id": "t1", "type": "function", "function": {"name": "Read", "arguments": "{\"p\":\"x\"}"}}]));
        assert_eq!(m[1]["content"], "Reading.");
        assert_eq!(m[2], json!({"role": "tool", "tool_call_id": "t1", "content": "body"}));
        assert_eq!(m[3], json!({"role": "user", "content": "next?"}));
    }

    #[test]
    fn tool_history_is_flattened_to_text_when_the_request_has_no_tools() {
        let out = convert(&json!({"messages": tool_turns("summarise")}));
        assert!(out.get("tools").is_none());
        let m = out["messages"].as_array().unwrap();
        assert!(m.iter().all(|m| m.get("tool_calls").is_none() && m["role"] != "tool"));
        assert_eq!(m[1], json!({"role": "assistant", "content": "Reading.\n(called Read: {\"p\":\"x\"})"}));
        assert_eq!(m[2], json!({"role": "user", "content": "(Read result)\nbody\nsummarise"}));
    }

    #[test]
    fn server_tools_alone_count_as_no_tools() {
        let out = convert(&json!({"messages": tool_turns("x"), "tools": [{"type": "bash_20250124", "name": "bash"}]}));
        assert!(out.get("tools").is_none() && out.get("tool_choice").is_none());
    }

    #[test]
    fn images_are_sent_as_image_parts_even_from_tool_results() {
        let out = convert(&json!({"messages": [
            {"role": "user", "content": "look"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "Read", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}]}]},
        ], "tools": read_tool()}));
        let m = out["messages"].as_array().unwrap();
        assert_eq!(m[2], json!({"role": "tool", "tool_call_id": "t1", "content": "[image attached below]"}));
        assert_eq!(m[3]["content"], json!([{"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}]));
    }

    #[test]
    fn old_fake_tool_call_text_is_stripped_from_assistant_turns_only() {
        let fake = "Doing it.\n[Tool: Bash (ID: x)]\nInput: {\"command\": \"ls\"}";
        let out = convert(&json!({"messages": [
            {"role": "user", "content": [{"type": "text", "text": fake}]},
            {"role": "assistant", "content": [{"type": "text", "text": fake}]},
        ]}));
        assert_eq!(out["messages"][0]["content"], fake);
        assert_eq!(out["messages"][1]["content"], "Doing it.");
    }

    #[test]
    fn fake_tool_calls_end_at_the_next_call_or_a_blank_line() {
        let text = "a\n[Tool: X (ID: 1)]\nInput: {}\n[Tool: Y (ID: 2)]\nInput: {\n}\n\nkept";
        assert_eq!(strip_fake_tool_calls(text), "a\n\n\n\nkept");
    }

    #[test]
    fn structured_output_is_passed_on_as_strict_json_schema() {
        let schema = json!({"type": "object", "properties": {"x": {"type": "boolean"}}, "required": ["x"]});
        let out = convert(&json!({"messages": [{"role": "user", "content": "x"}], "output_config": {"format": {"type": "json_schema", "schema": schema}}}));
        assert_eq!(out["response_format"], json!({"type": "json_schema", "json_schema": {"name": "output", "schema": schema, "strict": true}}));
        assert_eq!(out["model"], "big");
    }

    #[test]
    fn a_classifier_gets_its_model_and_an_output_floor() {
        let out = convert(&json!({"messages": [{"role": "user", "content": "x"}], "max_tokens": 64, "stop_sequences": ["</block>"]}));
        assert_eq!((out["model"].as_str(), out["max_completion_tokens"].as_u64()), (Some("small"), Some(2048)));
        assert_eq!(out["stop"], json!(["</block>"]));
    }

    #[test]
    fn the_output_limit_is_not_capped() {
        assert_eq!(convert(&json!({"messages": [{"role": "user", "content": "x"}]}))["max_completion_tokens"], 64000);
    }

    #[test]
    fn tool_choice_maps_onto_openai_names() {
        for (choice, want) in [
            (json!({"type": "auto"}), json!("auto")),
            (json!({"type": "any"}), json!("required")),
            (json!({"type": "tool", "name": "Read"}), json!({"type": "function", "function": {"name": "Read"}})),
        ] {
            let out = convert(&json!({"messages": [{"role": "user", "content": "x"}], "tools": read_tool(), "tool_choice": choice}));
            assert_eq!(out["tool_choice"], want);
        }
    }

    #[test]
    fn a_long_goal_check_keeps_only_the_recent_transcript_and_the_condition() {
        let big = "a".repeat(800_000 / 3);
        let mut messages: Vec<Value> =
            (0..6).map(|i| json!({"role": if i % 2 == 0 { "user" } else { "assistant" }, "content": format!("{i} {big}")})).collect();
        messages.push(json!({"role": "user", "content": "Condition: done"}));
        let out = convert(&json!({"messages": messages, "system": "judge", "output_config": {"format": {"type": "json_schema", "schema": goal_schema()}}}));
        let m = out["messages"].as_array().unwrap();
        assert_eq!(out["model"], "mid");
        assert_eq!(m[0], json!({"role": "system", "content": "judge"}));
        assert_eq!(m.last().unwrap(), &json!({"role": "user", "content": "Condition: done"}));
        let first = m[1]["content"].as_str().unwrap();
        assert!(first.starts_with("[Earlier conversation truncated — ".replace(" — ", " to fit the hook evaluator's time limit — ").as_str()));
        assert!(first.contains("4 earlier messages omitted") && first.ends_with(&format!("4 {big}")));
        assert_eq!(m[2]["content"], format!("5 {big}"));
        assert_eq!(m.len(), 4);
    }

    #[test]
    fn a_short_goal_check_is_sent_whole() {
        let history = json!([{"role": "user", "content": "go"}, {"role": "assistant", "content": "done"}, {"role": "user", "content": "Condition: done"}]);
        let out = convert(&json!({"messages": history, "output_config": {"format": {"type": "json_schema", "schema": goal_schema()}}}));
        assert_eq!(out["messages"], history);
    }

    #[test]
    fn oversized_user_and_tool_messages_are_split_under_the_cap() {
        let big = "a".repeat(1_000_005);
        let out = split_oversized(
            vec![ChatMessage::tool("t1", big.clone()), ChatMessage::new(ChatRole::Assistant, big.clone()), ChatMessage::new(ChatRole::User, "next")],
            1_000_000,
        );
        let text = |m: &ChatMessage| match &m.content {
            Some(ChatContent::Text(t)) => t.clone(),
            _ => panic!(),
        };
        // the overflow goes right after the tool results, before the assistant turn
        assert_eq!(out.iter().map(|m| m.role).collect::<Vec<_>>(), [ChatRole::Tool, ChatRole::User, ChatRole::Assistant, ChatRole::User]);
        assert_eq!(out[0].tool_call_id.as_deref(), Some("t1"));
        assert_eq!(text(&out[0]) + &text(&out[1]), big);
        assert!(text(&out[0]).len() <= 1_000_000 && text(&out[2]) == big);
    }

    #[test]
    fn split_tool_overflow_goes_after_all_tool_results_of_the_turn() {
        let big = "a".repeat(1_000_005);
        let assistant = ChatMessage { role: ChatRole::Assistant, content: None, tool_calls: Some(vec![]), tool_call_id: None };
        let out = split_oversized(
            vec![assistant, ChatMessage::tool("a", big), ChatMessage::tool("b", "small".into()), ChatMessage::new(ChatRole::User, "next")],
            1_000_000,
        );
        let roles: Vec<_> = out.iter().map(|m| m.role).collect();
        assert_eq!(roles, [ChatRole::Assistant, ChatRole::Tool, ChatRole::Tool, ChatRole::User, ChatRole::User]);
        assert_eq!(out[4].content, Some("next".into()));
    }

    #[test]
    fn split_user_content_list_keeps_images_on_the_last_piece() {
        let image = Part::ImageUrl { image_url: ImageUrl { url: "data:image/png;base64,AAAA".into() } };
        let message = ChatMessage::new(ChatRole::User, vec![Part::Text { text: "a".repeat(1_000_005) }, image.clone()]);
        let out = split_oversized(vec![message], 1_000_000);
        assert_eq!(out.len(), 2);
        match &out[1].content {
            Some(ChatContent::Parts(parts)) => assert_eq!(parts.last(), Some(&image)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_split_never_cuts_a_character_in_half() {
        assert_eq!(split_text("æøå", 2), ["æø", "å"]);
    }

    #[test]
    fn a_conversation_over_the_message_cap_is_refused() {
        let messages: Vec<Value> = (0..2001).map(|i| json!({"role": if i % 2 == 0 { "user" } else { "assistant" }, "content": format!("m{i}")})).collect();
        let request: MessagesRequest = serde_json::from_value(json!({"model": "m", "max_tokens": 1, "messages": messages})).unwrap();
        let error = chat_request(&request, Kind::Main, &config()).unwrap_err();
        assert!(error.to_anthropic().1["error"]["message"].as_str().unwrap().starts_with("prompt is too long: "));
    }
}
