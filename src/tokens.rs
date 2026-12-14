//! A rough token count for `/v1/messages/count_tokens`. The real count arrives with every reply; this only has to
//! be in the right range for Claude Code's context bookkeeping.

use crate::anthropic::{Block, Content, CountTokensRequest};

const CHARS_PER_TOKEN: usize = 4;
const IMAGE_TOKENS: usize = 1_600;

pub fn estimate(request: &CountTokensRequest) -> usize {
    let mut chars = request.system.as_ref().map_or(0, |s| s.texts().iter().map(|t| t.len()).sum());
    let mut images = 0;
    for tool in request.tools.iter().flatten() {
        chars += tool.name.len() + tool.description.as_ref().map_or(0, String::len) + tool.input_schema.as_ref().map_or(0, |s| s.to_string().len());
    }
    for message in &request.messages {
        match &message.content {
            Content::Text(text) => chars += text.len(),
            Content::Blocks(blocks) => {
                for block in blocks {
                    match block {
                        Block::Text { text } => chars += text.len(),
                        Block::Image { .. } => images += 1,
                        Block::ToolUse { name, input, .. } => chars += name.len() + input.to_string().len(),
                        Block::ToolResult { content, .. } => {
                            let (text, parts) = crate::convert::tool_result_parts(content);
                            chars += text.len();
                            images += parts.len();
                        }
                        Block::Other => {}
                    }
                }
            }
        }
    }
    chars.div_ceil(CHARS_PER_TOKEN) + images * IMAGE_TOKENS
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_counts_by_characters_and_images_by_a_flat_rate() {
        let request: CountTokensRequest = serde_json::from_value(json!({
            "system": "abcd",
            "messages": [{"role": "user", "content": [{"type": "text", "text": "abcdefgh"}, {"type": "image", "source": {}}]}],
        }))
        .unwrap();
        assert_eq!(estimate(&request), 3 + IMAGE_TOKENS);
    }
}
