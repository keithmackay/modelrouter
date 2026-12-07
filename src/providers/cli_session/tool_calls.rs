//! Tool calling over a text-only CLI session.
//!
//! The CLIs run with their own tools disabled, and a caller's tools run on the
//! caller's side anyway, so tool calling is emulated in text: the tool
//! definitions and a reply contract go into the system prompt, the model asks
//! for calls with `<tool_call>` blocks, and the adapter turns those back into
//! OpenAI `tool_calls`. String arguments are written raw inside the blocks, so
//! code and other long text need no JSON escaping (models escape it badly).
//!
//! Assistant tool calls and `role: tool` results in the transcript are rendered
//! as text in one canonical form, the same form the model is asked to write,
//! so a conversation that continues after a tool result still matches the
//! transcript a remembered session holds and resumes it.

use serde_json::{json, Value};

/// The system-prompt section describing `tools` and how to call them.
pub(super) fn instructions(tools: &[Value]) -> String {
    let listed: Vec<Value> = tools
        .iter()
        .map(|t| {
            let f = &t["function"];
            json!({
                "name": f["name"],
                "description": f["description"],
                "parameters": f["parameters"],
            })
        })
        .collect();
    format!(
        "# Tools\n\n\
         You can call the tools listed below. They run on the caller's side, not \
         yours, and you have no other tools: to use one, request it in your reply. \
         Its result arrives in the next message.\n\n\
         <tools>\n{}\n</tools>\n\n\
         ## How to call a tool\n\n\
         End your reply with a single call, in this form:\n\n\
         <tool_call name=\"TOOL_NAME\">\n\
         <argument name=\"ARGUMENT_NAME\">\n\
         VALUE\n\
         </argument>\n\
         </tool_call>\n\n\
         Rules:\n\
         - Write a string VALUE exactly as it is, unquoted and unescaped (code \
         goes in as plain code). Write any other VALUE as JSON (numbers, \
         booleans, arrays, objects).\n\
         - Give each argument its own <argument> element, and leave out optional \
         arguments you do not need.\n\
         - Make one call per reply, then stop writing immediately after \
         </tool_call>. You do not know the result yet, so never write or guess a \
         tool's output; plan your next call once the result has arrived.\n\
         - Write only your own next reply. Never write messages for the user or \
         for a tool, and never continue the conversation past your reply.\n\
         - You may put a short message before the blocks. Use only the tools \
         listed. To answer without a tool, reply in plain text with no \
         <tool_call> block.",
        serde_json::to_string_pretty(&listed).unwrap_or_default()
    )
}

/// What the caller's `tool_choice` asks of this reply, as a line appended to
/// the prompt. It travels with the turn rather than the system prompt, so a
/// changing `tool_choice` does not break session resumption.
pub(super) fn choice_directive(tool_choice: Option<&Value>) -> Option<String> {
    match tool_choice? {
        Value::String(s) if s == "required" => {
            Some("(Call at least one tool in this reply.)".into())
        }
        Value::String(s) if s == "none" => {
            Some("(Do not call a tool in this reply; answer in plain text.)".into())
        }
        v => v["function"]["name"]
            .as_str()
            .map(|name| format!("(Call the tool {name:?} in this reply.)")),
    }
}

/// Whether `tool_choice` forbids tool calls in this reply.
pub(super) fn forbidden(tool_choice: Option<&Value>) -> bool {
    tool_choice.and_then(Value::as_str) == Some("none")
}

/// The canonical text of an assistant turn: its text, then one `<tool_call>`
/// block per call (OpenAI shape). Used both for incoming assistant messages
/// and for the reply the adapter returns, so the two hash alike.
pub(super) fn assistant_text(content: &str, calls: &[Value]) -> anyhow::Result<String> {
    let mut out = content.trim_end().to_string();
    for call in calls {
        let f = &call["function"];
        let name = f["name"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("a tool call has no function name"))?;
        let arguments = arguments_value(&f["arguments"])?;
        let Value::Object(arguments) = arguments else {
            anyhow::bail!("tool call arguments must be a JSON object");
        };
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        match call["id"].as_str() {
            Some(id) => out.push_str(&format!("<tool_call name=\"{name}\" id=\"{id}\">\n")),
            None => out.push_str(&format!("<tool_call name=\"{name}\">\n")),
        }
        for (key, value) in &arguments {
            let value = match value {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            out.push_str(&format!("<argument name=\"{key}\">\n{value}\n</argument>\n"));
        }
        out.push_str("</tool_call>");
    }
    Ok(out)
}

/// The text of a `role: tool` message, labelled with the call it answers.
pub(super) fn result_text(name: Option<&str>, call_id: &str, content: &str) -> String {
    format!(
        "<tool_result name=\"{}\" call=\"{call_id}\">\n{content}\n</tool_result>",
        name.unwrap_or("unknown")
    )
}

/// A call's `arguments`: OpenAI sends a JSON string; an object is accepted too.
fn arguments_value(arguments: &Value) -> anyhow::Result<Value> {
    match arguments {
        Value::String(s) if s.trim().is_empty() => Ok(json!({})),
        Value::String(s) => serde_json::from_str(s)
            .map_err(|e| anyhow::anyhow!("tool call arguments are not JSON: {e}")),
        Value::Null => Ok(json!({})),
        other => Ok(other.clone()),
    }
}

/// A reply split into its text and the tool calls it asked for.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Parsed {
    pub content: String,
    /// OpenAI-shaped `tool_calls`; empty when the reply is plain text.
    pub calls: Vec<Value>,
}

/// Read a model reply for its first usable request for tools in `tools`:
/// `<tool_call>` blocks (or `<invoke>`/`<parameter>`, the names some models
/// fall back to), a `{"tool_calls": [...]}` object, or a JSON array of calls
/// opened by a tag such as `<function_calls>`. Text before the request is the
/// reply's content. Text after it is dropped: the model cannot know a tool's
/// result yet, so anything it wrote there (results, further calls built on
/// them, turns for the user) is invented. An unusable request (an empty
/// example, an unknown tool, malformed arguments) is skipped; a reply with no
/// usable request is returned as plain text, so the caller sees what the model
/// said.
pub(super) fn parse_reply(text: &str, tools: &[Value]) -> Parsed {
    let mut candidates: Vec<(usize, Vec<Value>)> = Vec::new();

    for (at, _) in text.match_indices("\"tool_calls\"") {
        let Some(start) = text[..at].rfind('{') else { continue };
        if !text[start + 1..at].trim().is_empty() {
            continue;
        }
        if let Some(object) = first_json(&text[start..]) {
            if let Some(calls) = object["tool_calls"].as_array() {
                candidates.push((start, calls.clone()));
            }
        }
    }
    for (start, _) in text.match_indices('<') {
        if let Some(calls) = tag_calls(&text[start..], tools) {
            candidates.push((start, calls));
            continue;
        }
        let Some(tag_len) = opening_tag_len(&text[start..]) else { continue };
        let inner = text[start + tag_len..].trim_start();
        match first_json(inner) {
            Some(Value::Array(calls)) => candidates.push((start, calls)),
            Some(object) if object["tool_calls"].is_array() => {
                candidates.push((start, object["tool_calls"].as_array().cloned().unwrap_or_default()))
            }
            _ => {}
        }
    }

    let names: Vec<&str> = tools.iter().filter_map(|t| t["function"]["name"].as_str()).collect();
    candidates.sort_by_key(|(start, _)| *start);
    candidates
        .into_iter()
        .find_map(|(start, requested)| {
            build_calls(&requested, &names).map(|calls| Parsed {
                content: strip_opener(&text[..start]).trim().to_string(),
                calls,
            })
        })
        .unwrap_or_else(|| Parsed { content: text.to_string(), calls: Vec::new() })
}

/// The calls in the run of `<tool_call>` (or `<invoke>`) blocks `text` starts
/// with, as `{name, arguments}` objects, or `None` when it starts with none.
fn tag_calls(text: &str, tools: &[Value]) -> Option<Vec<Value>> {
    let mut calls = Vec::new();
    let mut rest = text;
    while let Some((call, after)) = tag_call(rest, tools) {
        calls.push(call);
        rest = after.trim_start();
    }
    (!calls.is_empty()).then_some(calls)
}

/// One `<tool_call name="…">…</tool_call>` block at the start of `text`, and
/// the text after it.
fn tag_call<'a>(text: &'a str, tools: &[Value]) -> Option<(Value, &'a str)> {
    let (tag, open_end) = ["tool_call", "invoke"].into_iter().find_map(|tag| {
        let after = text.strip_prefix('<')?.strip_prefix(tag)?;
        after.starts_with([' ', '>']).then(|| (tag, text.find('>')))
    })?;
    let open_end = open_end?;
    let name = attribute(&text[..open_end], "name")?;
    let close = format!("</{tag}>");
    let body_end = text.find(&close)?;
    let body = &text[open_end + 1..body_end];

    let schema = tools
        .iter()
        .find(|t| t["function"]["name"] == name)
        .map(|t| &t["function"]["parameters"]["properties"]);
    let mut arguments = serde_json::Map::new();
    let mut body_rest = body;
    while let Some(start) = body_rest.find('<') {
        let element = &body_rest[start..];
        let Some(arg_tag) = ["argument", "parameter"]
            .into_iter()
            .find(|t| element[1..].starts_with(t) && element[1 + t.len()..].starts_with([' ', '>']))
        else {
            body_rest = &body_rest[start + 1..];
            continue;
        };
        let open_end = element.find('>')?;
        let key = attribute(&element[..open_end], "name")?;
        let close = format!("</{arg_tag}>");
        let value_end = element.find(&close)?;
        let raw = &element[open_end + 1..value_end];
        let raw = raw.strip_prefix('\n').unwrap_or(raw);
        let raw = raw.strip_suffix('\n').unwrap_or(raw);
        let declared_string = schema
            .map(|props| &props[key]["type"])
            .is_some_and(|t| t == "string" || t.as_array().is_some_and(|ts| ts.iter().any(|t| t == "string")));
        let value = if declared_string {
            Value::String(raw.to_string())
        } else {
            serde_json::from_str(raw.trim()).unwrap_or_else(|_| Value::String(raw.to_string()))
        };
        arguments.insert(key.to_string(), value);
        body_rest = &element[value_end + close.len()..];
    }
    Some((json!({"name": name, "arguments": arguments}), &text[body_end + close.len()..]))
}

/// The value of `key="…"` in an opening tag.
fn attribute<'a>(tag: &'a str, key: &str) -> Option<&'a str> {
    let pattern = format!(" {key}=\"");
    let start = tag.find(&pattern)? + pattern.len();
    let len = tag[start..].find('"')?;
    Some(&tag[start..start + len])
}

/// The length of the `<tag>` (letters, digits, `_`, `-`) `text` starts with.
fn opening_tag_len(text: &str) -> Option<usize> {
    let end = text.find('>')?;
    let name = &text[1..end];
    (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .then_some(end + 1)
}

/// The JSON value at the start of `text`, if one parses there.
fn first_json(text: &str) -> Option<Value> {
    serde_json::Deserializer::from_str(text).into_iter::<Value>().next()?.ok()
}

/// OpenAI `tool_calls` from the model's requested calls, or `None` when any is unusable.
fn build_calls(requested: &[Value], names: &[&str]) -> Option<Vec<Value>> {
    if requested.is_empty() {
        return None;
    }
    requested
        .iter()
        .map(|call| {
            let name = call["name"].as_str().filter(|n| names.contains(n))?;
            let arguments = arguments_value(&call["arguments"]).ok().filter(Value::is_object)?;
            Some(json!({
                "id": format!("call_{}", uuid::Uuid::new_v4().simple()),
                "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()},
            }))
        })
        .collect()
}

/// Drop what opened the call request at the end of the text before it: a
/// code fence (```` ``` ```` or ```` ```json ````) or an XML-style tag such as
/// `<function_calls>`.
fn strip_opener(text: &str) -> &str {
    let trimmed = text.trim_end();
    if let Some(i) = trimmed.rfind('<') {
        if opening_tag_len(&trimmed[i..]) == Some(trimmed.len() - i) {
            return &trimmed[..i];
        }
    }
    match trimmed.rfind("```") {
        Some(i) if trimmed[i + 3..].chars().all(|c| c.is_ascii_alphanumeric()) => &trimmed[..i],
        _ => text,
    }
}
