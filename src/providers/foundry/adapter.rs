//! Chat completions against models deployed in Azure AI Foundry.
//!
//! Distinct from `azure_openai.rs`, which speaks only to Azure OpenAI
//! deployments through a per-deployment `api_base`. A Foundry resource serves a
//! whole catalogue — Llama, Mistral, Phi, DeepSeek, Cohere, Grok and the OpenAI
//! models alike — behind ONE endpoint, with the deployment named in the request
//! body. That is why this adapter takes an endpoint and routes by model
//! (`foundry/<deployment>`), the way the Vertex adapter takes a project and
//! routes by publisher/model.
//!
//! ## Wire shape
//!
//! Both Foundry surfaces are OpenAI-shaped on the wire (see
//! `foundry::endpoint` for which is which and why the OpenAI-compatible one is
//! the default):
//!
//! ```text
//! POST {base}/chat/completions[?api-version=...]
//! Authorization: Bearer <Entra token>   (or: api-key: <key>)
//! {"model": "<deployment>", "messages": [...], "stream": false}
//! ```
//!
//! Responses carry `choices[].message.content`, `choices[].finish_reason` and
//! `usage.{prompt_tokens,completion_tokens}`, plus
//! `usage.prompt_tokens_details.cached_tokens` where the model reports a prompt
//! cache — identical to the OpenAI-compat and Azure OpenAI adapters, which is
//! why the parsing below reads the same.
//!
//! It is NOT implemented by delegating to `OpenAICompatAdapter`: that adapter
//! hardcodes `Authorization: Bearer {api_key}` from config and appends
//! `/chat/completions` to `api_base` with no api-version, so every part of the
//! Azure surface that differs — Entra tokens refreshed per request, the
//! `api-key` header, the required api-version on the Model Inference surface,
//! surface-aware catalog discovery — would have to be bolted on from outside.
//! Standalone, like `azure_openai.rs`.
//!
//! ## Two doors for the OpenAI-shaped deployments
//!
//! A deployment in the Responses-only family table
//! (`model_capabilities::tools_via_responses_api`, overridable per model in
//! `[[model_capabilities]]`) refuses function tools on `/chat/completions`
//! while it reasons. A request for one of those that carries tools goes over
//! the Responses API instead (`foundry::responses`), translated both ways;
//! every other request, that deployment's plain chat included, stays here.
//!
//! ## No network in this environment
//!
//! Written against the published REST specs; the development host has no route
//! to Azure. Every behaviour below is covered by mocked-HTTP tests
//! (`tests/test_foundry.rs`) and instrumented with tracing at the points where
//! a live deployment would first diverge from the spec: the resolved URL and
//! surface, the credential source and audience, the deployment name, and the
//! status and body of any non-2xx response.

use anyhow::Context;
use bytes::Bytes;
use futures::TryStreamExt;

use crate::config::schema::{ModelCapabilityEntry, ProviderConfig, TierTimeoutsConfig};
use crate::providers::adapter::{
    CompletionResult, EffectiveSettings, NormalizedRequest, ProviderAdapter, SseStream,
};
use crate::providers::azure_entra::{TokenProvider, MANAGEMENT_SCOPE};
use crate::providers::foundry::auth::FoundryAuth;
use crate::providers::foundry::claude::FoundryClaude;
use crate::providers::foundry::endpoint::FoundryEndpoint;
use std::sync::Arc;

pub struct FoundryAdapter {
    endpoint: FoundryEndpoint,
    auth: FoundryAuth,
    client: reqwest::Client,
    /// This provider's configured flat timeout — the fallback `tier_timeouts`
    /// resolves to for a request that doesn't address a known tier.
    default_timeout_secs: u64,
    /// Per-tier ceilings from `[tier_timeouts]`, applied per request like the
    /// other chat adapters (previously ignored: one flat client timeout).
    tier_timeouts: TierTimeoutsConfig,
    /// `anthropic_deployments`, served over the Messages surface.
    claude: Option<FoundryClaude>,
    /// The configured catalog: `deployments`, then `anthropic_deployments`,
    /// de-duplicated in order. Empty = list the endpoint's `GET /models`.
    configured_catalog: Vec<String>,
    /// `decision_deployments` that are not in the chat catalog: listed as
    /// their own kind, never offered for chat.
    decision_catalog: Vec<String>,
    /// `rerank_deployments` that are not in the chat catalog: listed as their
    /// own kind, never offered for chat.
    rerank_catalog: Vec<String>,
    /// `account_resource_id`: the management-plane deployment listing that
    /// keeps the catalog to what the account actually serves.
    deployment_listing: Option<DeploymentListing>,
    /// `discover_deployments`: the listing's other Succeeded deployments join
    /// the catalog, classified, as `source: discovered`.
    discover_deployments: bool,
    /// `[[model_capabilities]]`: the per-model overrides of the Responses API
    /// rule (`tools_via_responses_api`). The serving path hands them in;
    /// without them the built-in family table alone applies.
    model_capabilities: Vec<ModelCapabilityEntry>,
}

/// Where and how the catalog reads the account's live deployments.
pub(crate) struct DeploymentListing {
    /// `{management_endpoint}{account_resource_id}/deployments?api-version=...`.
    pub(crate) url: String,
    /// A credential for the management scope (never the `api-key` header,
    /// which Resource Manager does not accept).
    pub(crate) auth: FoundryAuth,
}

/// Resource Manager API version for `accounts/deployments` list.
pub(crate) const DEPLOYMENTS_API_VERSION: &str = "2024-10-01";
const DEFAULT_MANAGEMENT_ENDPOINT: &str = "https://management.azure.com";

/// The listing URL for `config.account_resource_id`, or `None` when unset.
fn deployment_listing_url(config: &ProviderConfig) -> anyhow::Result<Option<String>> {
    let Some(id) = config.account_resource_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lower = id.to_ascii_lowercase();
    if !lower.starts_with("/subscriptions/") || !lower.contains("/providers/microsoft.cognitiveservices/accounts/") {
        anyhow::bail!(
            "[providers.foundry] account_resource_id must be an account resource id \
             (/subscriptions/<sub>/resourceGroups/<rg>/providers/Microsoft.CognitiveServices/accounts/<name>), got {id:?}"
        );
    }
    let base = config
        .management_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_MANAGEMENT_ENDPOINT)
        .trim_end_matches('/');
    Ok(Some(format!(
        "{base}{}/deployments?api-version={DEPLOYMENTS_API_VERSION}",
        id.trim_end_matches('/')
    )))
}

impl FoundryAdapter {
    pub fn new(config: &ProviderConfig) -> anyhow::Result<Self> {
        let endpoint = FoundryEndpoint::from_config(config)?;
        let timeout = std::time::Duration::from_secs(config.timeout_secs.max(1));
        let auth = FoundryAuth::entra_by_default("foundry", config, endpoint.scope(), timeout)?;
        let claude = FoundryClaude::from_config(config, &endpoint, timeout)?;
        let listing = match deployment_listing_url(config)? {
            None => None,
            Some(url) => Some(DeploymentListing {
                url,
                auth: FoundryAuth::entra_by_default("foundry", config, MANAGEMENT_SCOPE, timeout)?,
            }),
        };
        Self::build(endpoint, auth, claude, listing, config)
    }

    /// Test hook: build with a caller-supplied token source, bypassing the
    /// Entra round trip. Mirrors `BingGroundingAdapter::with_token_provider`.
    pub fn with_token_provider(
        config: &ProviderConfig,
        token_provider: Arc<dyn TokenProvider>,
    ) -> anyhow::Result<Self> {
        let endpoint = FoundryEndpoint::from_config(config)?;
        let claude = (!config.anthropic_deployments.is_empty()).then(|| {
            FoundryClaude::with_auth(config, &endpoint, FoundryAuth::Entra(token_provider.clone()))
        });
        let listing = deployment_listing_url(config)?.map(|url| DeploymentListing {
            url,
            auth: FoundryAuth::Entra(token_provider.clone()),
        });
        Self::build(endpoint, FoundryAuth::Entra(token_provider), claude, listing, config)
    }

    fn build(
        endpoint: FoundryEndpoint,
        auth: FoundryAuth,
        claude: Option<FoundryClaude>,
        deployment_listing: Option<DeploymentListing>,
        config: &ProviderConfig,
    ) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(config.timeout_secs))
            .build()
            .context("failed to build reqwest client for foundry")?;
        tracing::info!(
            endpoint = endpoint.base(),
            surface = endpoint.surface().label(),
            api_version = endpoint.api_version().unwrap_or("(none — server default)"),
            scope = endpoint.scope(),
            auth = auth.label(),
            timeout_secs = config.timeout_secs,
            "foundry: adapter ready"
        );
        Ok(Self {
            endpoint,
            auth,
            client,
            default_timeout_secs: config.timeout_secs,
            tier_timeouts: TierTimeoutsConfig::default(),
            claude,
            configured_catalog: configured_catalog(config),
            decision_catalog: kind_catalog(config, &config.decision_deployments),
            rerank_catalog: kind_catalog(config, &config.rerank_deployments),
            deployment_listing,
            discover_deployments: config.discover_deployments,
            model_capabilities: Vec::new(),
        })
    }

    /// Apply the configured `[tier_timeouts]` table. The serving path
    /// (`ProviderRegistry`) always calls this; without it the adapter uses
    /// the built-in tier defaults.
    pub fn with_tier_timeouts(mut self, tier_timeouts: TierTimeoutsConfig) -> Self {
        self.tier_timeouts = tier_timeouts;
        self
    }

    /// Apply the `[[model_capabilities]]` overrides, which can put a model
    /// in or out of the Responses API rule without a release.
    pub fn with_model_capabilities(mut self, entries: Vec<ModelCapabilityEntry>) -> Self {
        self.model_capabilities = entries;
        self
    }

    /// Whether `req` goes over the Responses API: an OpenAI-shaped
    /// deployment in the family that refuses function tools on chat
    /// completions, and a request that carries tools. A request without
    /// tools stays on chat completions, where the same deployment answers,
    /// and a Claude deployment has its own surface.
    pub fn uses_responses_api(&self, req: &NormalizedRequest) -> bool {
        self.claude_for(&req.model).is_none()
            && req.tools.as_ref().is_some_and(|t| !t.is_empty())
            && crate::router::model_capabilities::tools_via_responses_api(&req.model, &self.model_capabilities)
    }

    /// Per-request ceiling: the addressed tier's value, or this provider's
    /// flat `timeout_secs` for anything else.
    pub(crate) fn request_timeout(&self, req: &NormalizedRequest) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.tier_timeouts.resolve(&req.request_model, self.default_timeout_secs),
        )
    }

    pub fn endpoint(&self) -> &FoundryEndpoint {
        &self.endpoint
    }

    /// The Messages surface, when `model` is a configured Claude deployment.
    fn claude_for(&self, model: &str) -> Option<&FoundryClaude> {
        self.claude.as_ref().filter(|c| c.serves(model))
    }

    pub(crate) fn auth(&self) -> &FoundryAuth {
        &self.auth
    }

    pub(crate) fn http_client(&self) -> &reqwest::Client {
        &self.client
    }

    /// Body for either surface. `model` carries the DEPLOYMENT name: unlike
    /// Azure OpenAI, where the deployment is in the URL and the body's `model`
    /// is ignored, a Foundry endpoint fronts many deployments and selects on
    /// this field.
    pub fn build_body(req: &NormalizedRequest, stream: bool) -> serde_json::Value {
        let mut body = serde_json::json!({
            "model": req.model,
            "messages": req.messages,
            "stream": stream,
        });
        // The router owns usage capture (issue #84): always request the final
        // usage chunk so the streaming ledger records provider-counted tokens.
        if stream {
            body["stream_options"] = serde_json::json!({"include_usage": true});
        }
        if let Some(temp) = req.temperature {
            body["temperature"] = serde_json::json!(temp);
        }
        if let Some(max) = req.max_tokens {
            // The reasoning generations reject `max_tokens` here and take
            // `max_completion_tokens`; every other deployment keeps `max_tokens`.
            let field = if crate::router::model_capabilities::uses_max_completion_tokens(&req.model) {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            body[field] = serde_json::json!(max);
        }
        if let Some(effort) = openai_reasoning_effort(req) {
            body["reasoning_effort"] = serde_json::json!(effort);
        }
        // The OpenAI v1 surface takes tools in the same wire shape as the
        // caller sent them: passed through verbatim, and only when present.
        if let Some(tools) = req.tools.as_ref().filter(|t| !t.is_empty()) {
            body["tools"] = serde_json::json!(tools);
            if let Some(tc) = &req.tool_choice {
                body["tool_choice"] = tc.clone();
            }
        }
        // The OpenAI v1 surface takes `response_format` as the caller sent it.
        if let Some(rf) = &req.response_format {
            body["response_format"] = rf.clone();
        }
        body
    }

    /// The configured catalog (see `configured_catalog`).
    pub(crate) fn configured_catalog(&self) -> &[String] {
        &self.configured_catalog
    }

    /// The decision-only deployments (see `decision_catalog`).
    pub(crate) fn decision_catalog(&self) -> &[String] {
        &self.decision_catalog
    }

    /// The rerank-only deployments (see `rerank_catalog`).
    pub(crate) fn rerank_catalog(&self) -> &[String] {
        &self.rerank_catalog
    }

    /// The live deployment listing, when `account_resource_id` is set.
    pub(crate) fn deployment_listing(&self) -> Option<&DeploymentListing> {
        self.deployment_listing.as_ref()
    }

    /// Whether the listing's unconfigured deployments join the catalog (`discover_deployments`).
    pub(crate) fn discover_deployments(&self) -> bool {
        self.discover_deployments
    }

    /// Turn a non-2xx into an error that says which endpoint, which
    /// deployment, and — for the two statuses an operator actually hits — what
    /// to check. Azure's own body is always included: it carries the AADSTS or
    /// `code` value that names the real fault.
    pub(crate) fn http_error(&self, model: &str, status: reqwest::StatusCode, body: &str) -> anyhow::Error {
        let hint = match status.as_u16() {
            401 | 403 => format!(
                " — check the identity has the \"Azure AI User\" (or equivalent) role on this \
                 resource, and that the audience is right: this request used scope {}. The \
                 published spec and Microsoft's keyless-auth how-to disagree about the audience \
                 for resource endpoints; set `entra_scope` under [providers.foundry] to switch.",
                self.endpoint.scope()
            ),
            404 => format!(
                " — no deployment named \"{model}\" on this endpoint, or the surface is wrong. \
                 This request used the {} surface at {}.",
                self.endpoint.surface().label(),
                self.endpoint.base()
            ),
            _ => String::new(),
        };
        anyhow::anyhow!("Azure AI Foundry returned {status}: {body}{hint}")
    }
}

/// The `reasoning_effort` an OpenAI-dialect reasoning deployment is sent:
/// the resolved level, only for the families that take the field (see
/// `model_capabilities::openai_reasoning_levels`).
pub(crate) fn openai_reasoning_effort(req: &NormalizedRequest) -> Option<&'static str> {
    crate::router::model_capabilities::openai_reasoning_levels(&req.model)?;
    req.reasoning?.effort
}

/// `names` (a provider's `decision_deployments` or `rerank_deployments`)
/// minus anything already in the chat catalog, trimmed, blanks dropped,
/// de-duplicated in first-seen order: the entries the catalog lists under
/// that kind.
fn kind_catalog(config: &ProviderConfig, names: &[String]) -> Vec<String> {
    let chat: std::collections::HashSet<String> = configured_catalog(config).into_iter().collect();
    let mut seen = std::collections::HashSet::new();
    names
        .iter()
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty() && !chat.contains(d) && seen.insert(d.clone()))
        .collect()
}

/// `deployments` then `anthropic_deployments`, trimmed, blanks dropped,
/// de-duplicated in first-seen order.
fn configured_catalog(config: &ProviderConfig) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    config
        .deployments
        .iter()
        .chain(config.anthropic_deployments.iter())
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty() && seen.insert(d.clone()))
        .collect()
}

#[derive(serde::Deserialize)]
struct FoundryResponse {
    choices: Vec<FoundryChoice>,
    #[serde(default)]
    usage: FoundryUsage,
}

#[derive(serde::Deserialize)]
struct FoundryChoice {
    message: FoundryMessage,
    finish_reason: Option<String>,
}

#[derive(serde::Deserialize)]
struct FoundryMessage {
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<serde_json::Value>,
}

/// `usage` is required by the spec, but a `default` here keeps a model that
/// omits it from failing the whole call — the completion is still usable, it
/// just meters as zero.
#[derive(serde::Deserialize, Default)]
struct FoundryUsage {
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: u32,
    #[serde(default)]
    prompt_tokens_details: FoundryPromptTokensDetails,
    #[serde(default)]
    completion_tokens_details: FoundryCompletionTokensDetails,
}

#[derive(serde::Deserialize, Default)]
struct FoundryCompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: Option<u32>,
}

#[derive(serde::Deserialize, Default)]
struct FoundryPromptTokensDetails {
    #[serde(default)]
    cached_tokens: u32,
}

/// Parse a chat-completions payload into the router's result shape.
pub fn parse_response(v: serde_json::Value) -> anyhow::Result<CompletionResult> {
    let parsed: FoundryResponse = serde_json::from_value(v)
        .context("failed to parse Azure AI Foundry chat completion response")?;
    let choice = parsed
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("No choices in Azure AI Foundry response"))?;
    Ok(CompletionResult {
        content: choice.message.content.unwrap_or_default(),
        prompt_tokens: parsed.usage.prompt_tokens,
        completion_tokens: parsed.usage.completion_tokens,
        finish_reason: choice.finish_reason.unwrap_or_else(|| "stop".to_string()),
        cache_read_tokens: parsed.usage.prompt_tokens_details.cached_tokens,
        cache_write_tokens: 0,
        reasoning_tokens: parsed.usage.completion_tokens_details.reasoning_tokens,
        ttft_ms: None,
        tool_calls: choice.message.tool_calls.filter(|tc| tc.as_array().is_some_and(|a| !a.is_empty())),
        tokens_estimated: false,
    })
}

#[async_trait::async_trait]
impl ProviderAdapter for FoundryAdapter {
    fn credential_report(&self) -> Option<crate::providers::credentials::CredentialReport> {
        self.auth.credential_report()
    }

    /// Every deployment takes tools: Claude deployments translated like the
    /// direct `anthropic` provider, OpenAI-shaped ones passed through verbatim
    /// on the v1 surface (`build_body`, `parse_response`), and the families
    /// that refuse them there over the Responses API (`foundry::responses`).
    fn supports_tools(&self, _model: &str) -> bool {
        true
    }

    /// Settings forwarded as normalized; the timeout is the configured ceiling.
    /// Claude deployments always send `max_tokens` and the reasoning control.
    fn supports_response_format(&self, model: &str) -> bool {
        // The Claude deployments take the Anthropic wire shape, which has no
        // structured-output mode; every other deployment is the OpenAI v1 surface.
        self.claude_for(model).is_none()
    }

    fn effective_settings(&self, req: &NormalizedRequest) -> EffectiveSettings {
        if self.claude_for(&req.model).is_some() {
            return EffectiveSettings {
                response_format_forwarded: false,
                reasoning: req.reasoning,
                temperature: req.temperature,
                max_tokens: Some(req.max_tokens.unwrap_or(crate::providers::anthropic::DEFAULT_MAX_TOKENS)),
                timeout_secs: Some(self.request_timeout(req).as_secs()),
            };
        }
        EffectiveSettings {
            response_format_forwarded: req.response_format.is_some(),
            reasoning: openai_reasoning_effort(req).and(req.reasoning),
            temperature: req.temperature,
            max_tokens: req.max_tokens,
            timeout_secs: Some(self.request_timeout(req).as_secs()),
        }
    }

    async fn complete(&self, req: &NormalizedRequest) -> anyhow::Result<CompletionResult> {
        if let Some(claude) = self.claude_for(&req.model) {
            return claude.complete(&self.client, req, self.request_timeout(req)).await;
        }
        if self.uses_responses_api(req) {
            return crate::providers::foundry::responses::complete(self, req).await;
        }
        let url = self.endpoint.chat_url();
        let body = Self::build_body(req, false);
        tracing::debug!(
            url = %url,
            surface = self.endpoint.surface().label(),
            auth = self.auth.label(),
            model = %req.model,
            "foundry: chat completion"
        );

        let request = self
            .auth
            .apply(self.client.post(&url).timeout(self.request_timeout(req)).json(&body))
            .await
            .context("failed to attach credentials to the Azure AI Foundry request")?;

        let dispatched = std::time::Instant::now();
        let resp = request.send().await.with_context(|| {
            format!("failed to send request to Azure AI Foundry at {url}")
        })?;
        // Headers are in, body not yet read: time to first token.
        let ttft_ms = dispatched.elapsed().as_millis() as i64;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            tracing::warn!(
                url = %url,
                %status,
                model = %req.model,
                body = text.as_str(),
                "foundry: chat completion failed"
            );
            return Err(self.http_error(&req.model, status, &text));
        }

        let v: serde_json::Value = resp
            .json()
            .await
            .context("Azure AI Foundry returned a chat completion body that is not JSON")?;
        let mut result = parse_response(v)?;
        result.ttft_ms = Some(ttft_ms);
        tracing::debug!(
            model = %req.model,
            prompt_tokens = result.prompt_tokens,
            completion_tokens = result.completion_tokens,
            cached_tokens = result.cache_read_tokens,
            finish_reason = %result.finish_reason,
            ttft_ms,
            "foundry: chat completion ok"
        );
        Ok(result)
    }

    async fn stream(&self, req: &NormalizedRequest) -> anyhow::Result<SseStream> {
        if let Some(claude) = self.claude_for(&req.model) {
            return claude.stream(&self.client, req, self.request_timeout(req)).await;
        }
        if self.uses_responses_api(req) {
            return crate::providers::foundry::responses::stream(self, req).await;
        }
        let url = self.endpoint.chat_url();
        let body = Self::build_body(req, true);
        tracing::debug!(
            url = %url,
            surface = self.endpoint.surface().label(),
            auth = self.auth.label(),
            model = %req.model,
            "foundry: streaming chat completion"
        );

        let request = self
            .auth
            .apply(self.client.post(&url).timeout(self.request_timeout(req)).json(&body))
            .await
            .context("failed to attach credentials to the Azure AI Foundry request")?;

        let resp = request.send().await.with_context(|| {
            format!("failed to send streaming request to Azure AI Foundry at {url}")
        })?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            tracing::warn!(
                url = %url,
                %status,
                model = %req.model,
                body = text.as_str(),
                "foundry: streaming chat completion failed"
            );
            return Err(self.http_error(&req.model, status, &text));
        }

        // Already OpenAI-shaped SSE, terminated by `data: [DONE]`: passed
        // through byte-for-byte, exactly as the OpenAI-compat adapter does.
        // Nothing is re-framed, so a chunk boundary mid-frame stays intact.
        let stream = resp
            .bytes_stream()
            .map_err(|e| anyhow::anyhow!("Azure AI Foundry stream error: {}", e))
            .map_ok(Bytes::from);

        Ok(Box::pin(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req() -> NormalizedRequest {
        NormalizedRequest {
            model: "Llama-3.3-70B-Instruct".into(),
            request_model: "Llama-3.3-70B-Instruct".into(),
            messages: vec![serde_json::json!({"role": "user", "content": "hi"})],
            stream: false,
            temperature: Some(0.2),
            max_tokens: Some(16),
            tools: None,
            tool_choice: None,
            reasoning: None,
            response_format: None,
            extra_params: serde_json::json!({}),
            session_scope: None,
        }
    }

    /// Unlike Azure OpenAI, the deployment is selected by the body's `model`,
    /// not by the URL. Dropping it would send every call to whichever
    /// deployment the endpoint happens to default to.
    #[test]
    fn body_names_the_deployment_and_carries_sampling_params() {
        let body = FoundryAdapter::build_body(&req(), false);
        assert_eq!(body["model"], "Llama-3.3-70B-Instruct");
        assert_eq!(body["stream"], false);
        assert_eq!(body["temperature"], 0.2);
        assert_eq!(body["max_tokens"], 16);
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(FoundryAdapter::build_body(&req(), true)["stream"], true);
    }

    #[test]
    fn unset_sampling_params_are_omitted_not_defaulted() {
        let mut r = req();
        r.temperature = None;
        r.max_tokens = None;
        let body = FoundryAdapter::build_body(&r, false);
        assert!(body.get("temperature").is_none());
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn reasoning_effort_reaches_openai_reasoning_deployments_only() {
        use crate::providers::adapter::ReasoningControl;
        let effort = Some(ReasoningControl { disable_thinking: false, effort: Some("high") });
        let mut r = req();
        r.model = "o3".into();
        r.reasoning = effort;
        assert_eq!(FoundryAdapter::build_body(&r, false)["reasoning_effort"], "high");
        r.model = "Llama-3.3-70B-Instruct".into();
        assert!(FoundryAdapter::build_body(&r, false).get("reasoning_effort").is_none());
        r.model = "o3".into();
        r.reasoning = None;
        assert!(FoundryAdapter::build_body(&r, false).get("reasoning_effort").is_none());
    }

    #[test]
    fn parses_content_tokens_finish_reason_and_prompt_cache() {
        let result = parse_response(serde_json::json!({
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "hello"},
                "finish_reason": "length"
            }],
            "usage": {
                "prompt_tokens": 11,
                "completion_tokens": 3,
                "total_tokens": 14,
                "prompt_tokens_details": {"cached_tokens": 8}
            }
        }))
        .unwrap();
        assert_eq!(result.content, "hello");
        assert_eq!(result.prompt_tokens, 11);
        assert_eq!(result.completion_tokens, 3);
        assert_eq!(result.finish_reason, "length");
        assert_eq!(result.cache_read_tokens, 8);
        assert!(result.is_cached());
    }

    /// The spec allows a null `finish_reason` and a null `content`; neither is
    /// a reason to fail a call that otherwise succeeded.
    #[test]
    fn nulls_degrade_to_defaults() {
        let result = parse_response(serde_json::json!({
            "choices": [{"index": 0, "message": {"role": "assistant", "content": null},
                         "finish_reason": null}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 0, "total_tokens": 1}
        }))
        .unwrap();
        assert_eq!(result.content, "");
        assert_eq!(result.finish_reason, "stop");
        assert_eq!(result.cache_read_tokens, 0);
    }

    /// Some deployments answer `"tool_calls": []` on a plain completion. That
    /// is no call, and must not read as one to an agentic caller.
    #[test]
    fn tool_calls_parse_back_and_an_empty_list_is_no_call() {
        let with_call = parse_response(serde_json::json!({
            "choices": [{"index": 0, "message": {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "lookup", "arguments": "{}"}}
            ]}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}
        }))
        .unwrap();
        assert_eq!(with_call.finish_reason, "tool_calls");
        assert_eq!(with_call.tool_calls.expect("the call")[0]["function"]["name"], "lookup");

        let empty = parse_response(serde_json::json!({
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "done", "tool_calls": []},
                         "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 1, "total_tokens": 6}
        }))
        .unwrap();
        assert!(empty.tool_calls.is_none());
        assert_eq!(empty.content, "done");
    }

    /// `tool_choice` means nothing without tools, and an empty `tools` array
    /// is rejected by some deployments: neither field is sent then.
    #[test]
    fn tool_choice_without_tools_is_not_sent() {
        let mut r = req();
        r.tool_choice = Some(serde_json::json!("auto"));
        let body = FoundryAdapter::build_body(&r, false);
        assert!(body.get("tools").is_none());
        assert!(body.get("tool_choice").is_none());

        r.tools = Some(vec![]);
        let body = FoundryAdapter::build_body(&r, false);
        assert!(body.get("tools").is_none());
        assert!(body.get("tool_choice").is_none());
    }

    #[test]
    fn an_empty_choices_array_is_an_error_not_an_empty_completion() {
        let err = parse_response(serde_json::json!({"choices": [], "usage": {}}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("No choices"), "{err}");
    }
}

#[cfg(test)]
mod response_format_body_tests {
    use super::FoundryAdapter;
    use crate::providers::adapter::NormalizedRequest;
    use serde_json::json;

    #[test]
    fn the_openai_surface_carries_the_response_format_and_omits_it_when_absent() {
        let rf = json!({"type": "json_object"});
        let with = NormalizedRequest {
            model: "Llama-3.3-70B-Instruct".into(),
            request_model: "balanced".into(),
            messages: vec![json!({"role": "user", "content": "hi"})],
            response_format: Some(rf.clone()),
            ..Default::default()
        };
        assert_eq!(FoundryAdapter::build_body(&with, false)["response_format"], rf);
        assert_eq!(FoundryAdapter::build_body(&with, true)["response_format"], rf);
        let without = NormalizedRequest { response_format: None, ..with };
        assert!(FoundryAdapter::build_body(&without, false).get("response_format").is_none());
    }
}
