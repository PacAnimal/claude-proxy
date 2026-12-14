//! What a request is for, and which upstream model serves it.

use serde_json::Value;

use crate::anthropic::MessagesRequest;
use crate::config::ModelsConfig;

/// Claude Code's auto mode permission classifier. Some versions send these stop sequences, others only the prompt.
const CLASSIFIER_STOP_SEQUENCES: [&str; 2] = ["</block>", "</severity>"];
const CLASSIFIER_PROMPT_START: &str = "You are a security ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Main,
    /// auto mode's permission classifier: small, latency-critical, hedged
    Classifier,
    /// a prompt hook such as /goal's stop check: no tools, answer forced into `{ok, reason}`
    GoalCheck,
    /// Claude Code's `WebSearch`, which asks for Anthropic's server-side search tool
    WebSearch,
}

impl Kind {
    #[must_use]
    pub fn of(request: &MessagesRequest) -> Kind {
        if web_search_tool(request).is_some() {
            Kind::WebSearch
        } else if is_classifier(request) {
            Kind::Classifier
        } else if is_goal_check(request) {
            Kind::GoalCheck
        } else {
            Kind::Main
        }
    }

    #[must_use]
    pub fn label(self) -> Option<&'static str> {
        match self {
            Kind::Main | Kind::WebSearch => None,
            Kind::Classifier => Some("classifier"),
            Kind::GoalCheck => Some("goal-check"),
        }
    }
}

#[must_use]
pub fn web_search_tool(request: &MessagesRequest) -> Option<&crate::anthropic::Tool> {
    request.tools.iter().flatten().find(|t| t.kind.as_deref().is_some_and(|k| k.starts_with("web_search_")))
}

fn is_classifier(request: &MessagesRequest) -> bool {
    let stops = request.stop_sequences.iter().flatten().any(|s| CLASSIFIER_STOP_SEQUENCES.contains(&s.as_str()));
    stops || request.system.as_ref().is_some_and(|s| s.texts().iter().any(|t| t.trim_start().starts_with(CLASSIFIER_PROMPT_START)))
}

fn is_goal_check(request: &MessagesRequest) -> bool {
    if request.tools.as_ref().is_some_and(|t| !t.is_empty()) {
        return false;
    }
    let required = json_schema(request).and_then(|s| s.get("required")).and_then(Value::as_array);
    required.is_some_and(|r| ["ok", "reason"].iter().all(|k| r.iter().any(|v| v == k)))
}

/// the schema of a structured output request (`output_config.format`)
#[must_use]
pub fn json_schema(request: &MessagesRequest) -> Option<&Value> {
    let format = request.output_config.as_ref()?.get("format")?;
    (format.get("type")? == "json_schema").then(|| format.get("schema")).flatten().filter(|s| s.is_object())
}

/// The upstream model for a request. The config decides, never the client: a client's model name only picks a route.
#[must_use]
pub fn model(config: &ModelsConfig, requested: &str, kind: Kind) -> String {
    let routed = || {
        let name = requested.to_lowercase();
        config
            .routes
            .iter()
            .find(|r| name.contains(&r.contains.to_lowercase()))
            .map(|r| r.model.clone())
            .or_else(|| config.default.clone())
            .unwrap_or_else(|| requested.to_string())
    };
    match kind {
        Kind::Classifier => config.classifier.clone().unwrap_or_else(routed),
        Kind::GoalCheck => config.goal_check.clone().unwrap_or_else(routed),
        Kind::Main | Kind::WebSearch => routed(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Route;
    use serde_json::json;

    fn request(body: &Value) -> MessagesRequest {
        let mut base = json!({"model": "claude-opus-4", "max_tokens": 10, "messages": [{"role": "user", "content": "x"}]});
        base.as_object_mut().unwrap().extend(body.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    fn models() -> ModelsConfig {
        ModelsConfig {
            default: Some("big".into()),
            routes: vec![Route { contains: "haiku".into(), model: "small".into() }, Route { contains: "sonnet".into(), model: "mid".into() }],
            classifier: Some("small".into()),
            goal_check: Some("mid".into()),
        }
    }

    const GOAL_SCHEMA: &str = r#"{"type":"object","properties":{"ok":{"type":"boolean"},"reason":{"type":"string"}},"required":["ok","reason"]}"#;

    fn goal_format() -> Value {
        json!({"output_config": {"format": {"type": "json_schema", "schema": serde_json::from_str::<Value>(GOAL_SCHEMA).unwrap()}}})
    }

    #[test]
    fn every_model_name_is_routed_by_the_config() {
        let config = models();
        for (name, want) in [("claude-sonnet-5", "mid"), ("Claude-HAIKU-4-5", "small"), ("claude-opus-5", "big"), ("gpt-5", "big")] {
            assert_eq!(model(&config, name, Kind::Main), want, "{name}");
        }
    }

    #[test]
    fn without_a_default_an_unrouted_model_passes_through() {
        let config = ModelsConfig { default: None, ..models() };
        assert_eq!(model(&config, "claude-opus-5", Kind::Main), "claude-opus-5");
    }

    #[test]
    fn the_classifier_is_found_by_stop_sequences_or_by_its_prompt() {
        assert_eq!(Kind::of(&request(&json!({"stop_sequences": ["</block>"]}))), Kind::Classifier);
        assert_eq!(Kind::of(&request(&json!({"system": [{"type": "text", "text": "  You are a security monitor"}]}))), Kind::Classifier);
        assert_eq!(Kind::of(&request(&json!({"system": "You are Claude Code"}))), Kind::Main);
        assert_eq!(model(&models(), "claude-opus-5", Kind::Classifier), "small");
    }

    #[test]
    fn a_goal_check_is_structured_output_without_tools() {
        assert_eq!(Kind::of(&request(&goal_format())), Kind::GoalCheck);
        let mut with_tools = goal_format();
        with_tools["tools"] = json!([{"name": "Read", "input_schema": {"type": "object"}}]);
        assert_eq!(Kind::of(&request(&with_tools)), Kind::Main);
        assert_eq!(model(&models(), "claude-opus-5", Kind::GoalCheck), "mid");
    }

    #[test]
    fn a_web_search_server_tool_marks_a_web_search() {
        let r = request(&json!({"tools": [{"type": "web_search_20250305", "name": "web_search", "max_uses": 8}]}));
        assert_eq!(Kind::of(&r), Kind::WebSearch);
    }
}
