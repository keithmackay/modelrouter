use super::*;
use serde_json::json;

fn msgs(v: Value) -> Vec<Value> {
    v.as_array().unwrap().clone()
}

// ── Transcript ────────────────────────────────────────────────────────────────

#[test]
fn transcript_splits_system_and_reads_text_parts() {
    let t = Transcript::from_chat_messages(&msgs(json!([
        {"role": "system", "content": "be brief"},
        {"role": "developer", "content": [{"type": "text", "text": "and kind"}]},
        {"role": "user", "content": [{"type": "text", "text": "a"}, {"type": "input_text", "text": "b"}]},
    ])))
    .unwrap();
    assert_eq!(t.system.as_deref(), Some("be brief\n\nand kind"));
    assert_eq!(t.turns, vec![Turn { role: "user".into(), text: "a\nb".into() }]);
}

#[test]
fn transcript_refuses_what_a_session_cannot_carry() {
    let cases = [
        json!([{"role": "user", "content": [{"type": "image_url", "image_url": {"url": "x"}}]}]),
        json!([{"role": "user", "content": "q"}, {"role": "assistant", "content": null, "tool_calls": [{}]}, {"role": "tool", "content": "r"}]),
        json!([{"role": "user", "content": "q"}, {"role": "assistant", "content": null, "tool_calls": [
            {"id": "c", "type": "function", "function": {"name": "f", "arguments": "{not json"}}]}, {"role": "tool", "content": "r"}]),
        json!([{"role": "user", "content": "q"}, {"role": "assistant", "content": "a"}]),
        json!([{"role": "narrator", "content": "q"}]),
        json!([{"role": "user", "content": 7}]),
        json!([]),
    ];
    for case in cases {
        assert!(Transcript::from_chat_messages(&msgs(case.clone())).is_err(), "{case}");
    }
}

#[test]
fn render_sends_one_turn_bare_and_a_history_labelled() {
    let one = [Turn { role: "user".into(), text: "hi".into() }];
    assert_eq!(render(&one), "hi");
    let many = [
        Turn { role: "user".into(), text: "q1".into() },
        Turn { role: "assistant".into(), text: "a1".into() },
        Turn { role: "user".into(), text: "q2".into() },
    ];
    let text = render(&many);
    assert!(
        text.ends_with("<conversation>\n<user>\nq1\n</user>\n<assistant>\na1\n</assistant>\n<user>\nq2\n</user>\n</conversation>"),
        "{text}"
    );
    assert_eq!(render_new(&many[2..]), "q2");
}

#[test]
fn resumable_prefix_ends_at_the_last_assistant_turn() {
    let t = Transcript::from_chat_messages(&msgs(json!([
        {"role": "user", "content": "q1"},
        {"role": "assistant", "content": "a1"},
        {"role": "user", "content": "q2"},
        {"role": "user", "content": "q3"},
    ])))
    .unwrap();
    assert_eq!(t.resumable_prefix(), Some(2));
    let first = Transcript::from_chat_messages(&msgs(json!([{"role": "user", "content": "q"}]))).unwrap();
    assert_eq!(first.resumable_prefix(), None);
}

#[test]
fn prefix_hash_covers_the_system_prompt_and_ignores_extra_fields() {
    let a = Transcript::from_chat_messages(&msgs(json!([
        {"role": "user", "content": "q"}, {"role": "assistant", "content": "a"}, {"role": "user", "content": "n"},
    ])))
    .unwrap();
    let b = Transcript::from_chat_messages(&msgs(json!([
        {"role": "user", "content": [{"type": "text", "text": "q"}]},
        {"role": "assistant", "content": "a", "refusal": null},
        {"role": "user", "content": "different"},
    ])))
    .unwrap();
    assert_eq!(a.prefix_hash(2), b.prefix_hash(2));
    let mut c = a.clone();
    c.system = Some("s".into());
    assert_ne!(a.prefix_hash(2), c.prefix_hash(2));
}

// ── Store and routing ─────────────────────────────────────────────────────────

fn key(transcript: &str) -> SessionKey {
    SessionKey {
        scope: SessionScope { user_id: 1, project: None },
        tool: Tool::Claude,
        model: "m".into(),
        transcript: transcript.into(),
    }
}

#[test]
fn a_claimed_session_is_gone_and_an_idle_one_expires() {
    let store = SessionStore::default();
    let held = |id: &str| Held { id: id.into(), unsaved_reply: None };
    store.remember(vec![key("t"), key("t2")], held("s1"));
    assert_eq!(store.len(), 1, "one session under two keys");
    assert_eq!(store.claim(&key("t"), Duration::from_secs(60)), Some(held("s1")));
    assert_eq!(store.claim(&key("t"), Duration::from_secs(60)), None);
    assert_eq!(store.claim(&key("t2"), Duration::from_secs(60)), None, "claimed under every key");

    store.remember(vec![key("u")], held("s2"));
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(store.claim(&key("u"), Duration::from_millis(1)), None);
    assert!(store.is_empty());
}

#[test]
fn subscription_provider_follows_the_config() {
    let mut cfg = SubscriptionConfig::default();
    assert_eq!(subscription_provider(&cfg, "anthropic"), None);
    cfg.enabled = true;
    assert_eq!(subscription_provider(&cfg, "anthropic"), Some("claude-cli"));
    assert_eq!(subscription_provider(&cfg, "openai"), Some("codex-cli"));
    assert_eq!(subscription_provider(&cfg, "gemini"), Some("gemini-cli"));
    assert_eq!(subscription_provider(&cfg, "vertex"), None);
    cfg.providers = vec!["openai".into()];
    assert_eq!(subscription_provider(&cfg, "anthropic"), None);
    for tool in Tool::ALL {
        assert_eq!(Tool::from_provider_name(tool.provider_name()), Some(tool));
    }
    assert_eq!(Tool::from_provider_name("anthropic"), None);
}

#[test]
fn sanitized_project_directories_stay_distinct() {
    assert_ne!(sanitize("a/b"), sanitize("a_b"));
    assert!(sanitize("../etc").chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
}

// ── Per-CLI arguments and parsing ─────────────────────────────────────────────

fn inv(resume: Option<&str>, system: Option<&str>) -> Invocation {
    Invocation {
        model: "m1".into(),
        resume: resume.map(String::from),
        system: system.map(String::from),
        prompt: "hello".into(),
        stream: false,
    }
}

#[test]
fn claude_args_disable_tools_and_resume_by_id() {
    let fresh = claude::args(&inv(None, None));
    assert!(fresh.windows(2).any(|w| w == ["--model", "m1"]));
    assert!(fresh.windows(2).any(|w| w == ["--tools", ""]));
    assert!(fresh.windows(2).any(|w| w[0] == "--system-prompt" && w[1] == claude::DEFAULT_SYSTEM_PROMPT));
    assert!(!fresh.contains(&"--resume".to_string()));
    let resumed = claude::args(&inv(Some("abc"), Some("sys")));
    assert!(resumed.windows(2).any(|w| w == ["--resume", "abc"]));
    assert!(resumed.windows(2).any(|w| w == ["--system-prompt", "sys"]));
    assert_eq!(claude::stdin(&inv(None, Some("sys"))), "hello");
}

#[test]
fn claude_parse_reads_usage_and_errors() {
    let ok = r#"{"type":"result","subtype":"success","is_error":false,"result":"OK","session_id":"s-1",
        "usage":{"input_tokens":10,"output_tokens":42,"cache_read_input_tokens":3,"cache_creation_input_tokens":6730,
        "output_tokens_details":{"thinking_tokens":35}}}"#;
    let r = claude::parse(ok, false).unwrap();
    assert_eq!(r.text, "OK");
    assert_eq!(r.session_id.as_deref(), Some("s-1"));
    assert_eq!((r.input_tokens, r.output_tokens, r.cache_read_tokens, r.cache_write_tokens), (10, 42, 3, 6730));
    assert_eq!(r.reasoning_tokens, Some(35));

    let err = claude::parse(r#"{"is_error":true,"subtype":"success","result":"Credit balance too low","api_error_status":402}"#, false)
        .unwrap_err();
    assert!(err.to_string().contains("Credit balance too low") && err.to_string().contains("402"), "{err}");
    assert!(claude::parse(r#"{"subtype":"error_max_turns","is_error":false}"#, false).is_err());
    assert!(claude::parse("not json", false).is_err());
}

#[test]
fn codex_args_and_system_prompt_placement() {
    let fresh = codex::args(&inv(None, None));
    assert_eq!(fresh.first().map(String::as_str), Some("exec"));
    assert!(fresh.windows(2).any(|w| w == ["--sandbox", "read-only"]));
    assert_eq!(fresh.last().map(String::as_str), Some("-"));
    let resumed = codex::args(&inv(Some("t-1"), None));
    assert_eq!(&resumed[..2], ["exec", "resume"]);
    assert!(resumed.windows(2).any(|w| w == ["t-1", "-"]));

    assert_eq!(codex::stdin(&inv(None, Some("sys"))), "<system>\nsys\n</system>\n\nhello");
    assert_eq!(codex::stdin(&inv(Some("t-1"), Some("sys"))), "hello");
    assert_eq!(codex::stdin(&inv(None, None)), "hello");
}

#[test]
fn codex_parse_reads_the_event_stream() {
    let ok = "{\"type\":\"thread.started\",\"thread_id\":\"t-9\"}\n\
              {\"type\":\"turn.started\"}\n\
              noise that is not json\n\
              {\"type\":\"item.completed\",\"item\":{\"type\":\"reasoning\",\"text\":\"thinking\"}}\n\
              {\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"PLUM\"}}\n\
              {\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":27229,\"cached_input_tokens\":20224,\
              \"cache_write_input_tokens\":5,\"output_tokens\":11,\"reasoning_output_tokens\":2}}\n";
    let r = codex::parse(ok).unwrap();
    assert_eq!(r.session_id.as_deref(), Some("t-9"));
    assert_eq!(r.text, "PLUM");
    assert_eq!((r.input_tokens, r.cache_read_tokens, r.cache_write_tokens), (7005, 20224, 5));
    assert_eq!((r.output_tokens, r.reasoning_tokens), (11, Some(2)));

    let failed = "{\"type\":\"turn.failed\",\"error\":{\"message\":\"model not supported\"}}";
    assert!(codex::parse(failed).unwrap_err().to_string().contains("model not supported"));
    // An upstream API error relayed as JSON in the message string.
    let relayed = r#"{"type":"turn.failed","error":{"message":"{\"type\":\"error\",\"status\":400,\"error\":{\"message\":\"The 'x' model is not supported\"}}"}}"#;
    let err = codex::parse(relayed).unwrap_err();
    assert!(err.is::<VendorError>());
    assert_eq!(err.to_string(), "codex reported an error: The 'x' model is not supported");
    assert!(codex::parse("{\"type\":\"error\",\"message\":\"boom\"}").is_err());
    assert!(codex::parse("{\"type\":\"thread.started\",\"thread_id\":\"t\"}").is_err());
}

#[test]
fn gemini_args_and_parse() {
    let fresh = gemini::args(&inv(None, None));
    assert!(fresh.windows(2).any(|w| w == ["--output-format", "json"]));
    assert!(fresh.windows(2).any(|w| w == ["-m", "m1"]));
    assert!(gemini::args(&inv(Some("g-1"), None)).windows(2).any(|w| w == ["--resume", "g-1"]));
    assert!(gemini::stdin(&inv(None, Some("sys"))).starts_with("<system>"));

    let ok = r#"{"session_id":"g-2","response":"hi","stats":{"models":{
        "gemini-2.5-pro":{"tokens":{"prompt":100,"candidates":20,"cached":40,"thoughts":7,"total":127}},
        "gemini-2.5-flash":{"tokens":{"prompt":10,"candidates":2,"cached":0,"total":12}}}}}"#;
    let r = gemini::parse(ok).unwrap();
    assert_eq!(r.session_id.as_deref(), Some("g-2"));
    assert_eq!(r.text, "hi");
    assert_eq!((r.input_tokens, r.cache_read_tokens, r.output_tokens), (70, 40, 22));
    assert_eq!(r.reasoning_tokens, Some(7));

    assert!(gemini::parse(r#"{"error":{"type":"auth","message":"login required"}}"#)
        .unwrap_err()
        .to_string()
        .contains("login required"));
    assert!(gemini::parse("nope").is_err());
}

// ── The adapter against a fake CLI ────────────────────────────────────────────

/// A stand-in `claude`: logs its arguments, answers `echo:<prompt>` and
/// keeps the session id it was asked to resume (else mints a new one).
#[cfg(unix)]
fn fake_claude(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("fake-claude");
    std::fs::write(
        &script,
        r#"#!/bin/sh
log="$(dirname "$0")/calls.log"
session="new-$$"
prev=""
for a in "$@"; do
  if [ "$prev" = "--resume" ]; then session="$a"; fi
  prev="$a"
done
prompt="$(cat)"
echo "$session|$PWD|${ANTHROPIC_API_KEY:-unset}|$*" >> "$log"
printf '{"type":"result","subtype":"success","is_error":false,"result":"echo:%s","session_id":"%s","usage":{"input_tokens":5,"output_tokens":2,"cache_read_input_tokens":1,"cache_creation_input_tokens":0}}' "$(echo "$prompt" | tr '\n' ' ')" "$session"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[cfg(unix)]
fn adapter_with(script: &Path, work: &Path) -> CliSessionAdapter {
    let mut cfg = SubscriptionConfig { enabled: true, ..Default::default() };
    cfg.claude.command = script.display().to_string();
    cfg.work_dir = work.display().to_string();
    CliSessionAdapter::new(Tool::Claude, &cfg)
}

#[cfg(unix)]
fn request(messages: Value, user_id: i64, project: Option<&str>) -> NormalizedRequest {
    NormalizedRequest {
        model: "claude-x".into(),
        messages: msgs(messages),
        session_scope: Some(SessionScope { user_id, project: project.map(String::from) }),
        ..Default::default()
    }
}

#[cfg(unix)]
fn calls(dir: &Path) -> Vec<Vec<String>> {
    std::fs::read_to_string(dir.join("calls.log"))
        .unwrap_or_default()
        .lines()
        .map(|l| l.splitn(4, '|').map(String::from).collect())
        .collect()
}

#[cfg(unix)]
#[tokio::test]
async fn a_continued_conversation_resumes_its_session_with_only_the_new_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let adapter = adapter_with(&fake_claude(tmp.path()), &tmp.path().join("work"));

    let first = adapter
        .complete(&request(json!([{"role": "user", "content": "q1"}]), 1, Some("proj")))
        .await
        .unwrap();
    assert_eq!(first.content, "echo:q1 ");
    // The whole prompt: 5 uncached + 1 cached.
    assert_eq!((first.prompt_tokens, first.completion_tokens, first.cache_read_tokens), (6, 2, 1));
    assert!(!first.tokens_estimated, "a finished call reports its own usage");

    let second = adapter
        .complete(&request(
            json!([
                {"role": "user", "content": "q1"},
                {"role": "assistant", "content": first.content},
                {"role": "user", "content": "q2"},
            ]),
            1,
            Some("proj"),
        ))
        .await
        .unwrap();
    assert_eq!(second.content, "echo:q2 ", "only the new turn is sent");

    let log = calls(tmp.path());
    assert_eq!(log.len(), 2);
    assert!(log[0][3].split(' ').all(|a| a != "--resume"));
    assert!(log[1][3].contains(&format!("--resume {}", log[0][0])), "{:?}", log[1]);
    assert_eq!(log[0][1], log[1][1], "same working directory");
    assert!(log[0][1].contains("claude-cli/user-1/proj-"));
    assert_eq!(log[0][2], "unset", "the API key is withheld");
}

#[cfg(unix)]
#[tokio::test]
async fn a_history_the_adapter_does_not_hold_starts_a_new_session() {
    let tmp = tempfile::tempdir().unwrap();
    let adapter = adapter_with(&fake_claude(tmp.path()), &tmp.path().join("work"));
    let first = adapter
        .complete(&request(json!([{"role": "user", "content": "q1"}]), 1, None))
        .await
        .unwrap();
    let continued = |user_id: i64, assistant: &str| {
        request(
            json!([
                {"role": "user", "content": "q1"},
                {"role": "assistant", "content": assistant},
                {"role": "user", "content": "q2"},
            ]),
            user_id,
            None,
        )
    };

    // Another user with the same history, and an edited history, both start
    // fresh and replay the transcript.
    let other = adapter.complete(&continued(2, &first.content)).await.unwrap();
    assert!(other.content.contains("<user> q1 </user>"), "{}", other.content);
    adapter.complete(&continued(1, "an edited answer")).await.unwrap();

    // The real continuation resumes — once. Its session is then claimed and
    // re-filed under the longer transcript, so a replay of the same request
    // starts over.
    adapter.complete(&continued(1, &first.content)).await.unwrap();
    adapter.complete(&continued(1, &first.content)).await.unwrap();

    let resumed: Vec<bool> = calls(tmp.path()).iter().map(|c| c[3].contains("--resume")).collect();
    assert_eq!(resumed, vec![false, false, false, true, false]);
}

#[cfg(unix)]
#[tokio::test]
async fn a_failing_cli_is_an_error_naming_it() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("broken");
    std::fs::write(&script, "#!/bin/sh\ncat >/dev/null\necho 'not logged in' >&2\nexit 3\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let adapter = adapter_with(&script, &tmp.path().join("work"));
    let err = adapter
        .complete(&request(json!([{"role": "user", "content": "q"}]), 1, None))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not logged in") && err.contains("exit"), "{err}");
    assert!(adapter.sessions().is_empty());

    // A CLI that exits non-zero but reports the reason in its output: the
    // reason is what the caller sees.
    let reporting = tmp.path().join("reporting");
    std::fs::write(
        &reporting,
        "#!/bin/sh\ncat >/dev/null\necho '{\"is_error\":true,\"result\":\"Not logged in\"}'\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&reporting, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = adapter_with(&reporting, &tmp.path().join("work"))
        .complete(&request(json!([{"role": "user", "content": "q"}]), 1, None))
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(err, "claude reported an error: Not logged in");

    let missing = adapter_with(&tmp.path().join("no-such-cli"), &tmp.path().join("work"));
    let err = missing
        .complete(&request(json!([{"role": "user", "content": "q"}]), 1, None))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("could not start"), "{err}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_slow_cli_times_out() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("slow");
    std::fs::write(&script, "#!/bin/sh\nsleep 5\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut adapter = adapter_with(&script, &tmp.path().join("work"));
    adapter.timeout = Duration::from_millis(200);
    let err = adapter
        .complete(&request(json!([{"role": "user", "content": "q"}]), 1, None))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("did not answer"), "{err}");
}

#[cfg(unix)]
#[tokio::test]
async fn stream_replays_the_answer_with_usage() {
    let tmp = tempfile::tempdir().unwrap();
    let adapter = adapter_with(&fake_claude(tmp.path()), &tmp.path().join("work"));
    let mut stream = adapter
        .stream(&request(json!([{"role": "user", "content": "q"}]), 1, None))
        .await
        .unwrap();
    use futures::StreamExt;
    let mut sse = String::new();
    while let Some(chunk) = stream.next().await {
        sse.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
    }
    assert!(sse.contains("\"content\":\"echo:q \""));
    // The whole prompt (5 uncached + 1 cached), with the cached share named.
    assert!(sse.contains("\"prompt_tokens\":6") && sse.contains("\"cached_tokens\":1"), "{sse}");
    assert!(sse.trim_end().ends_with("data: [DONE]"));
    assert_eq!(adapter.effective_settings(&request(json!([]), 1, None)).temperature, None);
}

// ── Tool calls ────────────────────────────────────────────────────────────────

fn tool(name: &str) -> Value {
    json!({"type": "function", "function": {
        "name": name, "description": format!("the {name} tool"),
        "parameters": {"type": "object", "properties": {"code": {"type": "string"}}},
    }})
}

#[test]
fn instructions_list_the_tools_and_the_reply_contract() {
    let text = tool_calls::instructions(&[tool("run"), tool("look")]);
    assert!(text.contains("\"name\": \"run\"") && text.contains("the look tool"), "{text}");
    assert!(text.contains("<tool_call name=\"TOOL_NAME\">"), "{text}");
}

#[test]
fn tool_choice_becomes_a_directive_on_the_turn() {
    use tool_calls::{choice_directive, forbidden};
    assert_eq!(choice_directive(None), None);
    assert_eq!(choice_directive(Some(&json!("auto"))), None);
    assert!(choice_directive(Some(&json!("required"))).unwrap().contains("at least one tool"));
    assert!(choice_directive(Some(&json!("none"))).unwrap().contains("Do not call"));
    let named = json!({"type": "function", "function": {"name": "run"}});
    assert!(choice_directive(Some(&named)).unwrap().contains("\"run\""));
    assert!(forbidden(Some(&json!("none"))));
    assert!(!forbidden(Some(&named)) && !forbidden(None));
}

#[test]
fn parse_reply_reads_a_trailing_tool_calls_object() {
    let tools = [tool("run"), tool("look")];
    let p = tool_calls::parse_reply(
        "Let me check.\n{\"tool_calls\": [{\"name\": \"run\", \"arguments\": {\"code\": \"1+1\"}}, {\"name\": \"look\"}]}",
        &tools,
    );
    assert_eq!(p.content, "Let me check.");
    assert_eq!(p.calls.len(), 2);
    assert_eq!(p.calls[0]["type"], "function");
    assert_eq!(p.calls[0]["function"]["name"], "run");
    assert_eq!(p.calls[0]["function"]["arguments"], "{\"code\":\"1+1\"}");
    assert_eq!(p.calls[1]["function"]["arguments"], "{}");
    assert!(p.calls[0]["id"].as_str().unwrap().starts_with("call_"));
    assert_ne!(p.calls[0]["id"], p.calls[1]["id"]);

    // Fenced, and with arguments sent as a JSON string.
    let fenced = tool_calls::parse_reply(
        "```json\n{\"tool_calls\": [{\"name\": \"run\", \"arguments\": \"{\\\"code\\\": \\\"x\\\"}\"}]}\n```",
        &tools,
    );
    assert_eq!(fenced.content, "");
    assert_eq!(fenced.calls[0]["function"]["arguments"], "{\"code\":\"x\"}");
}

#[test]
fn parse_reply_keeps_text_that_is_not_a_usable_call() {
    let tools = [tool("run")];
    for text in [
        "just an answer",
        "{\"tool_calls\": [{\"name\": \"delete_everything\", \"arguments\": {}}]}",
        "{\"tool_calls\": [{\"name\": \"run\", \"arguments\": \"{broken\"}]}",
        "{\"tool_calls\": [{\"name\": \"run\", \"arguments\": [1]}]}",
        "{\"tool_calls\": []}",
        "an unclosed {\"tool_calls\": [",
        "a mention of \"tool_calls\" with no object",
    ] {
        let p = tool_calls::parse_reply(text, &tools);
        assert!(p.calls.is_empty(), "{text}");
        assert_eq!(p.content, text);
    }
    // Text after a call can only be a guessed result: it is dropped.
    let p = tool_calls::parse_reply(
        "Running.\n{\"tool_calls\": [{\"name\": \"run\"}]}\n\nThe result is 2.",
        &tools,
    );
    assert_eq!((p.content.as_str(), p.calls.len()), ("Running.", 1));
    // The `<function_calls>` form some models fall back to, with an array or an object.
    for wrapped in [
        "On it.\n<function_calls>\n[{\"name\": \"run\", \"arguments\": {\"code\": \"x\"}}]\n</function_calls>\n\nIt is 2.",
        "On it.\n<function_calls>\n{\"tool_calls\": [{\"name\": \"run\", \"arguments\": {\"code\": \"x\"}}]}\n</function_calls>",
        "On it.\n<tool_calls>\n[{\"name\": \"run\", \"arguments\": {\"code\": \"x\"}}]\n</tool_calls>",
    ] {
        let p = tool_calls::parse_reply(wrapped, &tools);
        assert_eq!(p.content, "On it.", "{wrapped}");
        assert_eq!(p.calls[0]["function"]["arguments"], "{\"code\":\"x\"}");
    }
    for unusable in ["<function_calls>not json</function_calls>", "<a b>[{\"name\": \"run\"}]", "<>[1]"] {
        assert!(tool_calls::parse_reply(unusable, &tools).calls.is_empty(), "{unusable}");
    }
    // A model that runs on past its turn: only the first call is real; the
    // invented result and the call built on it are dropped.
    let p = tool_calls::parse_reply(
        "{\"tool_calls\": [{\"name\": \"run\", \"arguments\": {\"code\": \"a = 1\"}}]}\n\nTool: Result of tool call (run):\nok\n\n\
         {\"tool_calls\": [{\"name\": \"run\", \"arguments\": {\"code\": \"print(a)\"}}]}",
        &tools,
    );
    assert_eq!(p.calls.len(), 1);
    assert_eq!(p.calls[0]["function"]["arguments"], "{\"code\":\"a = 1\"}");
    // An empty example earlier in the reply does not hide the real call.
    let p = tool_calls::parse_reply(
        "e.g. {\"tool_calls\": []} — now: {\"tool_calls\": [{\"name\": \"run\", \"arguments\": {}}]}",
        &tools,
    );
    assert_eq!(p.calls.len(), 1);
}

#[test]
fn a_parsed_reply_renders_like_the_message_the_caller_sends_back() {
    let tools = [tool("run")];
    let p = tool_calls::parse_reply(
        "Checking.\n{\"tool_calls\": [{\"name\": \"run\", \"arguments\": {\"code\": \"x\", \"a\": 1}}]}",
        &tools,
    );
    let held = tool_calls::assistant_text(&p.content, &p.calls).unwrap();
    // The caller echoes the call back, arguments as its own JSON string.
    let mut echoed = p.calls[0].clone();
    echoed["function"]["arguments"] = json!("{ \"a\": 1, \"code\": \"x\" }");
    let t = Transcript::from_chat_messages(&msgs(json!([
        {"role": "user", "content": "q"},
        {"role": "assistant", "content": p.content, "tool_calls": [echoed]},
        {"role": "tool", "tool_call_id": p.calls[0]["id"], "content": "42"},
    ])))
    .unwrap();
    assert_eq!(t.turns[1].text, held);
    let id = p.calls[0]["id"].as_str().unwrap();
    assert_eq!(
        held,
        format!("Checking.\n\n<tool_call name=\"run\" id=\"{id}\">\n<argument name=\"a\">\n1\n</argument>\n<argument name=\"code\">\nx\n</argument>\n</tool_call>")
    );
    assert_eq!(t.turns[2].role, "tool");
    assert_eq!(t.turns[2].text, format!("<tool_result name=\"run\" call=\"{id}\">\n42\n</tool_result>"));
    assert_eq!(t.resumable_prefix(), Some(2));
    assert!(render(&t.turns).contains("</assistant>\n<tool_result name=\"run\""));
    // A plain answer renders as itself.
    assert_eq!(tool_calls::assistant_text("hi", &[]).unwrap(), "hi");
}

/// A stand-in `claude` that logs each prompt and answers with `reply.txt`.
#[cfg(unix)]
fn scripted_claude(dir: &Path, reply: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let result = json!({
        "type": "result", "subtype": "success", "is_error": false, "result": reply,
        "session_id": "SESSION",
        "usage": {"input_tokens": 5, "output_tokens": 2, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0},
    });
    std::fs::write(dir.join("reply.json"), result.to_string()).unwrap();
    let script = dir.join("scripted-claude");
    std::fs::write(
        &script,
        r#"#!/bin/sh
here="$(dirname "$0")"
session="new-$$"
prev=""
for a in "$@"; do
  if [ "$prev" = "--resume" ]; then session="$a"; fi
  prev="$a"
done
n=$(ls "$here" | grep -c '^prompt-')
{ echo "ARGS $*"; cat; } > "$here/prompt-$n"
sed "s/SESSION/$session/" "$here/reply.json"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[cfg(unix)]
fn prompt(dir: &Path, n: usize) -> String {
    std::fs::read_to_string(dir.join(format!("prompt-{n}"))).unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn a_tool_call_round_trip_resumes_with_only_the_tool_result() {
    let tmp = tempfile::tempdir().unwrap();
    let call = "{\"tool_calls\": [{\"name\": \"run\", \"arguments\": {\"code\": \"1+1\"}}]}";
    let adapter = adapter_with(&scripted_claude(tmp.path(), call), &tmp.path().join("work"));
    assert!(adapter.supports_tools("any-model"));

    let mut first = request(json!([{"role": "system", "content": "be exact"}, {"role": "user", "content": "add"}]), 1, None);
    first.tools = Some(vec![tool("run")]);
    first.tool_choice = Some(json!("required"));
    let answer = adapter.complete(&first).await.unwrap();
    assert_eq!(answer.finish_reason, "tool_calls");
    assert_eq!(answer.content, "");
    let calls = answer.tool_calls.clone().unwrap();
    assert_eq!(calls[0]["function"]["name"], "run");

    let sent = prompt(tmp.path(), 0);
    assert!(sent.contains("--system-prompt be exact") && sent.contains("<tools>"), "{sent}");
    assert!(sent.trim_end().ends_with("add\n\n(Call at least one tool in this reply.)"), "{sent}");

    let mut second = request(
        json!([
            {"role": "system", "content": "be exact"},
            {"role": "user", "content": "add"},
            {"role": "assistant", "content": null, "tool_calls": calls},
            {"role": "tool", "tool_call_id": calls[0]["id"], "content": "2"},
        ]),
        1,
        None,
    );
    second.tools = Some(vec![tool("run")]);
    second.tool_choice = Some(json!("auto"));
    adapter.complete(&second).await.unwrap();

    let sent = prompt(tmp.path(), 1);
    assert!(sent.contains("--resume new-"), "the session is resumed: {sent}");
    // The system prompt spans lines of the logged arguments; the prompt follows them.
    let body = sent.split_once("--resume new-").unwrap().1.split_once('\n').unwrap().1;
    assert_eq!(
        body.trim_end(),
        format!("<tool_result name=\"run\" call=\"{}\">\n2\n</tool_result>", calls[0]["id"].as_str().unwrap())
    );
}

#[cfg(unix)]
#[tokio::test]
async fn tool_choice_none_returns_text_and_streams_carry_tool_calls() {
    let tmp = tempfile::tempdir().unwrap();
    let call = "{\"tool_calls\": [{\"name\": \"run\", \"arguments\": {}}]}";
    let adapter = adapter_with(&scripted_claude(tmp.path(), call), &tmp.path().join("work"));

    let mut req = request(json!([{"role": "user", "content": "q"}]), 1, None);
    req.tools = Some(vec![tool("run")]);
    req.tool_choice = Some(json!("none"));
    let answer = adapter.complete(&req).await.unwrap();
    assert_eq!((answer.finish_reason.as_str(), answer.tool_calls.is_none()), ("stop", true));
    assert_eq!(answer.content, call);

    req.tool_choice = None;
    let mut stream = adapter.stream(&req).await.unwrap();
    use futures::StreamExt;
    let mut sse = String::new();
    while let Some(chunk) = stream.next().await {
        sse.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
    }
    assert!(sse.contains("\"tool_calls\":[{") && sse.contains("\"finish_reason\":\"tool_calls\""), "{sse}");
}

#[test]
fn parse_reply_reads_tool_call_blocks_with_raw_string_arguments() {
    let tools = [
        tool("run"),
        json!({"type": "function", "function": {"name": "fetch", "parameters": {"type": "object", "properties": {
            "url": {"type": "string"}, "limit": {"type": "integer"}, "tags": {"type": ["array", "null"]},
        }}}}),
    ];
    let code = "def f(x):\n    return \"quoted\" + 'single' + x\nprint(f(\"a\\nb\"))";
    let reply = format!(
        "I'll run it.\n\n<tool_call name=\"run\">\n<argument name=\"code\">\n{code}\n</argument>\n</tool_call>\n\
         <tool_call name=\"fetch\" id=\"ignored\">\n<argument name=\"url\">\nhttps://x/y\n</argument>\n\
         <argument name=\"limit\">\n5\n</argument>\n<argument name=\"tags\">\n[\"a\"]\n</argument>\n</tool_call>\n\n\
         <tool_result name=\"run\">invented</tool_result>"
    );
    let p = tool_calls::parse_reply(&reply, &tools);
    assert_eq!(p.content, "I'll run it.");
    assert_eq!(p.calls.len(), 2);
    let args = |i: usize| -> Value { serde_json::from_str(p.calls[i]["function"]["arguments"].as_str().unwrap()).unwrap() };
    assert_eq!(args(0), json!({"code": code}));
    assert_eq!(args(1), json!({"url": "https://x/y", "limit": 5, "tags": ["a"]}));

    // The names some models fall back to, and an unparseable non-string value kept as text.
    let p = tool_calls::parse_reply(
        "<invoke name=\"fetch\">\n<parameter name=\"limit\">\nlots\n</parameter>\n</invoke>",
        &tools,
    );
    assert_eq!(args_of(&p.calls[0]), json!({"limit": "lots"}));

    for unusable in [
        "<tool_call name=\"nope\"><argument name=\"code\">x</argument></tool_call>",
        "<tool_call name=\"run\"><argument name=\"code\">never closed",
        "<tool_call><argument name=\"code\">x</argument></tool_call>",
        "<tool_calling name=\"run\"></tool_calling>",
    ] {
        assert!(tool_calls::parse_reply(unusable, &tools).calls.is_empty(), "{unusable}");
    }
    // A block with no arguments, and stray text between arguments.
    let p = tool_calls::parse_reply("<tool_call name=\"run\">\n</tool_call>", &tools);
    assert_eq!(args_of(&p.calls[0]), json!({}));
    let p = tool_calls::parse_reply(
        "<tool_call name=\"run\"> a < b <argument name=\"code\">x</argument></tool_call>",
        &tools,
    );
    assert_eq!(args_of(&p.calls[0]), json!({"code": "x"}));
}

fn args_of(call: &Value) -> Value {
    serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap()
}

#[test]
fn a_rendered_call_parses_back_to_the_same_arguments() {
    let tools = [tool("run")];
    let call = json!({"id": "c1", "type": "function", "function": {"name": "run",
        "arguments": "{\"code\": \"x = 1\\ny = '<b>'\"}"}});
    let text = tool_calls::assistant_text("", std::slice::from_ref(&call)).unwrap();
    let p = tool_calls::parse_reply(&text, &tools);
    assert_eq!(args_of(&p.calls[0]), args_of(&call));
    assert!(tool_calls::assistant_text("", &[json!({"function": {"name": "run", "arguments": "[1]"}})]).is_err());
    let unnamed = tool_calls::assistant_text("", &[json!({"function": {"name": "run", "arguments": "{}"}})]).unwrap();
    assert_eq!(unnamed, "<tool_call name=\"run\">\n</tool_call>");
}

#[test]
fn a_replayed_reply_is_unwrapped() {
    assert_eq!(unwrap_replayed_reply("<assistant>\nhi\n</assistant>\n<user>\nmore"), "hi");
    assert_eq!(unwrap_replayed_reply("  <assistant>only"), "only");
    assert_eq!(unwrap_replayed_reply("plain <assistant>"), "plain <assistant>");
}

#[cfg(unix)]
#[tokio::test]
async fn a_dropped_trailing_context_message_still_resumes() {
    let tmp = tempfile::tempdir().unwrap();
    let adapter = adapter_with(&fake_claude(tmp.path()), &tmp.path().join("work"));
    let first = adapter
        .complete(&request(
            json!([{"role": "user", "content": "task"}, {"role": "user", "content": "<context>1</context>"}]),
            1,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(adapter.sessions().len(), 1);
    // The next request drops the old context message and adds a new one.
    adapter
        .complete(&request(
            json!([
                {"role": "user", "content": "task"},
                {"role": "assistant", "content": first.content},
                {"role": "user", "content": "more"},
                {"role": "user", "content": "<context>2</context>"},
            ]),
            1,
            None,
        ))
        .await
        .unwrap();
    let log = calls(tmp.path());
    assert!(log[1][3].contains(&format!("--resume {}", log[0][0])), "{:?}", log[1]);
    assert_eq!(adapter.sessions().len(), 1, "the claimed session is re-filed once");
}

// ── Streaming and stopping early ──────────────────────────────────────────────

#[test]
fn claude_streams_only_when_asked() {
    let mut i = inv(None, None);
    assert!(claude::args(&i).windows(2).any(|w| w == ["--output-format", "json"]));
    i.stream = true;
    let args = claude::args(&i);
    assert!(args.windows(2).any(|w| w == ["--output-format", "stream-json"]));
    assert!(args.contains(&"--include-partial-messages".to_string()) && args.contains(&"--verbose".to_string()));
    assert_eq!(args[0], "-p");
}

fn delta(kind: &str, field: &str, text: &str) -> String {
    json!({"type": "stream_event", "session_id": "s-9",
        "event": {"type": "content_block_delta", "delta": {"type": kind, field: text}}})
    .to_string()
}

#[test]
fn claude_reads_text_deltas_and_streams() {
    assert_eq!(claude::text_delta(&delta("text_delta", "text", "ab")).as_deref(), Some("ab"));
    assert_eq!(claude::text_delta(&delta("thinking_delta", "thinking", "hm")), None);
    assert_eq!(claude::text_delta("not json"), None);

    // A finished stream: the result event decides.
    let result = r#"{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"s-9","usage":{"input_tokens":4,"output_tokens":2}}"#;
    let finished = format!("{{\"type\":\"system\",\"session_id\":\"s-9\"}}\n{}\n{result}\n", delta("text_delta", "text", "done"));
    let r = claude::parse(&finished, false).unwrap();
    assert_eq!((r.text.as_str(), r.output_tokens), ("done", 2));

    // A stopped stream: text from the deltas, input usage from message_start,
    // output estimated.
    let start = json!({"type": "stream_event", "event": {"type": "message_start",
        "message": {"usage": {"input_tokens": 7, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 3}}}});
    let stopped = format!(
        "{{\"type\":\"system\",\"session_id\":\"s-9\"}}\n{start}\n{}\n{}\n{}\n",
        delta("thinking_delta", "thinking", "12345678"),
        delta("text_delta", "text", "<tool_call name=\"run\">"),
        delta("text_delta", "text", "</tool_call>"),
    );
    let r = claude::parse(&stopped, true).unwrap();
    assert_eq!(r.session_id.as_deref(), Some("s-9"));
    assert_eq!(r.text, "<tool_call name=\"run\"></tool_call>");
    assert_eq!((r.input_tokens, r.cache_read_tokens, r.cache_write_tokens), (7, 100, 3));
    assert_eq!((r.output_tokens, r.reasoning_tokens), (11, Some(2)));
    // Without a result event and not stopped by the router, it is an error.
    assert!(claude::parse(&stopped, false).is_err());
}

/// A stand-in streaming `claude`: logs its prompt, streams a tool call, then
/// hangs — only stopping it early lets the request finish in time. The
/// `sleep` runs as a child holding stderr open (it is not the last command,
/// so no shell execs it in place), as a CLI's own subprocesses might.
#[cfg(unix)]
fn streaming_claude(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let events = [
        json!({"type": "system", "subtype": "init", "session_id": "SESSION"}).to_string(),
        json!({"type": "stream_event", "session_id": "SESSION", "event": {"type": "message_start",
            "message": {"usage": {"input_tokens": 9, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}}}})
        .to_string(),
        delta("text_delta", "text", "Running.\n<tool_call name=\"run\">\n<argument name=\"code\">\n1+1\n"),
        delta("text_delta", "text", "</argument>\n</tool_call>"),
    ];
    std::fs::write(dir.join("events.jsonl"), events.join("\n") + "\n").unwrap();
    let script = dir.join("streaming-claude");
    std::fs::write(
        &script,
        r#"#!/bin/sh
here="$(dirname "$0")"
session="new-$$"
prev=""
for a in "$@"; do
  if [ "$prev" = "--resume" ]; then session="$a"; fi
  prev="$a"
done
n=$(ls "$here" | grep -c '^prompt-')
{ echo "ARGS $*"; cat; } > "$here/prompt-$n"
sed "s/SESSION/$session/" "$here/events.jsonl"
sleep 30
echo '{"type":"never"}'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[cfg(unix)]
#[tokio::test]
async fn a_streamed_tool_call_stops_the_cli_and_the_next_turn_restates_it() {
    let tmp = tempfile::tempdir().unwrap();
    let mut adapter = adapter_with(&streaming_claude(tmp.path()), &tmp.path().join("work"));
    adapter.timeout = Duration::from_secs(10);

    let mut first = request(json!([{"role": "user", "content": "add"}]), 1, None);
    first.tools = Some(vec![tool("run")]);
    let started = Instant::now();
    let answer = adapter.complete(&first).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "stopped early, not after the CLI's sleep");
    assert_eq!(answer.finish_reason, "tool_calls");
    assert_eq!(answer.content, "Running.");
    assert_eq!(args_of(&answer.tool_calls.as_ref().unwrap()[0]), json!({"code": "1+1"}));
    assert_eq!(answer.prompt_tokens, 9);
    assert!(answer.tokens_estimated, "a stopped turn's output tokens are estimated");
    assert!(prompt(tmp.path(), 0).contains("--output-format stream-json"));

    let calls = answer.tool_calls.unwrap();
    let mut second = request(
        json!([
            {"role": "user", "content": "add"},
            {"role": "assistant", "content": answer.content, "tool_calls": calls},
            {"role": "tool", "tool_call_id": calls[0]["id"], "content": "2"},
        ]),
        1,
        None,
    );
    second.tools = Some(vec![tool("run")]);
    adapter.complete(&second).await.unwrap();
    let sent = prompt(tmp.path(), 1);
    assert!(sent.contains("--resume new-"), "{sent}");
    let restated = sent.find("(Your previous reply, restated").expect("restated");
    let id = calls[0]["id"].as_str().unwrap();
    let reply_at = sent.find(&format!("Running.\n\n<tool_call name=\"run\" id=\"{id}\">")).expect("the reply");
    let result_at = sent.find(&format!("<tool_result name=\"run\" call=\"{id}\">\n2\n</tool_result>")).expect("the result");
    assert!(restated < reply_at && reply_at < result_at);

    // tool_choice "none" neither streams nor parses calls.
    let mut plain = request(json!([{"role": "user", "content": "q"}]), 2, None);
    plain.tools = Some(vec![tool("run")]);
    plain.tool_choice = Some(json!("none"));
    adapter.timeout = Duration::from_millis(500);
    let err = adapter.complete(&plain).await.unwrap_err().to_string();
    assert!(err.contains("unreadable") || err.contains("did not answer"), "{err}");
    assert!(!prompt(tmp.path(), 2).contains("stream-json"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_replayed_stream_flags_estimated_usage_and_names_cache_writes() {
    use futures::StreamExt;
    let tmp = tempfile::tempdir().unwrap();
    let mut adapter = adapter_with(&streaming_claude(tmp.path()), &tmp.path().join("work"));
    adapter.timeout = Duration::from_secs(10);
    let mut req = request(json!([{"role": "user", "content": "add"}]), 1, None);
    req.tools = Some(vec![tool("run")]);
    let mut stream = adapter.stream(&req).await.unwrap();
    let mut sse = String::new();
    while let Some(chunk) = stream.next().await {
        sse.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
    }
    let usage = crate::api::routes::completions::parse_sse_chunk(sse.as_bytes()).usage.unwrap();
    assert!(usage.estimated, "{sse}");

    // A finished call: not estimated, and its cache writes are named, not
    // only folded into prompt_tokens.
    let result = CompletionResult {
        prompt_tokens: 36,
        completion_tokens: 2,
        cache_read_tokens: 1,
        cache_write_tokens: 30,
        ..Default::default()
    };
    let chunk = format!("data: {}\n\n", usage_chunk(&result, "id", "m", 0));
    let usage = crate::api::routes::completions::parse_sse_chunk(chunk.as_bytes()).usage.unwrap();
    assert_eq!((usage.prompt_tokens, usage.cached_tokens, usage.cache_write_tokens), (36, 1, 30));
    assert!(!usage.estimated);
}
