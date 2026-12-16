use std::pin::Pin;
use futures::Stream;
use bytes::Bytes;

#[derive(Debug, Clone, Default)]
pub struct NormalizedRequest {
    pub model: String,
    /// The tier alias (`fast`/`balanced`/`deep`) or literal address the
    /// caller/route resolved from BEFORE mapping to `model` (the concrete
    /// backing model) — used to look up a per-tier timeout override via
    /// `TierTimeoutsConfig::resolve`. Untiered/concrete requests carry
    /// whatever string was addressed; `resolve` falls back to the
    /// provider's own configured `timeout_secs` for anything that isn't a
    /// known tier name.
    pub request_model: String,
    pub messages: Vec<serde_json::Value>,
    pub stream: bool,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
    /// OpenAI-shaped function tools (`[{"type":"function","function":{...}}]`),
    /// forwarded only to adapters that declare tool support (issue #88).
    /// `None` when the caller sent no tools or an empty array.
    pub tools: Option<Vec<serde_json::Value>>,
    /// OpenAI-shaped `tool_choice` (`"auto"`, `"required"`, `"none"`, or a
    /// named-function object). `None` when absent or null.
    pub tool_choice: Option<serde_json::Value>,
    /// The caller's `reasoning_effort`, already resolved against what the
    /// target model accepts (see
    /// [`crate::router::model_capabilities::resolve_reasoning`]). `None` means
    /// send no reasoning control and let the provider default apply.
    pub reasoning: Option<ReasoningControl>,
    /// OpenAI-shaped `response_format` (`{"type":"json_object"}` or
    /// `{"type":"json_schema","json_schema":{...}}`), forwarded verbatim to
    /// adapters whose providers take the OpenAI wire shape, translated for
    /// Gemini, and dropped (reported in `x_router.settings.dropped`) by the
    /// rest. `None` when the caller sent none. Validated at the door
    /// (`forwarded_response_format`); never a routing input.
    pub response_format: Option<serde_json::Value>,
    pub extra_params: serde_json::Value,
    /// Who is asking, for adapters that keep per-caller state (the CLI
    /// session adapters). `None` for internal calls such as health probes.
    pub session_scope: Option<SessionScope>,
}

/// The caller a request belongs to: its user and the project of the API key
/// it authenticated with.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct SessionScope {
    pub user_id: i64,
    pub project: Option<String>,
}

/// A provider-neutral reasoning directive, resolved per model so an adapter
/// only has to spell it in its own dialect — every field set here is one the
/// model is known to accept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct ReasoningControl {
    /// Turn the model's thinking off explicitly.
    pub disable_thinking: bool,
    /// Effort level (`low` | `medium` | `high` | `xhigh` | `max`).
    pub effort: Option<&'static str>,
}

/// Serializable so the response cache can persist it in any store backend.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CompletionResult {
    pub content: String,
    /// The whole prompt, cache reads and cache writes included (OpenAI's
    /// `prompt_tokens`). Adapters for wire formats that report only the
    /// uncached share (Anthropic's `input_tokens`) add the cache tokens back,
    /// so every path prices the same response the same way.
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub finish_reason: String,
    /// Tokens served from the provider's prompt cache (billed at a reduced rate).
    pub cache_read_tokens: u32,
    /// Tokens written to the provider's prompt cache on this request (billed at a premium rate).
    pub cache_write_tokens: u32,
    /// Reasoning/thinking tokens the provider reported (OpenAI
    /// `completion_tokens_details.reasoning_tokens`, Gemini
    /// `thoughtsTokenCount`). `None` when the provider did not report a
    /// figure — distinct from a reported zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u32>,
    /// Time to first token: elapsed time of the provider HTTP send (headers
    /// received, body not yet read). `None` where the client gives no
    /// header/body split (e.g. AWS SDK) — and meaningless on a result replayed
    /// from the response cache, so cache-hit metering must not persist it.
    pub ttft_ms: Option<i64>,
    /// OpenAI-shaped `tool_calls` array when the model asked to invoke tools
    /// (issue #88). Adapters for non-OpenAI wire formats translate their
    /// native shape (e.g. Anthropic `tool_use` blocks) into this one.
    /// `#[serde(default)]` on the struct keeps cached pre-tools payloads
    /// deserializable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<serde_json::Value>,
    /// The token counts are an estimate rather than the provider's report
    /// (the ledger's `tokens_estimated`), e.g. a CLI call the router stopped
    /// before the CLI reported its usage.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub tokens_estimated: bool,
}

impl CompletionResult {
    /// A prompt is considered "cached" if any tokens were served from cache.
    pub fn is_cached(&self) -> bool {
        self.cache_read_tokens > 0
    }

    /// The prompt tokens billed at the standard input rate: the whole prompt
    /// less cache reads and cache writes.
    pub fn uncached_prompt_tokens(&self) -> u32 {
        self.prompt_tokens
            .saturating_sub(self.cache_read_tokens)
            .saturating_sub(self.cache_write_tokens)
    }
}

pub type SseStream = Pin<Box<dyn Stream<Item = anyhow::Result<Bytes>> + Send>>;

#[async_trait::async_trait]
pub trait ProviderAdapter: Send + Sync {
    async fn complete(&self, req: &NormalizedRequest) -> anyhow::Result<CompletionResult>;
    async fn stream(&self, req: &NormalizedRequest) -> anyhow::Result<SseStream>;

    /// Whether this adapter forwards `tools`/`tool_choice` to `model` (issue
    /// #88). Defaults to `false`: an adapter that has not implemented tool
    /// forwarding must cause a clear 400 at the gate rather than silently
    /// dropping the caller's tools — a tool-less dispatch of an agentic
    /// request produces a plausible-looking but useless answer.
    fn supports_tools(&self, _model: &str) -> bool {
        false
    }

    /// Whether this adapter forwards the caller's `response_format` to
    /// `model`. Defaults to `false`: unlike tools, a dropped structured-output
    /// request still yields a usable answer (the caller validates the shape
    /// itself), so the router forwards where it can and reports the drop in
    /// `x_router.settings.dropped` instead of refusing the request.
    fn supports_response_format(&self, _model: &str) -> bool {
        false
    }

    /// The settings this adapter actually sends the provider for `req`, after
    /// router resolution AND the adapter's own defaults (e.g. the Anthropic
    /// `max_tokens` floor) — reported back to the caller in the response's
    /// `x_router.settings` so it sees what ran, not just what it asked for.
    /// The default reports the normalized request as-is with no known timeout;
    /// adapters that fill in defaults or resolve a timeout override it.
    fn effective_settings(&self, req: &NormalizedRequest) -> EffectiveSettings {
        EffectiveSettings {
            reasoning: None,
            temperature: req.temperature,
            max_tokens: req.max_tokens,
            timeout_secs: None,
            response_format_forwarded: false,
        }
    }

    /// The credential this adapter authenticates with, for `GET /health/deep`
    /// — its type, source and the router's verdict, never the credential
    /// itself. `None` (the default) for adapters with nothing beyond a static
    /// key to report.
    fn credential_report(&self) -> Option<crate::providers::credentials::CredentialReport> {
        None
    }
}

/// Provider-facing settings for one dispatch (see
/// [`ProviderAdapter::effective_settings`]). `None` means the setting was not
/// sent and the provider's own default applied.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize)]
pub struct EffectiveSettings {
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
    /// HTTP timeout ceiling applied to the provider call, in seconds.
    pub timeout_secs: Option<u64>,
    /// The reasoning control the adapter actually sent. `None` when the
    /// request carried none, or the adapter does not translate one.
    pub reasoning: Option<ReasoningControl>,
    /// Whether the caller's `response_format` reached the provider (forwarded
    /// or translated). `false` when the request carried none or the adapter
    /// does not forward one; the settings report names the drop.
    pub response_format_forwarded: bool,
}
