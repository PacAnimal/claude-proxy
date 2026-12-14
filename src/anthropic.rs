//! The parts of Anthropic's Messages API that Claude Code sends and reads.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Deserialize)]
pub struct MessagesRequest {
    pub model: String,
    pub max_tokens: u32,
    pub messages: Vec<Message>,
    pub system: Option<System>,
    pub stop_sequences: Option<Vec<String>>,
    #[serde(default)]
    pub stream: bool,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub tools: Option<Vec<Tool>>,
    pub tool_choice: Option<Value>,
    pub output_config: Option<Value>,
    pub safeguards: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CountTokensRequest {
    pub messages: Vec<Message>,
    pub system: Option<System>,
    pub tools: Option<Vec<Tool>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum System {
    Text(String),
    Blocks(Vec<SystemBlock>),
}

#[derive(Debug, Clone, Deserialize)]
pub struct SystemBlock {
    pub text: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    /// a system turn among the messages, as clients send for mid-conversation instructions
    System,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Content,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Content {
    Text(String),
    Blocks(Vec<Block>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    Image {
        source: Value,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        #[serde(default)]
        content: Value,
    },
    /// thinking, `redacted_thinking` and anything else an OpenAI-shaped upstream can't take
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Tool {
    pub name: String,
    /// set on server tools such as `web_search_20250305`, which carry options instead of an `input_schema`
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub description: Option<String>,
    pub input_schema: Option<Value>,
    #[serde(flatten)]
    pub options: Map<String, Value>,
}

impl System {
    #[must_use]
    pub fn texts(&self) -> Vec<&str> {
        match self {
            System::Text(text) => vec![text.as_str()],
            System::Blocks(blocks) => blocks.iter().filter_map(|b| b.text.as_deref()).collect(),
        }
    }
}

impl Message {
    #[must_use]
    pub fn blocks(role: Role, blocks: Vec<Block>) -> Self {
        Self { role, content: Content::Blocks(blocks) }
    }
}

/// A finished reply, as a non-streaming Messages API response carries it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reply {
    pub id: String,
    pub content: Vec<Value>,
    pub stop_reason: String,
    pub usage: Usage,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
}

impl Usage {
    pub fn add(&mut self, other: Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_input_tokens += other.cache_read_input_tokens;
    }

    #[must_use]
    pub fn to_json(self) -> Value {
        json!({
            "input_tokens": self.input_tokens,
            "output_tokens": self.output_tokens,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": self.cache_read_input_tokens,
        })
    }
}

impl Reply {
    #[must_use]
    pub fn to_json(&self, model: &str) -> Value {
        json!({
            "id": self.id,
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": self.content,
            "stop_reason": self.stop_reason,
            "stop_sequence": null,
            "usage": self.usage.to_json(),
        })
    }

    #[must_use]
    pub fn tool_uses(&self) -> Vec<ToolCall> {
        self.content
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .map(|b| ToolCall {
                id: b["id"].as_str().unwrap_or_default().into(),
                name: b["name"].as_str().unwrap_or_default().into(),
                input: b["input"].clone(),
            })
            .collect()
    }
}

/// A tool call the model made, as the judge reviews it.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

#[must_use]
pub fn message_id() -> String {
    format!("msg_{}", short_id())
}

#[must_use]
pub fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..24].to_string()
}
