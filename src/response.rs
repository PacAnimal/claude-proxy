//! `OpenAI` chat completion -> Anthropic message.

use serde_json::{Value, json};

use crate::anthropic::{Reply, message_id, short_id};
use crate::openai::ChatCompletion;

#[must_use]
pub fn stop_reason(finish_reason: Option<&str>) -> &'static str {
    match finish_reason {
        Some("length") => "max_tokens",
        Some("tool_calls") => "tool_use",
        Some("content_filter") => "refusal",
        _ => "end_turn",
    }
}

/// a tool call's arguments as the JSON object Anthropic's `input` must be
#[must_use]
pub fn tool_input(arguments: &str) -> Value {
    if arguments.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(arguments).unwrap_or_else(|_| {
        tracing::warn!("tool arguments are not JSON: {}", crate::text::head(arguments, 200));
        json!({"raw": arguments})
    })
}

pub fn reply(completion: ChatCompletion) -> Reply {
    let usage = completion.usage.unwrap_or_default().to_anthropic();
    let Some(choice) = completion.choices.into_iter().next() else {
        return Reply { id: message_id(), content: vec![json!({"type": "text", "text": ""})], stop_reason: "end_turn".into(), usage };
    };
    let mut content = Vec::new();
    if let Some(text) = choice.message.content.filter(|t| !t.is_empty()) {
        content.push(json!({"type": "text", "text": text}));
    }
    for call in choice.message.tool_calls.into_iter().flatten() {
        let id = if call.id.is_empty() { format!("toolu_{}", short_id()) } else { call.id };
        content.push(json!({"type": "tool_use", "id": id, "name": call.function.name, "input": tool_input(&call.function.arguments)}));
    }
    if content.is_empty() {
        content.push(json!({"type": "text", "text": ""}));
    }
    let id = completion.id.filter(|i| !i.is_empty()).unwrap_or_else(message_id);
    Reply { id, content, stop_reason: stop_reason(choice.finish_reason.as_deref()).into(), usage }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn completion(body: Value) -> ChatCompletion {
        serde_json::from_value(body).unwrap()
    }

    #[test]
    fn text_and_tool_calls_become_content_blocks() {
        let out = reply(completion(json!({"id": "r1", "choices": [{"message": {"content": "Reading.", "tool_calls": [
            {"id": "c1", "type": "function", "function": {"name": "Read", "arguments": "{\"p\":\"x\"}"}}]}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 2, "prompt_tokens_details": {"cached_tokens": 4}}})));
        assert_eq!(out.content, [json!({"type": "text", "text": "Reading."}), json!({"type": "tool_use", "id": "c1", "name": "Read", "input": {"p": "x"}})]);
        assert_eq!(out.stop_reason, "tool_use");
        assert_eq!((out.usage.input_tokens, out.usage.cache_read_input_tokens, out.usage.output_tokens), (6, 4, 2));
    }

    #[test]
    fn an_empty_reply_still_has_a_text_block() {
        let out = reply(completion(json!({"choices": [{"message": {"content": null}, "finish_reason": "stop"}]})));
        assert_eq!(out.content, [json!({"type": "text", "text": ""})]);
        assert!(out.id.starts_with("msg_"));
    }

    #[test]
    fn unparseable_arguments_are_kept_raw() {
        assert_eq!(tool_input("{oops"), json!({"raw": "{oops"}));
        assert_eq!(tool_input(""), json!({}));
    }
}
