//! agent-core: the parts of Asta's native agent that don't depend on where it
//! runs. `no_std` (with `alloc`): JSON, server-sent events, the reply stream
//! and the tool loop, usable without std (for firmware or other small targets). The
//! `std` feature adds the Linux HTTP client (`http`, `api`).

#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

#[cfg(feature = "std")]
pub mod api;
#[cfg(feature = "std")]
pub mod http;
pub mod json;
pub mod sse;
pub mod stream;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use json::Json;
use stream::{Config, Delta, Reply};

/// How a reply is fetched: (config, system, tools, messages, on_delta).
pub type SendFn<'a> = dyn FnMut(&Config, &str, &[Json], &[Json], &mut dyn FnMut(Delta)) -> Result<Reply, String> + 'a;

/// A tool the model can call.
pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    /// JSON schema of the input, as JSON text.
    pub schema: &'static str,
}

impl Tool {
    pub fn to_json(&self) -> Result<Json, String> {
        let schema = Json::parse(self.schema).map_err(|e| format!("tool {} has a bad schema: {}", self.name, e))?;
        Ok(Json::obj().with("name", self.name).with("description", self.description).with("input_schema", schema))
    }
}

/// Result of running one tool call.
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
}

/// A conversation with the model, plus the tool loop.
pub struct Agent {
    pub config: Config,
    pub system: String,
    pub tools: Vec<Json>,
    pub messages: Vec<Json>,
    pub max_rounds: usize,
}

impl Agent {
    pub fn new(config: Config, system: &str, tools: &[Tool]) -> Result<Agent, String> {
        Ok(Agent {
            config,
            system: system.to_string(),
            tools: tools.iter().map(Tool::to_json).collect::<Result<_, _>>()?,
            messages: Vec::new(),
            max_rounds: 8,
        })
    }

    pub fn reset(&mut self) {
        self.messages.clear();
    }

    /// Send `user_text`, run tool calls until the model stops, and return the
    /// final reply's text (over HTTP to keyproxy, on Linux).
    #[cfg(feature = "std")]
    pub fn ask(&mut self, user_text: &str, mut on_delta: impl FnMut(Delta), mut run_tool: impl FnMut(&str, &Json) -> ToolOutput) -> Result<String, String> {
        let mut send = |cfg: &Config, system: &str, tools: &[Json], messages: &[Json], d: &mut dyn FnMut(Delta)| api::send(cfg, system, tools, messages, d);
        self.ask_with(user_text, &mut send, &mut on_delta, &mut run_tool)
    }

    /// The same, with any way of sending a request (the agent's direct
    /// OpenRouter route uses curl).
    pub fn ask_with(
        &mut self,
        user_text: &str,
        send: &mut SendFn<'_>,
        on_delta: &mut dyn FnMut(Delta),
        run_tool: &mut dyn FnMut(&str, &Json) -> ToolOutput,
    ) -> Result<String, String> {
        // On any error, roll the conversation back to how it was, so a failed
        // turn (or a malformed tool call) can't poison every later request.
        let start = self.messages.len();
        let result = self.ask_inner(user_text, send, on_delta, run_tool);
        if result.is_err() {
            self.messages.truncate(start);
        }
        result
    }

    fn ask_inner(
        &mut self,
        user_text: &str,
        send: &mut SendFn<'_>,
        on_delta: &mut dyn FnMut(Delta),
        run_tool: &mut dyn FnMut(&str, &Json) -> ToolOutput,
    ) -> Result<String, String> {
        self.messages.push(Json::obj().with("role", "user").with("content", user_text));
        for _ in 0..self.max_rounds {
            let reply: Reply = send(&self.config, &self.system, &self.tools, &self.messages, &mut *on_delta)?;
            self.messages
                .push(Json::obj().with("role", "assistant").with("content", Json::Arr(reply.content.clone())));
            if reply.stop_reason != "tool_use" {
                return Ok(reply.text());
            }
            let mut results = Vec::new();
            for block in &reply.content {
                if block.str("type") != Some("tool_use") {
                    continue;
                }
                // A tool call missing its id, name or input is malformed: stop,
                // rather than answer it under an empty id.
                let (Some(name), Some(id), Some(input)) = (block.str("name"), block.str("id"), block.get("input")) else {
                    return Err("the model sent a malformed tool call (missing id, name or input)".into());
                };
                let input = input.clone();
                let out = run_tool(name, &input);
                let mut result = Json::obj()
                    .with("type", "tool_result")
                    .with("tool_use_id", id)
                    .with("content", out.content);
                if out.is_error {
                    result.set("is_error", true);
                }
                results.push(result);
            }
            if results.is_empty() {
                return Ok(reply.text());
            }
            self.messages.push(Json::obj().with("role", "user").with("content", Json::Arr(results)));
        }
        Err(format!("gave up after {} tool rounds", self.max_rounds))
    }
}
