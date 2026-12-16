//! `claude -p`: Claude Code's print mode, one JSON result object per call, or
//! a stream of events ending in that object when the call may be stopped
//! early (see [`super::Invocation::stream`]).

use serde_json::Value;

use super::{Invocation, Reply};

/// Without a caller system prompt Claude Code would use its own coding-agent
/// prompt; a neutral one keeps the call close to a plain API request.
pub(super) const DEFAULT_SYSTEM_PROMPT: &str = "You are a helpful assistant.";

pub(super) fn args(inv: &Invocation) -> Vec<String> {
    let format: &[&str] = if inv.stream {
        &["--output-format", "stream-json", "--verbose", "--include-partial-messages"]
    } else {
        &["--output-format", "json"]
    };
    let rest = [
        "--model",
        &inv.model,
        // No tools, no project or user settings, no MCP servers: the model
        // answers the prompt and nothing else runs.
        "--tools",
        "",
        "--setting-sources",
        "",
        "--strict-mcp-config",
        "--system-prompt",
        inv.system.as_deref().unwrap_or(DEFAULT_SYSTEM_PROMPT),
    ];
    let mut args: Vec<String> =
        ["-p"].iter().chain(format).chain(&rest).map(|a| a.to_string()).collect();
    if let Some(id) = &inv.resume {
        args.push("--resume".into());
        args.push(id.clone());
    }
    args
}

/// The prompt goes to stdin; the system prompt travels as a flag.
pub(super) fn stdin(inv: &Invocation) -> String {
    inv.prompt.clone()
}

/// The text a streamed output line adds to the reply, if it is a text delta.
pub(super) fn text_delta(line: &str) -> Option<String> {
    let v: Value = serde_json::from_str(line).ok()?;
    let delta = &v["event"]["delta"];
    (v["type"] == "stream_event" && delta["type"] == "text_delta")
        .then(|| delta["text"].as_str().map(String::from))
        .flatten()
}

/// Read the CLI's answer: the `json` result object, or the result event of a
/// stream. A stream the router stopped early has no result event; its reply
/// is assembled from the events (see [`parse_stopped`]).
pub(super) fn parse(stdout: &str, stopped: bool) -> anyhow::Result<Reply> {
    if let Ok(v) = serde_json::from_str::<Value>(stdout.trim()) {
        return parse_result(&v);
    }
    let events: Vec<Value> = stdout.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    match events.iter().find(|e| e["type"] == "result") {
        Some(result) => parse_result(result),
        None if stopped && !events.is_empty() => Ok(parse_stopped(&events)),
        None => Err(anyhow::anyhow!("unreadable `claude` output: {}", super::truncate(stdout, 500))),
    }
}

/// The reply of a stream stopped before its result event: the streamed text,
/// the input usage the model reported when it started, and output tokens
/// estimated from the streamed text and thinking (about four characters a
/// token), since the model never reported them.
fn parse_stopped(events: &[Value]) -> Reply {
    let mut text = String::new();
    let mut thinking_chars = 0;
    let mut usage = &Value::Null;
    for e in events {
        let event = &e["event"];
        match event["type"].as_str() {
            Some("message_start") => usage = &event["message"]["usage"],
            Some("content_block_delta") => match event["delta"]["type"].as_str() {
                Some("text_delta") => text.push_str(event["delta"]["text"].as_str().unwrap_or_default()),
                Some("thinking_delta") => {
                    thinking_chars += event["delta"]["thinking"].as_str().map_or(0, str::len)
                }
                _ => {}
            },
            _ => {}
        }
    }
    let n = |field: &Value| field.as_u64().unwrap_or(0) as u32;
    let estimate = |chars: usize| chars.div_ceil(4) as u32;
    Reply {
        session_id: events.iter().find_map(|e| e["session_id"].as_str()).map(String::from),
        input_tokens: n(&usage["input_tokens"]),
        cache_read_tokens: n(&usage["cache_read_input_tokens"]),
        cache_write_tokens: n(&usage["cache_creation_input_tokens"]),
        output_tokens: estimate(text.len() + thinking_chars),
        reasoning_tokens: (thinking_chars > 0).then(|| estimate(thinking_chars)),
        text,
        estimated: true,
    }
}

fn parse_result(v: &Value) -> anyhow::Result<Reply> {
    if v["is_error"].as_bool() == Some(true) || v["subtype"].as_str().is_some_and(|s| s != "success") {
        let status = v["api_error_status"].as_u64().map(|s| format!(" (status {s})")).unwrap_or_default();
        return Err(super::vendor_error(format!(
            "claude reported an error{status}: {}",
            v["result"].as_str().unwrap_or("no detail")
        )));
    }
    let u = &v["usage"];
    let n = |field: &Value| field.as_u64().unwrap_or(0) as u32;
    Ok(Reply {
        session_id: v["session_id"].as_str().map(String::from),
        text: v["result"].as_str().unwrap_or_default().to_string(),
        input_tokens: n(&u["input_tokens"]),
        output_tokens: n(&u["output_tokens"]),
        cache_read_tokens: n(&u["cache_read_input_tokens"]),
        cache_write_tokens: n(&u["cache_creation_input_tokens"]),
        reasoning_tokens: u["output_tokens_details"]["thinking_tokens"].as_u64().map(|t| t as u32),
        estimated: false,
    })
}
