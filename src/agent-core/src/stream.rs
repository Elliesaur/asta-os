//! Assembling a streamed Messages API reply (server-sent events) into whole
//! content blocks, strictly: malformed events, deltas for blocks that were
//! never started and replies that end early are errors. No I/O and no `std`:
//! every transport (keyproxy over HTTP, OpenRouter through curl) feeds it the bytes it receives.

use crate::json::Json;
use crate::sse::SseParser;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::time::Duration;

#[derive(Clone, Debug)]
pub struct Config {
    /// keyproxy address, "host:port".
    pub addr: String,
    /// Per-run secret keyproxy demands in `x-asta-secret`.
    pub secret: String,
    pub model: String,
    pub max_tokens: u32,
    pub timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct Reply {
    pub content: Vec<Json>,
    pub stop_reason: String,
    pub usage: Option<Json>,
}

impl Reply {
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter(|b| b.str("type") == Some("text"))
            .filter_map(|b| b.str("text"))
            .collect::<Vec<_>>()
            .join("")
    }
}

/// Things the caller may want to show while a reply streams in.
pub enum Delta<'a> {
    Text(&'a str),
    Thinking(&'a str),
    ToolStart(&'a str),
}

struct BlockAcc {
    base: Json,
    text: String,
    thinking: String,
    signature: String,
    input_json: String,
}

impl BlockAcc {
    /// Rebuild the block with only the fields the API defines for its type, so
    /// what goes back in the conversation is exactly what keyproxy accepts.
    fn finish(self) -> Result<Json, String> {
        match self.base.str("type") {
            Some("text") => Ok(Json::obj().with("type", "text").with("text", self.text)),
            Some("thinking") => Ok(Json::obj()
                .with("type", "thinking")
                .with("thinking", self.thinking)
                .with("signature", self.signature)),
            Some("redacted_thinking") => {
                let data = self.base.str("data").ok_or("redacted thinking block without data")?;
                Ok(Json::obj().with("type", "redacted_thinking").with("data", data))
            }
            Some("tool_use") => {
                let input = if self.input_json.trim().is_empty() {
                    Json::obj()
                } else {
                    Json::parse(&self.input_json).map_err(|e| format!("tool input is not JSON: {}", e))?
                };
                let id = self.base.str("id").ok_or("tool call without an id")?;
                let name = self.base.str("name").ok_or("tool call without a name")?;
                Ok(Json::obj().with("type", "tool_use").with("id", id).with("name", name).with("input", input))
            }
            other => Err(format!("unsupported content block type {:?}", other.unwrap_or("(none)"))),
        }
    }
}

/// Most content blocks one reply may have; also bounds the index we accept.
const MAX_BLOCKS: usize = 256;
/// Most bytes of a streamed reply we accept before giving up.
const MAX_REPLY_BYTES: usize = 32 * 1024 * 1024;

/// The block index of a stream event. A missing or nonsensical index is an
/// error, never index 0: defaulting would overwrite another block.
fn block_index(data: &Json) -> Result<usize, String> {
    let n = data.get("index").and_then(Json::as_f64).ok_or("stream event without an index")?;
    if !(n >= 0.0 && n % 1.0 == 0.0 && n < MAX_BLOCKS as f64) {
        return Err(format!("stream event with an invalid index {}", n));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "whole, non-negative and below MAX_BLOCKS (checked above), so exact")]
    Ok(n as usize)
}

/// The request body for one streamed call.
pub fn request_body(cfg: &Config, system: &str, tools: &[Json], messages: &[Json]) -> String {
    Json::obj()
        .with("model", cfg.model.as_str())
        .with("max_tokens", cfg.max_tokens)
        .with("stream", true)
        .with("system", system)
        .with("tools", Json::Arr(tools.to_vec()))
        .with("messages", Json::Arr(messages.to_vec()))
        .to_string()
}

/// Feed it the response body as it arrives; `finish` gives the reply.
pub struct ReplyStream {
    parser: SseParser,
    blocks: Vec<Option<BlockAcc>>,
    done: Vec<(usize, Json)>,
    stop_reason: String,
    usage: Option<Json>,
    error: Option<String>,
    raw: Vec<u8>,
    received: usize,
}

impl Default for ReplyStream {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplyStream {
    pub fn new() -> ReplyStream {
        ReplyStream { parser: SseParser::new(), blocks: Vec::new(), done: Vec::new(), stop_reason: String::new(), usage: None, error: None, raw: Vec::new(), received: 0 }
    }

    pub fn feed(&mut self, chunk: &[u8], on_delta: &mut dyn FnMut(Delta)) {
        if self.error.is_some() {
            return;
        }
        self.received = self.received.saturating_add(chunk.len());
        if self.received > MAX_REPLY_BYTES {
            self.error = Some(format!("reply larger than {} bytes", MAX_REPLY_BYTES));
            return;
        }
        // Keep the first 4 KB, to quote if the reply turns out to be an error.
        let room = 4096usize.saturating_sub(self.raw.len());
        self.raw.extend(chunk.iter().take(room));
    for ev in self.parser.feed(chunk) {
        // Malformed protocol data is an error, never silently skipped.
        let data = match Json::parse(&ev.data) {
            Ok(d) => d,
            Err(e) => {
                self.error = Some(format!("unreadable stream event: {}", e));
                return;
            }
        };
        let kind = data.str("type").unwrap_or(ev.event.as_str()).to_string();
        match kind.as_str() {
            "message_start" => {
                if let Some(u) = data.get("message").and_then(|m| m.get("usage")) {
                    self.usage = Some(u.clone());
                }
            }
            "content_block_start" => {
                let index = match block_index(&data) {
                    Ok(i) => i,
                    Err(e) => {
                        self.error = Some(e);
                        continue;
                    }
                };
                let base = data.get("content_block").cloned().unwrap_or_else(Json::obj);
                if base.str("type") == Some("tool_use") {
                    on_delta(Delta::ToolStart(base.str("name").unwrap_or("?")));
                }
                let text = base.str("text").unwrap_or("").to_string();
                let thinking = base.str("thinking").unwrap_or("").to_string();
                let signature = base.str("signature").unwrap_or("").to_string();
                while self.blocks.len() <= index {
                    self.blocks.push(None);
                }
                if let Some(slot) = self.blocks.get_mut(index) {
                    *slot = Some(BlockAcc { base, text, thinking, signature, input_json: String::new() });
                }
            }
            "content_block_delta" => {
                let index = match block_index(&data) {
                    Ok(i) => i,
                    Err(e) => {
                        self.error = Some(e);
                        continue;
                    }
                };
                let Some(Some(acc)) = self.blocks.get_mut(index) else {
                    self.error = Some(format!("delta for block {} that was never started", index));
                    return;
                };
                let Some(delta) = data.get("delta") else { continue };
                match delta.str("type") {
                    Some("text_delta") => {
                        let t = delta.str("text").unwrap_or("");
                        acc.text.push_str(t);
                        on_delta(Delta::Text(t));
                    }
                    Some("thinking_delta") => {
                        let t = delta.str("thinking").unwrap_or("");
                        acc.thinking.push_str(t);
                        on_delta(Delta::Thinking(t));
                    }
                    Some("signature_delta") => acc.signature.push_str(delta.str("signature").unwrap_or("")),
                    Some("input_json_delta") => acc.input_json.push_str(delta.str("partial_json").unwrap_or("")),
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = match block_index(&data) {
                    Ok(i) => i,
                    Err(e) => {
                        self.error = Some(e);
                        continue;
                    }
                };
                if let Some(slot) = self.blocks.get_mut(index) {
                    if let Some(acc) = slot.take() {
                        match acc.finish() {
                            Ok(block) => self.done.push((index, block)),
                            Err(e) => self.error = Some(e),
                        }
                    }
                }
            }
            "message_delta" => {
                if let Some(r) = data.get("delta").and_then(|d| d.str("stop_reason")) {
                    self.stop_reason = r.to_string();
                }
                if let Some(u) = data.get("usage") {
                    self.usage = Some(u.clone());
                }
            }
            "error" => {
                let msg = data
                    .get("error")
                    .and_then(|e| e.str("message"))
                    .unwrap_or("unknown error")
                    .to_string();
                self.error = Some(format!("model error: {}", msg));
            }
            _ => {}
        }
    }
    }

    /// The finished reply, given the HTTP status.
    pub fn finish(mut self, status: u16) -> Result<Reply, String> {
        if status != 200 {
            let text = String::from_utf8_lossy(&self.raw).to_string();
            let msg = Json::parse(&text)
                .ok()
                .and_then(|j| j.get("error").and_then(|e| e.str("message")).map(str::to_string))
                .unwrap_or(text);
            return Err(format!("HTTP {}: {}", status, msg.trim()));
        }
        if let Some(e) = self.error {
            return Err(e);
        }
        if self.blocks.iter().any(Option::is_some) {
            return Err("stream ended with a content block still open".into());
        }
        if self.stop_reason.is_empty() {
            return Err("stream ended before the reply finished".into());
        }
        self.done.sort_by_key(|(i, _)| *i);
        Ok(Reply { content: self.done.into_iter().map(|(_, b)| b).collect(), stop_reason: self.stop_reason, usage: self.usage })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    fn acc(base: &str) -> BlockAcc {
        let base = Json::parse(base).unwrap_or_else(|_| Json::obj());
        BlockAcc { base, text: "hi".into(), thinking: String::new(), signature: String::new(), input_json: String::new() }
    }

    #[test]
    fn finished_blocks_keep_only_known_fields() {
        let text = acc(r#"{"type":"text","text":"","citations":[{"url":"x"}],"cache_control":{"type":"ephemeral"}}"#)
            .finish();
        assert_eq!(text.map(|b| b.to_string()), Ok(r#"{"type":"text","text":"hi"}"#.to_string()));
        let tool = acc(r#"{"type":"tool_use","id":"t1","name":"read_file","input":{},"extra":1}"#).finish();
        assert_eq!(tool.map(|b| b.to_string()), Ok(r#"{"type":"tool_use","id":"t1","name":"read_file","input":{}}"#.to_string()));
    }

    #[test]
    fn unknown_or_incomplete_blocks_are_errors() {
        assert!(acc(r#"{"type":"server_tool_use","id":"s1"}"#).finish().is_err());
        assert!(acc(r#"{"type":"tool_use","name":"read_file"}"#).finish().is_err());
        assert!(acc(r#"{}"#).finish().is_err());
    }

    #[test]
    fn block_index_is_never_defaulted() {
        let idx = |s: &str| block_index(&Json::parse(s).unwrap_or_else(|_| Json::obj()));
        assert_eq!(idx(r#"{"index":3}"#), Ok(3));
        for bad in [r#"{}"#, r#"{"index":-1}"#, r#"{"index":1.5}"#, r#"{"index":256}"#, r#"{"index":"0"}"#] {
            assert!(idx(bad).is_err(), "{}", bad);
        }
    }
}
