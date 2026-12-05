//! The Messages API over plain HTTP to keyproxy (Linux, std). The reply
//! logic itself is in `stream`, shared by every transport.

use crate::http;
use crate::json::Json;
pub use crate::stream::{Config, Delta, Reply};
use crate::stream::{request_body, ReplyStream};

pub fn headers(cfg: &Config) -> Vec<(&'static str, &str)> {
    vec![
        ("content-type", "application/json"),
        ("anthropic-version", "2023-06-01"),
        ("x-asta-secret", cfg.secret.as_str()),
    ]
}

/// One streamed call to POST /v1/messages.
pub fn send(cfg: &Config, system: &str, tools: &[Json], messages: &[Json], mut on_delta: impl FnMut(Delta)) -> Result<Reply, String> {
    let body = request_body(cfg, system, tools, messages);
    let mut stream = ReplyStream::new();
    let hdrs = headers(cfg);
    let resp = http::request(&cfg.addr, "POST", "/v1/messages", &hdrs, body.as_bytes(), cfg.timeout, |chunk| stream.feed(chunk, &mut on_delta))?;
    stream.finish(resp.status)
}
