//! Chat through the vendors' own CLIs (`claude -p`, `codex exec`, `gemini`)
//! instead of their HTTP APIs, so a request runs on the CLI's subscription
//! login and is still metered by the router.
//!
//! ## Sessions
//!
//! Each CLI keeps a server-side conversation ("session") that a later call can
//! resume. A chat-completions caller, though, re-sends the whole transcript on
//! every turn. The adapter bridges the two: after answering, it remembers the
//! session under a hash of the transcript it now holds (the caller's messages
//! plus the reply). When the next request's messages begin with exactly that
//! transcript, the adapter resumes the session and sends only the new
//! messages. Otherwise — a first turn, an edited history, a restart, or the
//! session already claimed by a concurrent request — it starts a new session
//! and replays the transcript as text.
//!
//! Sessions are scoped by user, API-key project, CLI and model, and each
//! user/project gets its own working directory (the Claude CLI files sessions
//! by directory). A remembered session is claimed by the request that resumes
//! it, so two requests never drive one session at once.
//!
//! ## Tool calls
//!
//! A caller's tools are emulated in text (see [`tool_calls`]): the CLI is told
//! about them in the system prompt and asks for calls with a JSON object the
//! adapter returns as OpenAI `tool_calls`. Tool results continue the session
//! like any other new turn.

mod claude;
mod codex;
mod gemini;
mod tool_calls;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::schema::{CliToolConfig, SubscriptionConfig};
use crate::providers::adapter::{
    CompletionResult, EffectiveSettings, NormalizedRequest, ProviderAdapter, SessionScope,
    SseStream,
};

/// A vendor CLI the router can drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tool {
    Claude,
    Codex,
    Gemini,
}

impl Tool {
    pub const ALL: [Tool; 3] = [Tool::Claude, Tool::Codex, Tool::Gemini];

    /// The provider name requests through this CLI are routed and metered as.
    pub fn provider_name(self) -> &'static str {
        match self {
            Tool::Claude => "claude-cli",
            Tool::Codex => "codex-cli",
            Tool::Gemini => "gemini-cli",
        }
    }

    pub fn from_provider_name(name: &str) -> Option<Tool> {
        Tool::ALL.into_iter().find(|t| t.provider_name() == name)
    }

    /// The API provider whose traffic this CLI can take over.
    pub fn upstream(self) -> &'static str {
        match self {
            Tool::Claude => "anthropic",
            Tool::Codex => "openai",
            Tool::Gemini => "gemini",
        }
    }

    fn config(self, cfg: &SubscriptionConfig) -> &CliToolConfig {
        match self {
            Tool::Claude => &cfg.claude,
            Tool::Codex => &cfg.codex,
            Tool::Gemini => &cfg.gemini,
        }
    }

    /// API-key variables this CLI would prefer over its subscription login.
    /// They are removed from the child's environment so the call is billed to
    /// the subscription, which is the point of the mode.
    fn api_key_vars(self) -> &'static [&'static str] {
        match self {
            Tool::Claude => &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"],
            Tool::Codex => &["OPENAI_API_KEY", "CODEX_API_KEY"],
            Tool::Gemini => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        }
    }
}

/// The provider `upstream` is served by under `[subscription]`, or `None`
/// when the mode is off or does not cover it.
pub fn subscription_provider(cfg: &SubscriptionConfig, upstream: &str) -> Option<&'static str> {
    if !cfg.enabled || !cfg.providers.iter().any(|p| p == upstream) {
        return None;
    }
    Tool::ALL
        .into_iter()
        .find(|t| t.upstream() == upstream)
        .map(Tool::provider_name)
}

// ── Transcript ────────────────────────────────────────────────────────────────

/// One chat message reduced to what a CLI session sees: role and text.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Turn {
    pub role: String,
    pub text: String,
}

/// The caller's messages split into the system prompt and the conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcript {
    pub system: Option<String>,
    pub turns: Vec<Turn>,
}

impl Transcript {
    /// Read OpenAI-shaped chat messages. Content may be a string or an array
    /// of text parts; anything else (images, documents) is refused, since a
    /// CLI session cannot be handed it faithfully. Assistant tool calls and
    /// `role: tool` results become text turns (see [`tool_calls`]).
    pub fn from_chat_messages(messages: &[Value]) -> anyhow::Result<Self> {
        let mut system = Vec::new();
        let mut turns = Vec::new();
        // Tool results name the call they answer by id; label them with the
        // tool's name as well.
        let mut call_names: HashMap<&str, &str> = HashMap::new();
        for m in messages {
            let role = m["role"].as_str().unwrap_or_default();
            let text = content_text(&m["content"])?;
            match role {
                "system" | "developer" => system.push(text),
                "user" => turns.push(Turn { role: role.to_string(), text }),
                "assistant" => {
                    let calls = m["tool_calls"].as_array().map(Vec::as_slice).unwrap_or_default();
                    for call in calls {
                        if let (Some(id), Some(name)) =
                            (call["id"].as_str(), call["function"]["name"].as_str())
                        {
                            call_names.insert(id, name);
                        }
                    }
                    let text = tool_calls::assistant_text(&text, calls)?;
                    turns.push(Turn { role: role.to_string(), text });
                }
                "tool" => {
                    let id = m["tool_call_id"].as_str().unwrap_or_default();
                    let name = call_names.get(id).copied().or_else(|| m["name"].as_str());
                    let text = tool_calls::result_text(name, id, &text);
                    turns.push(Turn { role: role.to_string(), text });
                }
                other => anyhow::bail!("unsupported message role {other:?}"),
            }
        }
        if !matches!(turns.last().map(|t| t.role.as_str()), Some("user" | "tool")) {
            anyhow::bail!("the last message must come from the user or a tool");
        }
        let system = (!system.is_empty()).then(|| system.join("\n\n"));
        Ok(Transcript { system, turns })
    }

    /// Fingerprint of the system prompt plus `turns[..len]`.
    fn prefix_hash(&self, len: usize) -> String {
        self.hash_with(&self.turns[..len])
    }

    /// Fingerprint of the system prompt plus `turns`.
    fn hash_with(&self, turns: &[Turn]) -> String {
        let mut h = Sha256::new();
        h.update(serde_json::to_vec(&(&self.system, turns)).unwrap_or_default());
        hex::encode(h.finalize())
    }

    /// Fingerprints a continuation of this transcript answered with `reply`
    /// may begin with: the transcript plus the reply, and the same with any
    /// number of the user turns just before the reply left out. Agent
    /// frameworks append a context message to each request and drop it from
    /// the history they send next; those continuations still resume the
    /// session (whose copy of the dropped message is merely stale context).
    fn held_hashes(&self, reply: Turn) -> Vec<String> {
        let trailing_user = self.turns.iter().rev().take_while(|t| t.role == "user").count();
        (0..=trailing_user)
            .map(|dropped| {
                let mut turns = self.turns[..self.turns.len() - dropped].to_vec();
                turns.push(reply.clone());
                self.hash_with(&turns)
            })
            .collect()
    }

    /// Length of the prefix ending at the last assistant turn — the
    /// transcript a remembered session would hold — or `None` on a first turn.
    fn resumable_prefix(&self) -> Option<usize> {
        self.turns.iter().rposition(|t| t.role == "assistant").map(|i| i + 1)
    }
}

/// The text of a message `content`: a string, or the concatenated text parts.
pub fn content_text(content: &Value) -> anyhow::Result<String> {
    match content {
        Value::String(s) => Ok(s.clone()),
        Value::Null => Ok(String::new()),
        Value::Array(parts) => {
            let mut out = Vec::new();
            for part in parts {
                match part["type"].as_str() {
                    Some("text") | Some("input_text") | Some("output_text") => {
                        out.push(part["text"].as_str().unwrap_or_default().to_string())
                    }
                    other => anyhow::bail!(
                        "subscription CLI sessions accept text only, got a {} part",
                        other.unwrap_or("untyped")
                    ),
                }
            }
            Ok(out.join("\n"))
        }
        _ => anyhow::bail!("unsupported message content"),
    }
}

/// Render turns as the text a fresh session is given. A single user turn is
/// sent as-is; a longer history is replayed with role labels so the model
/// sees the conversation it is continuing.
fn render(turns: &[Turn]) -> String {
    if let [only] = turns {
        return only.text.clone();
    }
    let mut out = String::from(
        "The conversation so far is below. Write only the assistant's next reply \
         to it: do not repeat the transcript, and do not write turns for the user \
         or for a tool.\n\n<conversation>\n",
    );
    for t in turns {
        // Tool results are already wrapped in their own element.
        match t.role.as_str() {
            "tool" => out.push_str(&format!("{}\n", t.text)),
            role => out.push_str(&format!("<{role}>\n{}\n</{role}>\n", t.text)),
        }
    }
    out.push_str("</conversation>");
    out
}

// ── Session store ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SessionKey {
    scope: SessionScope,
    tool: Tool,
    model: String,
    transcript: String,
}

/// A remembered CLI session.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Held {
    id: String,
    /// The reply the caller received but the session did not save, because
    /// the CLI was stopped as soon as the reply's tool call was complete. The
    /// next turn restates it so the model sees its own call.
    unsaved_reply: Option<String>,
}

/// Remembered CLI sessions, keyed by the transcript each one holds.
#[derive(Default)]
pub struct SessionStore {
    entries: Mutex<HashMap<SessionKey, (Held, Instant)>>,
}

impl SessionStore {
    /// Take the session holding `key`'s transcript, if one is remembered and
    /// was used within `idle`. Taking it means a concurrent request with the
    /// same history starts its own session instead of sharing this one.
    fn claim(&self, key: &SessionKey, idle: Duration) -> Option<Held> {
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        entries.retain(|_, (_, used)| used.elapsed() < idle);
        let (held, _) = entries.remove(key)?;
        entries.retain(|_, (other, _)| other.id != held.id);
        Some(held)
    }

    /// File `held` under each of `keys`. Claiming it under any one takes it
    /// out from under all of them.
    fn remember(&self, keys: Vec<SessionKey>, held: Held) {
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        for key in keys {
            entries.insert(key, (held.clone(), Instant::now()));
        }
    }

    /// The number of distinct sessions held.
    pub fn len(&self) -> usize {
        let entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        entries.values().map(|(held, _)| &held.id).collect::<std::collections::HashSet<_>>().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// ── One CLI call ──────────────────────────────────────────────────────────────

/// What to send a CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub model: String,
    /// The session to resume, or `None` to start one.
    pub resume: Option<String>,
    /// The caller's system prompt.
    pub system: Option<String>,
    pub prompt: String,
    /// Stream the answer so the call can be stopped early (the Claude CLI
    /// only; the others ignore it).
    pub stream: bool,
}

/// A CLI's answer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reply {
    pub session_id: Option<String>,
    pub text: String,
    /// Input tokens not served from the CLI's prompt cache.
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub cache_read_tokens: u32,
    pub cache_write_tokens: u32,
    pub reasoning_tokens: Option<u32>,
    /// The counts are the router's estimate: the CLI was stopped before it
    /// reported its usage.
    pub estimated: bool,
}

/// An error the CLI itself reported (a refused model, a login problem), as
/// opposed to one in running or reading it.
#[derive(Debug)]
pub struct VendorError(pub String);

impl std::fmt::Display for VendorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for VendorError {}

fn vendor_error(message: String) -> anyhow::Error {
    anyhow::Error::new(VendorError(message))
}

/// What a CLI run produced.
struct Output {
    success: bool,
    status: String,
    stdout: String,
    stderr: String,
    /// The run was ended early because `stop` asked for it.
    stopped: bool,
}

/// Decides, from each line of a CLI's output so far, whether the answer is
/// complete enough to stop the CLI.
type StopCheck<'a> = &'a mut (dyn FnMut(&str) -> bool + Send);

/// Run `program` with `args` in `dir`, feeding `stdin`, and end it early
/// once `stop` returns true for an output line. The vendor's API-key
/// variables are dropped from the environment.
async fn run(
    tool: Tool,
    program: &str,
    args: &[String],
    dir: &Path,
    stdin: &str,
    timeout: Duration,
    stop: Option<StopCheck<'_>>,
) -> anyhow::Result<Output> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for var in tool.api_key_vars() {
        cmd.env_remove(var);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("could not start `{program}`: {e}"))?;
    if let Some(mut input) = child.stdin.take() {
        input.write_all(stdin.as_bytes()).await?;
    }
    // Read stderr alongside stdout so neither pipe fills and stalls the CLI.
    let mut err_pipe = child.stderr.take();
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(pipe) = err_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf).await;
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let mut lines = tokio::io::BufReader::new(child.stdout.take().expect("stdout is piped")).lines();
    let mut stop = stop;
    let read = async {
        let mut stdout = String::new();
        let mut stopped = false;
        while let Some(line) = lines.next_line().await? {
            stdout.push_str(&line);
            stdout.push('\n');
            if stop.as_mut().is_some_and(|stop| stop(&line)) {
                child.start_kill()?;
                stopped = true;
                break;
            }
        }
        let status = child.wait().await?;
        anyhow::Ok((stdout, stopped, status))
    };
    let (stdout, stopped, status) = tokio::time::timeout(timeout, read)
        .await
        .map_err(|_| anyhow::anyhow!("`{program}` did not answer within {}s", timeout.as_secs()))??;
    // After a deliberate stop, a process the CLI started may still hold
    // stderr open; the reply is already in hand, so do not wait for it.
    let stderr = if stopped {
        stderr_task.abort();
        String::new()
    } else {
        stderr_task.await.unwrap_or_default()
    };
    Ok(Output { success: stopped || status.success(), status: status.to_string(), stdout, stderr, stopped })
}

fn truncate(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

// ── Adapter ───────────────────────────────────────────────────────────────────

/// A [`ProviderAdapter`] that answers through one vendor CLI.
pub struct CliSessionAdapter {
    tool: Tool,
    program: String,
    base_args: Vec<String>,
    work_dir: PathBuf,
    idle: Duration,
    timeout: Duration,
    sessions: Arc<SessionStore>,
    permits: Arc<tokio::sync::Semaphore>,
}

impl CliSessionAdapter {
    pub fn new(tool: Tool, cfg: &SubscriptionConfig) -> Self {
        let tool_cfg = tool.config(cfg);
        Self {
            tool,
            program: tool_cfg.command.clone(),
            base_args: tool_cfg.args.clone(),
            work_dir: PathBuf::from(shellexpand_home(&cfg.work_dir)),
            idle: Duration::from_secs(cfg.session_idle_secs),
            timeout: Duration::from_secs(cfg.timeout_secs),
            sessions: Arc::new(SessionStore::default()),
            permits: Arc::new(tokio::sync::Semaphore::new(cfg.max_concurrent.max(1))),
        }
    }

    pub fn sessions(&self) -> &SessionStore {
        &self.sessions
    }

    /// The working directory for `scope`'s sessions with this CLI, created
    /// owner-only on first use.
    fn session_dir(&self, scope: &SessionScope) -> anyhow::Result<PathBuf> {
        let project = scope.project.as_deref().map(sanitize).unwrap_or_else(|| "_".into());
        let dir = self
            .work_dir
            .join(self.tool.provider_name())
            .join(format!("user-{}", scope.user_id))
            .join(project);
        if !dir.exists() {
            std::fs::create_dir_all(&dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(dir)
    }

    fn args(&self, inv: &Invocation) -> Vec<String> {
        let mut args = self.base_args.clone();
        args.extend(match self.tool {
            Tool::Claude => claude::args(inv),
            Tool::Codex => codex::args(inv),
            Tool::Gemini => gemini::args(inv),
        });
        args
    }

    fn stdin(&self, inv: &Invocation) -> String {
        match self.tool {
            Tool::Claude => claude::stdin(inv),
            Tool::Codex => codex::stdin(inv),
            Tool::Gemini => gemini::stdin(inv),
        }
    }

    fn parse(&self, stdout: &str, stopped: bool) -> anyhow::Result<Reply> {
        match self.tool {
            Tool::Claude => claude::parse(stdout, stopped),
            Tool::Codex => codex::parse(stdout),
            Tool::Gemini => gemini::parse(stdout),
        }
    }

    /// Answer `req`, resuming the caller's session when its history matches
    /// one this adapter is holding.
    async fn converse(&self, req: &NormalizedRequest) -> anyhow::Result<CompletionResult> {
        let mut transcript = Transcript::from_chat_messages(&req.messages)?;
        let tools = req.tools.as_deref().unwrap_or_default();
        if !tools.is_empty() {
            // Part of the system prompt, and so of the session fingerprint: a
            // changed tool set starts a new session.
            let section = tool_calls::instructions(tools);
            transcript.system = Some(match transcript.system.take() {
                Some(system) => format!("{system}\n\n{section}"),
                None => section,
            });
        }
        let directive = (!tools.is_empty())
            .then(|| tool_calls::choice_directive(req.tool_choice.as_ref()))
            .flatten();
        let with_directive = |prompt: String| match &directive {
            Some(d) => format!("{prompt}\n\n{d}"),
            None => prompt,
        };
        let scope = req.session_scope.clone().unwrap_or_default();
        let key = |transcript_hash: String| SessionKey {
            scope: scope.clone(),
            tool: self.tool,
            model: req.model.clone(),
            transcript: transcript_hash,
        };

        let resumed = transcript.resumable_prefix().and_then(|len| {
            self.sessions
                .claim(&key(transcript.prefix_hash(len)), self.idle)
                .map(|held| (held, len))
        });
        // With tools in play the Claude CLI's answer is streamed and the CLI
        // stopped once a tool call is complete: nothing else ends the turn,
        // and a model left to run on writes further calls and their invented
        // results, sometimes for minutes.
        let calls_allowed = !tools.is_empty() && !tool_calls::forbidden(req.tool_choice.as_ref());
        let stream = calls_allowed && self.tool == Tool::Claude;
        let inv = match &resumed {
            Some((held, len)) => {
                let mut prompt = render_new(&transcript.turns[*len..]);
                if let Some(unsaved) = &held.unsaved_reply {
                    prompt = format!(
                        "(Your previous reply, restated because this session did not \
                         record it:)\n<assistant>\n{unsaved}\n</assistant>\n\n{prompt}"
                    );
                }
                Invocation {
                    model: req.model.clone(),
                    resume: Some(held.id.clone()),
                    system: transcript.system.clone(),
                    prompt: with_directive(prompt),
                    stream,
                }
            }
            None => Invocation {
                model: req.model.clone(),
                resume: None,
                system: transcript.system.clone(),
                prompt: with_directive(render(&transcript.turns)),
                stream,
            },
        };
        tracing::debug!(
            provider = self.tool.provider_name(),
            model = req.model.as_str(),
            resumed = inv.resume.is_some(),
            "subscription CLI call"
        );

        let dir = self.session_dir(&scope)?;
        let _permit = self.permits.acquire().await?;
        let mut streamed = String::new();
        let mut call_complete = |line: &str| {
            let Some(delta) = claude::text_delta(line) else { return false };
            streamed.push_str(&delta);
            // A call can only have just completed if this piece closed something.
            (delta.contains('>') || delta.contains('}'))
                && !tool_calls::parse_reply(unwrap_replayed_reply(&streamed), tools).calls.is_empty()
        };
        let stop: Option<StopCheck<'_>> = if inv.stream { Some(&mut call_complete) } else { None };
        let out = run(self.tool, &self.program, &self.args(&inv), &dir, &self.stdin(&inv), self.timeout, stop).await?;
        let reply = match self.parse(&out.stdout, out.stopped) {
            Ok(reply) if out.success => reply,
            // The CLI said what went wrong: that is the useful message.
            Err(e) if e.is::<VendorError>() => return Err(e),
            Err(e) if out.success => return Err(e),
            _ => {
                let detail = if out.stderr.trim().is_empty() { &out.stdout } else { &out.stderr };
                anyhow::bail!(
                    "`{}` exited with {}: {}",
                    self.program,
                    out.status,
                    truncate(detail.trim(), 2000)
                );
            }
        };

        let text = unwrap_replayed_reply(&reply.text);
        let parsed = if calls_allowed {
            tool_calls::parse_reply(text, tools)
        } else {
            tool_calls::Parsed { content: text.to_string(), calls: Vec::new() }
        };

        // Remember the session under the transcript it now holds — the reply
        // in the form the caller will send it back — so the next turn resumes it.
        if let Some(id) = reply.session_id.clone().or_else(|| inv.resume.clone()) {
            let text = tool_calls::assistant_text(&parsed.content, &parsed.calls)?;
            let unsaved_reply = out.stopped.then(|| text.clone());
            let keys = transcript
                .held_hashes(Turn { role: "assistant".into(), text })
                .into_iter()
                .map(key)
                .collect();
            self.sessions.remember(keys, Held { id, unsaved_reply });
        }
        Ok(reply.into_completion(parsed))
    }
}

/// A replayed transcript is framed in `<conversation>` tags, and a model
/// sometimes answers in kind, wrapping its reply in `<assistant>` and running
/// on into further turns. Keep only the reply itself.
fn unwrap_replayed_reply(text: &str) -> &str {
    let trimmed = text.trim_start();
    match trimmed.strip_prefix("<assistant>") {
        Some(inner) => inner.split("</assistant>").next().unwrap_or(inner).trim(),
        None => text,
    }
}

/// Render the turns sent to a resumed session: normally one user message;
/// several consecutive ones are joined.
fn render_new(turns: &[Turn]) -> String {
    turns.iter().map(|t| t.text.as_str()).collect::<Vec<_>>().join("\n\n")
}

fn sanitize(s: &str) -> String {
    let clean: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    // Distinct projects that sanitize alike still get distinct directories.
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    format!("{clean}-{}", &hex::encode(h.finalize())[..8])
}

fn shellexpand_home(path: &str) -> String {
    match path.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().unwrap_or_default().join(rest).display().to_string(),
        None => path.to_string(),
    }
}

impl Reply {
    fn into_completion(self, parsed: tool_calls::Parsed) -> CompletionResult {
        let has_calls = !parsed.calls.is_empty();
        CompletionResult {
            content: parsed.content,
            // The CLIs report the uncached share; the result carries the whole prompt.
            prompt_tokens: self.input_tokens + self.cache_read_tokens + self.cache_write_tokens,
            completion_tokens: self.output_tokens,
            finish_reason: if has_calls { "tool_calls" } else { "stop" }.into(),
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            reasoning_tokens: self.reasoning_tokens,
            ttft_ms: None,
            tool_calls: has_calls.then_some(Value::Array(parsed.calls)),
            tokens_estimated: self.estimated,
        }
    }
}

#[async_trait::async_trait]
impl ProviderAdapter for CliSessionAdapter {
    async fn complete(&self, req: &NormalizedRequest) -> anyhow::Result<CompletionResult> {
        self.converse(req).await
    }

    /// Tools are emulated in text, so every model can take them.
    fn supports_tools(&self, _model: &str) -> bool {
        true
    }

    /// The CLIs answer in one piece here, so the stream is the finished
    /// answer replayed as chat chunks, with usage on the last one.
    async fn stream(&self, req: &NormalizedRequest) -> anyhow::Result<SseStream> {
        let result = self.complete(req).await?;
        let id = format!("chatcmpl-cli-{}", uuid::Uuid::new_v4());
        let created = chrono::Utc::now().timestamp();
        let mut sse: String =
            crate::router::cache::stream::chat_replay_chunks(&result, &id, &req.model, created)
                .iter()
                .map(|chunk| format!("data: {chunk}\n\n"))
                .collect();
        sse.push_str(&format!("data: {}\n\n", usage_chunk(&result, &id, &req.model, created)));
        sse.push_str("data: [DONE]\n\n");
        Ok(Box::pin(futures::stream::once(async move {
            Ok(bytes::Bytes::from(sse))
        })))
    }

    /// The CLIs take no sampling or reasoning parameters, so none are sent.
    fn effective_settings(&self, _req: &NormalizedRequest) -> EffectiveSettings {
        EffectiveSettings {
            temperature: None,
            max_tokens: None,
            timeout_secs: Some(self.timeout.as_secs()),
            response_format_forwarded: false,
            reasoning: None,
        }
    }
}

/// The OpenAI usage chunk for a replayed stream. `prompt_tokens` is the whole
/// prompt, cache reads and writes included, with the reads also reported as
/// `cached_tokens` and the writes as `cache_creation_tokens`, plus the
/// router's `tokens_estimated` when the counts are an estimate — the shape the
/// stream metering reads.
fn usage_chunk(result: &CompletionResult, id: &str, model: &str, created: i64) -> Value {
    let mut chunk = serde_json::json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [],
        "usage": {
            "prompt_tokens": result.prompt_tokens,
            "completion_tokens": result.completion_tokens,
            "total_tokens": result.prompt_tokens + result.completion_tokens,
            "prompt_tokens_details": {
                "cached_tokens": result.cache_read_tokens,
                "cache_creation_tokens": result.cache_write_tokens,
            },
        },
    });
    if result.tokens_estimated {
        chunk["usage"]["tokens_estimated"] = Value::Bool(true);
    }
    chunk
}

#[cfg(test)]
mod tests;
