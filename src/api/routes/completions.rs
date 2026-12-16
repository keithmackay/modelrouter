use std::time::Instant;

use axum::{extract::{Extension, State}, response::{IntoResponse, Response}, Json};
use serde_json::Value;
use tracing::Instrument;

use super::router_meta::{CallCost, RouterMeta, TimingMeta, TokenMeta};
use super::tools::{
    assistant_message, ensure_response_format_valid, ensure_tools_supported, forwarded_response_format,
    forwarded_tools, request_has_tools, validate_tool_choice_requires_tools,
};
use crate::{
    api::{
        app::AppState,
        auth::AuthenticatedUser,
        error::ApiError,
        request_lifecycle::{LifecycleStream, UpstreamCall},
    },
    config::schema::StorageConfig,
    db::{
        models::{NewCostLedgerEntry, NewPrompt},
    },
    router::policy::PolicyDecision,
};

pub async fn chat_completions(
    State(state): State<AppState>,
    Extension(readiness): Extension<crate::api::readiness::Readiness>,
    user: AuthenticatedUser,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let span = tracing::info_span!(
        "chat_completions",
        user_id = tracing::field::Empty,
        model = tracing::field::Empty,
        provider = tracing::field::Empty,
        streaming = tracing::field::Empty,
        "cost.usd" = tracing::field::Empty,
        "tokens.prompt" = tracing::field::Empty,
    );
    // Capture context BEFORE the handler consumes these, so a failure can still
    // be attributed after the fact. See api::failure_log for why capture wraps
    // the whole handler rather than sitting at each `return Err(...)`.
    let ctx = crate::api::failure_log::context_from_request(
        "/v1/chat/completions",
        &state,
        &user.0,
        &headers,
        &body,
    );
    let started = Instant::now();

    let result = chat_completions_inner(State(state.clone()), readiness, user, headers, Json(body))
        .instrument(span)
        .await;

    if let Err(err) = &result {
        let ctx = crate::api::failure_log::FailureContext {
            latency_ms: Some(started.elapsed().as_millis() as i64),
            ..ctx
        };
        crate::api::failure_log::record_failure(&state, ctx, err).await;
    }
    result
}

async fn chat_completions_inner(
    State(state): State<AppState>,
    readiness: crate::api::readiness::Readiness,
    user: AuthenticatedUser,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    // Request receipt: `x_router.timing.total_ms` is measured from here.
    let received = Instant::now();
    let x_no_log = should_skip_logging(&headers);
    let user = user.0;
    tracing::Span::current().record("user_id", user.id);
    // Read attribution from the request as it arrived: pipeline hooks may
    // rewrite the body, and attribution describes the caller's intent, not the
    // rewritten request.
    let attribution = crate::api::attribution::Attribution::extract(&body, &headers)?;
    let cache_directives = crate::router::cache::CacheDirectives::from_headers(&headers)
        .map_err(ApiError::InvalidRequest)?;
    // Experiment binding (spec §7a). `None` when the header is absent, in
    // which case nothing below changes. A bound request is pinned to its
    // variant's `provider/model`, so the adaptive layers — complexity
    // downgrade, load balancer, session affinity, response cache, fallback —
    // all stand aside: an experiment measures the pinned model, not the
    // router's opinion of it.
    let binding = state
        .experiments
        .bind(
            &headers,
            &body,
            attribution.correlation_id.as_deref(),
            user.id,
            chrono::Utc::now().timestamp(),
        )
        .map_err(|e| super::experiment_bind_rejected("/v1/chat/completions", e))?;
    let experiment_id = binding.as_ref().map(|b| b.experiment_id);
    let experiment_variant = binding.as_ref().map(|b| b.variant.clone());
    let retain_content = binding.as_ref().is_some_and(|b| b.retain_content);

    // Config-level gate (issue #4) rides the same rail as x-no-log: both mean
    // "record cost, skip the prompt row". A retaining experiment overrides the
    // config gate — its prompt rows are the experiment's evidence — but never
    // x-no-log, which is the caller's own request. Callback egress stays on
    // `skip_log`: an experiment retaining content locally does not widen what
    // leaves the router.
    let global_storage = state.storage.load();
    // A locked policy that keeps no content wins over a retaining binding.
    let retain_content = retain_content && global_storage.allows_forced_content();
    let skip_log = x_no_log || !global_storage.store_prompts;
    let write_prompt = !x_no_log && (global_storage.store_prompts || retain_content);
    // The storage policy the prompt row is redacted under: the operator's,
    // with content storage forced on for a retaining binding.
    let effective_storage = if retain_content {
        StorageConfig {
            store_prompts: true,
            store_prompt_content: true,
            ..(**global_storage).clone()
        }
    } else {
        (**global_storage).clone()
    };
    drop(global_storage);

    let requested_model = body["model"]
        .as_str()
        .unwrap_or(&state.settings.routing.default_model)
        .to_string();
    let messages_for_complexity = body["messages"].as_array().cloned().unwrap_or_default();
    let RoutedName { model, pinned, params } = route_requested_name(
        &state,
        binding.as_ref(),
        &attribution,
        &requested_model,
        &messages_for_complexity,
    );
    // A scoped override's parameters overwrite the caller's, so every request
    // it routes runs with them.
    let mut body = body;
    if let Some(params) = &params {
        crate::router::model_parameters::apply_parameters(&mut body, params);
    }
    let body = body;
    // What the rows record as the request model. Under a binding or a scoped
    // override that is the name the caller sent: the pin is the router's
    // doing, and comparisons later run on the caller's name. The ledger's
    // model column records what actually answered.
    let logged_model = if pinned {
        requested_model.clone()
    } else {
        model.clone()
    };
    let stream = body["stream"].as_bool().unwrap_or(false);

    // The response-cache lookup happens further down, after the policy check and
    // model resolution: a cache hit must still be an authorized request, and the
    // key must be built from the *resolved* model.

    fire_request_received_hooks(&state, &user.name, &model, &body);

    // Policy check. The permit (when a concurrency cap applies) is held for the
    // rest of the request.
    let _concurrency_permit = enforce_policy(&state, &user, &model).await?;

    // `tool_choice` without `tools` is malformed on the OpenAI surface; reject
    // it here, BEFORE session limiter and guardrails, so a doomed request
    // doesn't consume budget or make external calls. Whether `tools` itself is
    // accepted depends on the resolved provider/model, so that check happens
    // after resolution (issue #88).
    validate_tool_choice_requires_tools(&body)?;

    check_session_rate_limit(&state, &body).await?;

    // Pre-request guardrail check
    let guardrail_ctx = crate::guardrails::GuardrailContext {
        messages: body["messages"].clone(),
        model: model.clone(),
        user_id: user.id,
    };
    match state.guardrails.check_request(&guardrail_ctx).await {
        crate::guardrails::GuardrailDecision::Allow => {}
        crate::guardrails::GuardrailDecision::Block { reason } => {
            return Err(ApiError::PolicyDenied { reason, status: 400 });
        }
        crate::guardrails::GuardrailDecision::Replace { .. } => {
            // Replace on request is not supported; treat as Allow
        }
    }

    // Inject per-key metadata for pipeline hooks before running them
    let mut body = body;
    let session_window = user.session_window_secs.unwrap_or(28800);
    if let Some(obj) = body.as_object_mut() {
        obj.insert("_mr_session_window_secs".to_string(), serde_json::json!(session_window));
    }
    let body = body;

    // Run pre_request pipeline hooks (may mutate body)
    let body = crate::hooks::pipeline::run_pre_request(
        &state.settings.hooks.pipeline,
        &state.db,
        body,
    )
    .await
    .map_err(|_| ApiError::Internal)?;

    // Load balancer pools, then session stickiness. A bound request never
    // consults the pool and neither reads nor writes an affinity pin: the
    // variant already fixed the model.
    let (provider_name, canonical_model) = state
        .router
        .for_chat(resolve_provider_and_model(&state, binding.is_some() || pinned, &model)?);
    let session_for_affinity = body["session_id"].as_str().filter(|_| binding.is_none() && !pinned);
    let (provider_name, canonical_model) = apply_session_affinity(
        &state,
        &headers,
        session_for_affinity,
        provider_name,
        canonical_model,
    ).await;

    // Operator disable gate (issue #5). Checked before the cache, the circuit
    // breaker and any provider dispatch, so a disabled model or provider is
    // never called and the caller gets a 403 naming the reason rather than a
    // provider error or a silent reroute.
    state
        .router
        .check_available(&provider_name, &canonical_model)?;

    // Tools capability gate (issue #88): reject only when the resolved
    // adapter cannot forward tools.
    ensure_tools_supported(&state, &body, &provider_name, &canonical_model)?;
    // A structured-output request is forwarded where the adapter accepts it and
    // reported as dropped elsewhere; only a malformed one is refused here.
    ensure_response_format_valid(&body)?;

    let span = tracing::Span::current();
    span.record("model", canonical_model.as_str());
    span.record("provider", provider_name.as_str());
    span.record("streaming", stream);

    // ── Response cache ───────────────────────────────────────────────────────
    // Eligibility is conservative (see `router::cache`): nondeterministic
    // sampling is never served from cache, and neither is a bound request — a
    // cached answer says nothing about the pinned model. Streamed and plain
    // requests share entries; `stream` is not part of the key. The caller's
    // `x-modelrouter-cache` header can widen or narrow that per request.
    let cache_plan = if !pinned && state.policy.cache_enabled(&user, &canonical_model) {
        state
            .response_cache
            .completion_plan(cache_directives.mode, &body)
    } else {
        crate::router::cache::CachePlan::Skip
    };
    // Every call is fingerprinted, cached or not: the ledger row carries it so
    // repeated requests can be reported. When the plan stores, it is the key.
    let request_fingerprint = crate::router::cache::completion_cache_key(&canonical_model, &body);
    let cache_key = cache_plan.store().then(|| request_fingerprint.clone());

    if let (true, Some(key)) = (cache_plan.lookup(), cache_key.as_ref()) {
        if let Some(response) = try_serve_cached_completion(
            &state,
            key,
            &model,
            &requested_model,
            received,
            &canonical_model,
            &provider_name,
            &user,
            &attribution,
            &body,
            skip_log,
            &cache_directives,
        )
        .await
        {
            return Ok(response);
        }
    }

    // Tier timeouts key on the caller's name: a pinned request still asked
    // for `deep` and gets deep's timeout, not the default one.
    let timeout_name = if pinned { &requested_model } else { &model };
    let mut norm_req = build_normalized_request(
        &body,
        canonical_model.clone(),
        timeout_name,
        &state.settings.model_capabilities,
        state.router.learned_capabilities(),
    );
    norm_req.session_scope = Some(crate::providers::adapter::SessionScope {
        user_id: user.id,
        project: attribution.project_or(user.api_key_project.clone()),
    });
    let norm_req = norm_req;

    let request_id = format!("chatcmpl-mr-{}", uuid::Uuid::new_v4());
    let start = Instant::now();

    if stream {
        if state.circuit_breaker.is_open(&provider_name) {
            tracing::warn!(provider = provider_name.as_str(), "circuit breaker open, skipping provider");
            let pseudo_err = anyhow::anyhow!("circuit breaker open for {}", provider_name);
            return Err(ApiError::ProviderError(pseudo_err));
        }
        let adapter = state
            .provider_registry
            .get(&provider_name)
            .map_err(ApiError::ProviderError)?;
        note_learned_temperature_strip(&state, &body, &norm_req);
        let mut upstream = UpstreamCall::start(
            &request_id,
            attribution.correlation_id.as_deref(),
            &provider_name,
            &canonical_model,
            true,
        );
        let first_try = adapter.stream(&norm_req).await;
        let stream_result = match first_try {
            Err(e) => match crate::router::model_capabilities::temperature_rejection_retry(&norm_req, &e) {
                Some(retry) => {
                    crate::router::learned_capabilities::record_temperature_rejection(
                        state.router.learned_capabilities(),
                        &*state.db,
                        &norm_req.model,
                        &e,
                    )
                    .await;
                    adapter.stream(&retry).await
                }
                None => Err(e),
            },
            ok => ok,
        };
        let sse_stream = stream_result.map_err(|e| {
            upstream.finish("failed", Some(&e.to_string()));
            state
                .circuit_breaker
                .record_provider_failure(&provider_name, &e);
            ApiError::ProviderError(e)
        })?;
        upstream.headers();
        let sse_stream: crate::providers::adapter::SseStream =
            Box::pin(LifecycleStream::new(sse_stream, upstream));
        state.circuit_breaker.record_success(&provider_name);
        let settings = completion_settings(adapter.effective_settings(&norm_req), &norm_req, &body);

        let messages_json = serde_json::to_string(
            &body["messages"].as_array().cloned().unwrap_or_default(),
        )
        .unwrap_or_default();

        // The streaming path has no fallback loop, so the resolved pair is
        // also the pair that answers.
        let logged_stream = log_streaming_request(
            sse_stream,
            StreamLogCtx {
                state: state.clone(),
                user_id: user.id,
                api_key_id: user.api_key_id,
                user_project: attribution.project_or(user.api_key_project.clone()),
                user_name: user.name.clone(),
                request_id: request_id.clone(),
                received,
                requested_model: requested_model.clone(),
                settings,
                model: logged_model.clone(),
                canonical_model: canonical_model.clone(),
                provider: provider_name.clone(),
                messages_json,
                start,
                write_prompt,
                storage: effective_storage,
                attribution: attribution.clone(),
                experiment_id,
                experiment_variant,
                cache_key,
                cache_directives: cache_directives.clone(),
                request_fingerprint: request_fingerprint.clone(),
                readiness: readiness.clone(),
            },
        );

        let mut response = streaming_response(Box::pin(logged_stream), request_id).into_response();
        if let Some(outcome) = cache_plan.miss_header() {
            response
                .headers_mut()
                .insert(CACHE_HEADER, axum::http::HeaderValue::from_static(outcome));
        }
        return Ok(response);
    }

    let ProviderCallOutcome {
        result,
        provider: current_provider,
        model: current_model,
        attempts,
        fallbacks,
        provider_ms,
        settings,
    } = complete_with_retry_and_fallback(
        &state,
        &user,
        &body,
        pinned,
        provider_name.clone(),
        canonical_model.clone(),
        &model,
        norm_req.session_scope.clone(),
        &request_id,
        attribution.correlation_id.as_deref(),
    )
    .await?;

    // Post-response guardrail check (non-streaming only)
    let result = match state.guardrails.check_response(&guardrail_ctx, &result.content).await {
        crate::guardrails::GuardrailDecision::Allow => result,
        crate::guardrails::GuardrailDecision::Block { reason } => {
            return Err(ApiError::PolicyDenied { reason, status: 400 });
        }
        crate::guardrails::GuardrailDecision::Replace { content } => {
            let mut r = result;
            r.content = content;
            r
        }
    };

    // From here on `current_model`/`current_provider` are the pair that
    // actually answered. After a fallback they differ from what was first
    // resolved, and pricing, the prompt and ledger rows and the response's
    // `model` must all name the answering model — a row priced at the primary's
    // rate for tokens the fallback produced misstates spend.
    let latency_ms = start.elapsed().as_millis() as i64;
    let cost = state.cost_calc.calculate_result(&current_model, &result);
    let no_cache_cost = state.cost_calc.calculate_result_no_cache(&current_model, &result);
    let priced = state.cost_calc.has_price(&current_model);

    span.record("cost.usd", cost);
    span.record("tokens.prompt", result.prompt_tokens as u64);
    // Re-recorded so a fallback shows in the trace as well as the rows.
    span.record("model", current_model.as_str());
    span.record("provider", current_provider.as_str());

    record_success_metrics(&state, &current_model, &current_provider, user.id, &result, cost, latency_ms);

    // Store result in cache for future requests. `cost` rides along so a later
    // hit can report what it saved.
    if let Some(key) = cache_key {
        state
            .response_cache
            .put_completion(&key, &canonical_model, &result, cost, &cache_directives)
            .await;
    }

    // The ledger insert finishes before this response is returned, so a crash
    // after the client has the body cannot lose the row. `meta` carries the
    // same figures the ledger write records.
    let meta = RouterMeta {
        requested_model,
        model: current_model.clone(),
        provider: current_provider.clone(),
        settings,
        tokens: Some(completion_tokens(&result)),
        results: None,
        cost: CallCost::spent(cost)
            .with_no_cache_cost(no_cache_cost)
            .priced_if(priced),
        timing: TimingMeta {
            total_ms: received.elapsed().as_millis() as i64,
            latency_ms,
            provider_ms: Some(provider_ms),
            ttft_ms: result.ttft_ms,
            attempts: attempts.max(1),
            fallbacks,
        },
    };
    write_completion_logging(CompletionLogCtx {
        state: state.clone(),
        user_id: user.id,
        api_key_id: user.api_key_id,
        user_project: attribution.project_or(user.api_key_project.clone()),
        user_name: user.name.clone(),
        model: logged_model.clone(),
        canonical_model: current_model.clone(),
        provider: current_provider.clone(),
        messages_json: serde_json::to_string(
            &body["messages"].as_array().cloned().unwrap_or_default(),
        )
        .unwrap_or_default(),
        response: result.content.clone(),
        finish_reason: result.finish_reason.clone(),
        prompt_tokens: result.prompt_tokens,
        completion_tokens: result.completion_tokens,
        cache_read_tokens: result.cache_read_tokens,
        cache_write_tokens: result.cache_write_tokens,
        ttft_ms: result.ttft_ms,
        attempts: attempts.max(1),
        cost,
        latency_ms,
        write_prompt,
        skip_log,
        effective_storage,
        attribution_correlation_id: attribution.correlation_id.clone(),
        attribution_tags: attribution.tags_json(),
        experiment_id,
        experiment_variant: experiment_variant.clone(),
        request_fingerprint: request_fingerprint.clone(),
        tokens_estimated: result.tokens_estimated,
    })
    .await;

    let mut response = Json(build_openai_response(request_id, &result, &meta)).into_response();
    // No header when the cache was not involved: that is a plain response,
    // not a miss.
    if let Some(outcome) = cache_plan.miss_header() {
        response
            .headers_mut()
            .insert(CACHE_HEADER, axum::http::HeaderValue::from_static(outcome));
    }
    Ok(response)
}

/// Response header telling callers whether the body came from the router
/// cache: `HIT`, `MISS`, `BYPASS` or `REFRESH`. Also the request header that
/// selects the cache mode.
pub const CACHE_HEADER: &str = crate::router::cache::request::MODE_HEADER;

/// Fire `on_request_received` lifecycle hooks.
fn fire_request_received_hooks(state: &AppState, user_name: &str, model: &str, body: &Value) {
    for hook in &state.settings.hooks.lifecycle {
        if hook.event == "on_request_received" {
            let payload = crate::hooks::lifecycle::request_received_payload(
                user_name,
                model,
                body["messages"].as_array().map(|m| m.len()).unwrap_or(0),
            );
            crate::hooks::lifecycle::fire(hook, payload);
        }
    }
}

/// Policy gate. Allow returns the concurrency permit to hold for the request's
/// lifetime (when a cap applies); Deny fires the budget hooks and denial
/// metrics and returns the error.
async fn enforce_policy(
    state: &AppState,
    user: &crate::db::models::User,
    model: &str,
) -> Result<Option<crate::router::concurrency::ConcurrencyPermit>, ApiError> {
    let policy_result = state
        .policy
        .check(user, model)
        .instrument(tracing::info_span!("modelrouter.policy_check"))
        .await
        .map_err(|_| ApiError::Internal)?;
    match policy_result {
        PolicyDecision::Allow { max_concurrent } => match max_concurrent {
            Some(max) => match state.concurrency.try_acquire(user.id, max).await {
                Some(permit) => Ok(Some(permit)),
                None => Err(ApiError::PolicyDenied {
                    reason: "concurrent request limit exceeded".to_string(),
                    status: 429,
                }),
            },
            None => Ok(None),
        },
        PolicyDecision::Deny {
            reason,
            status,
            budget_context,
        } => {
            // Only fire on_budget_exceeded if this is actually a budget denial (has budget context)
            if budget_context.is_some() {
                for hook in &state.settings.hooks.lifecycle {
                    if hook.event == "on_budget_exceeded" {
                        let ctx = budget_context.as_ref();
                        let payload = crate::hooks::lifecycle::budget_exceeded_payload(
                            &user.name,
                            model,
                            ctx.map(|c| c.limit_usd).unwrap_or(0.0),
                            ctx.map(|c| c.spent_usd).unwrap_or(0.0),
                            ctx.map(|c| c.window.as_str()).unwrap_or("unknown"),
                        );
                        crate::hooks::lifecycle::fire(hook, payload);
                    }
                }
            }
            #[cfg(feature = "otel")]
            {
                let metric_reason = match reason.as_str() {
                    r if r.contains("budget") => "budget",
                    r if r.contains("rate") => "rate_limit",
                    _ => "model_denied",
                };
                crate::telemetry::metrics::record_request(
                    model,
                    &state.router.resolve(model).0,
                    "policy_denied",
                );
                crate::telemetry::metrics::record_policy_denied(metric_reason);
            }
            Err(ApiError::PolicyDenied { reason, status })
        }
    }
}

/// Session rate limit: estimated from message content length when present.
async fn check_session_rate_limit(state: &AppState, body: &Value) -> Result<(), ApiError> {
    if let Some(session_id) = body["session_id"].as_str() {
        let estimated_tokens = body["messages"]
            .as_array()
            .map(|m| {
                m.iter()
                    .map(|msg| {
                        msg["content"].as_str().map(|s| (s.len() / 4) as u32).unwrap_or(50)
                    })
                    .sum::<u32>()
            })
            .unwrap_or(100);
        if !state.session_limiter.check_and_record(session_id, estimated_tokens).await {
            return Err(ApiError::PolicyDenied {
                reason: "session rate limit exceeded".to_string(),
                status: 429,
            });
        }
    }
    Ok(())
}

/// Resolve `model` through the load balancer (named pools) or the router.
/// Operator-disabled pool entries are skipped when selecting (issue #5). A
/// bound request never consults the pool: a pool picks per request, and an
/// experiment must pin one concrete model.
/// The name a request routes with, and whether it is pinned.
pub(crate) struct RoutedName {
    pub model: String,
    /// True under an experiment binding or a scoped override: the model is
    /// fixed, so the adaptive layers (complexity downgrade, load balancer,
    /// session affinity, response cache, fallback) stand aside.
    pub pinned: bool,
    /// Request parameters a scoped override sets, if any.
    pub params: Option<serde_json::Map<String, Value>>,
}

/// Resolve the requested name: an experiment variant's overlay first, then a
/// scoped override for the request's attribution tags, then the ordinary
/// path (complexity downgrade, then aliases).
pub(crate) fn route_requested_name(
    state: &AppState,
    binding: Option<&crate::router::experiments::Binding>,
    attribution: &crate::api::attribution::Attribution,
    requested_model: &str,
    messages: &[Value],
) -> RoutedName {
    if let Some(b) = binding {
        if let Some(target) = b.overlay.get(requested_model) {
            tracing::info!(
                experiment_id = b.experiment_id,
                variant = b.variant.as_str(),
                requested_model,
                model = target.as_str(),
                "request bound to experiment variant"
            );
            return RoutedName { model: target.clone(), pinned: true, params: None };
        }
    }
    let scoped = state
        .router
        .scoped_aliases()
        .target_for(&attribution.tags, requested_model, chrono::Utc::now().timestamp());
    if let Some(s) = scoped {
        let model = s.expression();
        tracing::info!(
            tag_key = s.tag_key.as_str(),
            tag_value = s.tag_value.as_str(),
            requested_model,
            model = model.as_str(),
            "request routed by scoped alias override"
        );
        let params = (!s.params.is_empty()).then_some(s.params);
        return RoutedName { model, pinned: true, params };
    }
    if binding.is_some() {
        // A name the overlay does not map routes as usual (and is still
        // stamped), but is never downgraded.
        return RoutedName { model: requested_model.to_string(), pinned: true, params: None };
    }
    RoutedName {
        model: state.complexity_router.maybe_downgrade(requested_model, messages),
        pinned: false,
        params: None,
    }
}

fn resolve_provider_and_model(
    state: &AppState,
    bound: bool,
    model: &str,
) -> Result<(String, String), ApiError> {
    let lb_choice = if bound {
        None
    } else {
        state
            .load_balancer
            .resolve_available(model, |p, m| state.router.is_available(p, m))
    };
    if let Some((lb_provider, lb_model)) = lb_choice {
        tracing::info!(
            pool = model,
            provider = lb_provider.as_str(),
            routed_model = lb_model.as_str(),
            "load balancer selected provider"
        );
        Ok((lb_provider, lb_model))
    } else if bound && state.load_balancer.is_pool(model) {
        Err(ApiError::InvalidRequest(format!(
            "'{model}' is a load balancer pool; experiments must pin a concrete provider/model"
        )))
    } else if state.load_balancer.is_pool(model) {
        // A pool exists but every member is disabled — say so rather than
        // silently falling through to the default model.
        Err(ApiError::Disabled(format!(
            "every model in load balancer pool '{model}' has been disabled by an administrator"
        )))
    } else {
        crate::api::routes::guard_model_substitution(state, model)?;
        Ok(state.router.resolve(model))
    }
}

/// Session stickiness — pin this session to the resolved provider. Callers
/// pass `session_id = None` for a bound request: the variant already fixed
/// the model, and a pin left behind would steer the session's unbound
/// requests to it.
async fn apply_session_affinity(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    session_id: Option<&str>,
    provider_name: String,
    canonical_model: String,
) -> (String, String) {
    let Some(session_id) = session_id else {
        return (provider_name, canonical_model);
    };
    use crate::router::session_affinity::resolve_with_pin;
    let pin = if should_skip_affinity(headers) {
        None
    } else {
        state.session_affinity.get(session_id).await
    };
    let (pinned_provider, pinned_model, should_update) =
        resolve_with_pin(pin.as_ref(), &provider_name, &canonical_model);
    if should_update {
        state
            .session_affinity
            .set(session_id, &pinned_provider, &pinned_model)
            .await;
    }
    (pinned_provider, pinned_model)
}

/// Serve the request from the response cache if it holds an entry for `key`.
/// Returns the finished response (metered as a saving via `record_cache_hit`)
/// or `None` on a miss.
#[allow(clippy::too_many_arguments)]
async fn try_serve_cached_completion(
    state: &AppState,
    key: &str,
    request_model: &str,
    caller_model: &str,
    received: Instant,
    canonical_model: &str,
    provider_name: &str,
    user: &crate::db::models::User,
    attribution: &crate::api::attribution::Attribution,
    body: &Value,
    skip_log: bool,
    directives: &crate::router::cache::CacheDirectives,
) -> Option<Response> {
    let cached = state
        .response_cache
        .get_completion(key, canonical_model, directives)
        .await?;
    let stream = body["stream"].as_bool().unwrap_or(false);
    tracing::info!(
        cache_key = key,
        model = canonical_model,
        streamed = stream,
        "response cache hit"
    );
    // What the call would have cost. Recorded as a saving, not as spend.
    let avoided_cost = state.cost_calc.calculate_result(canonical_model, &cached);
    let no_cache_cost = state.cost_calc.calculate_result_no_cache(canonical_model, &cached);
    record_cache_hit(
        state,
        CacheHitCtx {
            user_id: user.id,
            api_key_id: user.api_key_id,
            user_project: attribution.project_or(user.api_key_project.clone()),
            request_model: request_model.to_string(),
            canonical_model: canonical_model.to_string(),
            provider: provider_name.to_string(),
            messages_json: serde_json::to_string(
                &body["messages"].as_array().cloned().unwrap_or_default(),
            )
            .unwrap_or_default(),
            avoided_cost,
            skip_log,
            attribution: attribution.clone(),
            request_fingerprint: Some(key.to_string()),
        },
        &cached,
    )
    .await;
    let request_id = format!("chatcmpl-mr-{}", uuid::Uuid::new_v4());
    // No provider was called; the settings are those the cached answer's
    // request resolved to (the cache key covers the request parameters).
    let norm_req = build_normalized_request(
        body,
        canonical_model.to_string(),
        request_model,
        &state.settings.model_capabilities,
        state.router.learned_capabilities(),
    );
    let settings = match state.provider_registry.get(provider_name) {
        Ok(adapter) => completion_settings(adapter.effective_settings(&norm_req), &norm_req, body),
        Err(_) => Value::Null,
    };
    // The ledger row for a hit is `cost_usd = 0` with the avoided cost in
    // `saved_usd` (`create_cache_hit`), latency 0, no TTFT, no attempts; the
    // response reports exactly that.
    let meta = RouterMeta {
        requested_model: caller_model.to_string(),
        model: canonical_model.to_string(),
        provider: provider_name.to_string(),
        settings,
        tokens: Some(completion_tokens(&cached)),
        results: None,
        cost: CallCost::cache_hit(avoided_cost).with_no_cache_cost(no_cache_cost).priced_if(state.cost_calc.has_price(canonical_model)),
        timing: TimingMeta {
            total_ms: received.elapsed().as_millis() as i64,
            latency_ms: 0,
            provider_ms: None,
            ttft_ms: None,
            attempts: 0,
            fallbacks: 0,
        },
    };
    let mut response = if stream {
        streaming_response(
            replay_completion_stream(&request_id, &cached, &meta),
            request_id,
        )
        .into_response()
    } else {
        Json(build_openai_response(request_id, &cached, &meta)).into_response()
    };
    response
        .headers_mut()
        .insert(CACHE_HEADER, axum::http::HeaderValue::from_static("HIT"));
    Some(response)
}

/// A cached completion as the SSE a live stream would have sent: the answer,
/// the router's usage-and-cost chunk, then `[DONE]`.
fn replay_completion_stream(
    request_id: &str,
    cached: &crate::providers::adapter::CompletionResult,
    meta: &RouterMeta,
) -> crate::providers::adapter::SseStream {
    let created = chrono::Utc::now().timestamp();
    let mut sse: String =
        crate::router::cache::stream::chat_replay_chunks(cached, request_id, &meta.model, created)
            .iter()
            .map(|chunk| format!("data: {chunk}\n\n"))
            .collect();
    sse.push_str(&cost_chunk_event(request_id, meta));
    sse.push_str("data: [DONE]\n\n");
    Box::pin(futures::stream::once(
        async move { Ok(bytes::Bytes::from(sse)) },
    ))
}

/// What `complete_with_retry_and_fallback` settled on: the completion plus the
/// provider/model pair that actually answered (after any fallback hops) and
/// how many provider calls it took.
struct ProviderCallOutcome {
    result: crate::providers::adapter::CompletionResult,
    provider: String,
    model: String,
    /// Provider calls made for this request: first try, backoff retries and
    /// failover hops that reached a provider all count; a circuit-breaker skip
    /// does not (no provider was called). 1 = first-try success.
    attempts: i64,
    /// Hops along the fallback chain to a different model.
    fallbacks: i64,
    /// Duration of the provider call that produced `result`.
    provider_ms: i64,
    /// `x_router.settings` for the answering dispatch.
    settings: Value,
}

/// Call the provider with backoff retries, walking the fallback chain on
/// non-retryable failures. No fallback for a bound request: the pinned model
/// failing is the experiment's result, and a substitute answering would be
/// recorded against the variant that did not answer.
async fn complete_with_retry_and_fallback(
    state: &AppState,
    user: &crate::db::models::User,
    body: &Value,
    bound: bool,
    provider_name: String,
    canonical_model: String,
    requested_model: &str,
    scope: Option<crate::providers::adapter::SessionScope>,
    request_id: &str,
    correlation_id: Option<&str>,
) -> Result<ProviderCallOutcome, ApiError> {
    let retry_policy = crate::router::retry::RetryPolicy::from_config(&state.settings.retry);
    let mut current_model = canonical_model;
    let mut current_provider = provider_name;
    let mut attempts: i64 = 0;
    let mut fallbacks: i64 = 0;
    // A tools request must never fall back onto an adapter that would drop
    // the tools (issue #88): the substitute would answer in prose.
    let require_tools = request_has_tools(body);
    let (result, provider_ms, settings) = loop {
        if state.circuit_breaker.is_open(&current_provider) {
            tracing::warn!(provider = current_provider.as_str(), "circuit breaker open, skipping provider");
            let pseudo_err = anyhow::anyhow!("circuit breaker open for {}", current_provider);
            if bound {
                return Err(ApiError::ProviderError(pseudo_err));
            }
            match next_available_fallback_with_policy(state, user, &current_model, require_tools).await {
                Some((next_provider, next_canonical)) => {
                    current_model = next_canonical;
                    current_provider = next_provider;
                    fallbacks += 1;
                    continue;
                }
                None => {
                    return Err(ApiError::ProviderError(pseudo_err));
                }
            }
        }
        let adapter = state
            .provider_registry
            .get(&current_provider)
            .map_err(ApiError::ProviderError)?;
        let call_result = call_with_backoff(
            &retry_policy,
            &mut attempts,
            &current_provider,
            || {
                let mut req = build_normalized_request(
                    body,
                    current_model.clone(),
                    requested_model,
                    &state.settings.model_capabilities,
                    state.router.learned_capabilities(),
                );
                req.session_scope = scope.clone();
                note_learned_temperature_strip(state, body, &req);
                let adapter = adapter.clone();
                let router = state.router.clone();
                let db = state.db.clone();
                // A non-streamed response's headers arrive with its body, so
                // only start and finish are logged.
                let mut upstream =
                    UpstreamCall::start(request_id, correlation_id, &current_provider, &current_model, false);
                async move {
                    let learned = router.learned_capabilities();
                    let outcome = match adapter.complete(&req).await {
                        Err(e) => match crate::router::model_capabilities::temperature_rejection_retry(&req, &e) {
                            Some(retry) => {
                                crate::router::learned_capabilities::record_temperature_rejection(
                                    learned, &*db, &req.model, &e,
                                )
                                .await;
                                adapter.complete(&retry).await
                            }
                            None => Err(e),
                        },
                        ok => ok,
                    };
                    match &outcome {
                        Ok(_) => upstream.finish("completed", None),
                        Err(e) => upstream.finish("failed", Some(&e.to_string())),
                    }
                    outcome
                }
                .instrument(tracing::info_span!(
                    "modelrouter.provider_call",
                    "provider.name" = current_provider.as_str()
                ))
            },
        )
        .await;
        match call_result {
            Ok((r, provider_ms)) => {
                state.circuit_breaker.record_success(&current_provider);
                let req = build_normalized_request(
                    body,
                    current_model.clone(),
                    requested_model,
                    &state.settings.model_capabilities,
                    state.router.learned_capabilities(),
                );
                let settings = completion_settings(adapter.effective_settings(&req), &req, body);
                break (r, provider_ms, settings);
            }
            Err(e) => {
                state
                    .circuit_breaker
                    .record_provider_failure(&current_provider, &e);
                tracing::warn!(
                    model = current_model.as_str(),
                    provider = current_provider.as_str(),
                    error = %e,
                    "Provider call failed, checking fallback chain"
                );
                if bound {
                    return Err(ApiError::ProviderError(e));
                }
                match next_available_fallback_with_policy(state, user, &current_model, require_tools).await {
                    Some((next_provider, next_canonical)) => {
                        current_model = next_canonical;
                        current_provider = next_provider;
                        fallbacks += 1;
                        tracing::info!(fallback_model = current_model.as_str(), "Retrying with fallback");
                    }
                    None => {
                        return Err(ApiError::ProviderError(e));
                    }
                }
            }
        }
    };
    Ok(ProviderCallOutcome {
        result,
        provider: current_provider,
        model: current_model,
        attempts,
        fallbacks,
        provider_ms,
        settings,
    })
}

/// One provider's retry loop: call, classify the error, back off and retry
/// while the policy allows. Each call made increments `attempts`. Returns the
/// result with the successful call's own duration in ms.
async fn call_with_backoff<F, Fut>(
    retry_policy: &crate::router::retry::RetryPolicy,
    attempts: &mut i64,
    provider: &str,
    mut call: F,
) -> anyhow::Result<(crate::providers::adapter::CompletionResult, i64)>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<crate::providers::adapter::CompletionResult>>,
{
    let mut retry_attempt = 0u32;
    loop {
        *attempts += 1;
        // Timed per call: the successful call's duration is `provider_ms`.
        let called = Instant::now();
        match call().await {
            Ok(r) => return Ok((r, called.elapsed().as_millis() as i64)),
            Err(e) => {
                let err_str = e.to_string();
                let retryable = crate::router::retry::RetryableError::classify_error(&e);
                if retry_policy.should_retry(retry_attempt, &retryable) {
                    let delay = retry_policy.delay_ms(retry_attempt);
                    tracing::warn!(
                        attempt = retry_attempt,
                        delay_ms = delay,
                        provider = provider,
                        error = %err_str,
                        "provider error, retrying with backoff"
                    );
                    tokio::time::sleep(tokio::time::Duration::from_millis(delay)).await;
                    retry_attempt += 1;
                    continue;
                }
                return Err(e);
            }
        }
    }
}

/// Success-path metric recording for the non-streaming completion.
#[allow(unused_variables)]
fn record_success_metrics(
    state: &AppState,
    model: &str,
    provider: &str,
    user_id: i64,
    result: &crate::providers::adapter::CompletionResult,
    cost: f64,
    latency_ms: i64,
) {
    #[cfg(feature = "otel")]
    {
        crate::telemetry::metrics::record_request(model, provider, "ok");
        crate::telemetry::metrics::record_tokens(
            model,
            provider,
            result.prompt_tokens,
            result.completion_tokens,
        );
        crate::telemetry::metrics::record_cost(model, provider, user_id, cost);
        crate::telemetry::metrics::record_duration(model, provider, false, latency_ms as f64);
    }

    #[cfg(feature = "prometheus")]
    if let Some(ref metrics) = state.app_metrics {
        metrics.record_request(model, provider, "ok");
        metrics.record_tokens(model, provider, result.prompt_tokens, result.completion_tokens);
        metrics.record_cost(model, provider, cost);
    }
}

/// Everything the completion ledger write needs, owned. The handler awaits
/// the write before it returns the response.
struct CompletionLogCtx {
    state: AppState,
    user_id: i64,
    api_key_id: Option<i64>,
    user_project: Option<String>,
    user_name: String,
    /// What the rows record as the request model (the caller's name under a binding).
    model: String,
    canonical_model: String,
    provider: String,
    messages_json: String,
    response: String,
    finish_reason: String,
    prompt_tokens: u32,
    completion_tokens: u32,
    cache_read_tokens: u32,
    cache_write_tokens: u32,
    ttft_ms: Option<i64>,
    attempts: i64,
    cost: f64,
    latency_ms: i64,
    /// See `write_prompt` in the handler: the prompt-row gate, with a
    /// retaining experiment already folded in.
    write_prompt: bool,
    skip_log: bool,
    /// The policy the prompt row is redacted under (content storage forced on
    /// for a retaining binding), fixed at request time.
    effective_storage: StorageConfig,
    attribution_correlation_id: Option<String>,
    attribution_tags: String,
    experiment_id: Option<i64>,
    experiment_variant: Option<String>,
    request_fingerprint: String,
    /// The counts are an estimate rather than the provider's report.
    tokens_estimated: bool,
}

/// Write the prompt row and the cost-ledger row before the response is
/// returned. The prompt row is written when `write_prompt` is set; the
/// ledger row is always written. Callback egress is skipped when `skip_log`.
async fn write_completion_logging(ctx: CompletionLogCtx) {
    use crate::api::ledger::record_usage;
    use crate::db::repositories::prompts::PromptRepository;

    let ledger_row = |prompt_id: Option<i64>| NewCostLedgerEntry {
        user_id: ctx.user_id,
        prompt_id,
        model: ctx.canonical_model.clone(),
        provider: ctx.provider.clone(),
        project: ctx.user_project.clone(),
        tokens_in: ctx.prompt_tokens as i64,
        tokens_out: ctx.completion_tokens as i64,
        cost_usd: ctx.cost,
        api_key_id: ctx.api_key_id,
        attribution_correlation_id: ctx.attribution_correlation_id.clone(),
        attribution_tags: ctx.attribution_tags.clone(),
        experiment_id: ctx.experiment_id,
        experiment_variant: ctx.experiment_variant.clone(),
        call_kind: crate::db::models::CallKind::Chat,
        tokens_estimated: ctx.tokens_estimated,
        cache_read_tokens: ctx.cache_read_tokens as i64,
        cache_write_tokens: ctx.cache_write_tokens as i64,
        request_fingerprint: Some(ctx.request_fingerprint.clone()),
    };

    if ctx.write_prompt {
        let mut prompt = NewPrompt {
            user_id: ctx.user_id,
            session_id: None,
            request_model: ctx.model.clone(),
            routed_model: ctx.canonical_model.clone(),
            provider: ctx.provider.clone(),
            messages: ctx.messages_json.clone(),
            response: Some(ctx.response.clone()),
            finish_reason: Some(ctx.finish_reason.clone()),
            prompt_tokens: ctx.prompt_tokens as i64,
            completion_tokens: ctx.completion_tokens as i64,
            cache_read_tokens: ctx.cache_read_tokens as i64,
            cache_write_tokens: ctx.cache_write_tokens as i64,
            cost_usd: ctx.cost,
            latency_ms: Some(ctx.latency_ms),
            ttft_ms: ctx.ttft_ms,
            attempts: Some(ctx.attempts),
            tags: "[]".to_string(),
            project: ctx.user_project.clone(),
            attribution_correlation_id: ctx.attribution_correlation_id.clone(),
            attribution_tags: ctx.attribution_tags.clone(),
            experiment_id: ctx.experiment_id,
            experiment_variant: ctx.experiment_variant.clone(),
            call_kind: crate::db::models::CallKind::Chat,
        };
        crate::db::prompt_store::redact_prompt_content(&ctx.effective_storage, &mut prompt);
        match PromptRepository::create(&*ctx.state.prompt_db, prompt).await {
            Ok(saved_prompt) => {
                if let Err(e) = record_usage(
                    &*ctx.state.db,
                    &ctx.state.callbacks,
                    ledger_row(Some(saved_prompt.id)),
                )
                .await
                {
                    tracing::error!("Failed to record cost: {}", e);
                }
                // A row written only because a retaining experiment asked
                // for it does not open the operator's egress gate.
                if !ctx.skip_log {
                    let mut event = crate::callbacks::CallbackEvent {
                        trace_id: format!("{}", saved_prompt.id),
                        user_id: ctx.user_id,
                        model: ctx.canonical_model.clone(),
                        provider: ctx.provider.clone(),
                        input: serde_json::from_str(&ctx.messages_json)
                            .unwrap_or(serde_json::Value::Null),
                        output: ctx.response.clone(),
                        prompt_tokens: ctx.prompt_tokens,
                        completion_tokens: ctx.completion_tokens,
                        cost_usd: ctx.cost,
                        latency_ms: ctx.latency_ms,
                    };
                    // The row above was redacted; the egress must be too (issue #53).
                    crate::db::prompt_store::redact_callback_content(
                        &ctx.state.storage.load(),
                        &mut event,
                    );
                    ctx.state.callbacks.dispatch(event);
                }
            }
            Err(e) => tracing::error!("Failed to record prompt: {}", e),
        }
    } else {
        // Skip logging but still record cost for budget enforcement
        if let Err(e) = record_usage(&*ctx.state.db, &ctx.state.callbacks, ledger_row(None)).await {
            tracing::error!("Failed to record cost: {}", e);
        }
    }

    // Fire on_response_sent lifecycle hooks
    for hook in &ctx.state.settings.hooks.lifecycle {
        if hook.event == "on_response_sent" {
            let payload = crate::hooks::lifecycle::response_sent_payload(
                &ctx.user_name,
                &ctx.model,
                &ctx.canonical_model,
                ctx.cost,
                ctx.latency_ms,
            );
            crate::hooks::lifecycle::fire(hook, payload);
        }
    }
}

/// Everything needed to meter a cache hit, gathered at the call site so the
/// spawned task borrows nothing.
pub(crate) struct CacheHitCtx {
    pub(crate) user_id: i64,
    pub(crate) api_key_id: Option<i64>,
    pub(crate) user_project: Option<String>,
    pub(crate) request_model: String,
    pub(crate) canonical_model: String,
    pub(crate) provider: String,
    pub(crate) messages_json: String,
    pub(crate) avoided_cost: f64,
    pub(crate) skip_log: bool,
    pub(crate) attribution: crate::api::attribution::Attribution,
    /// The served entry's cache key, which is the request's fingerprint.
    pub(crate) request_fingerprint: Option<String>,
}

/// Record a cache hit as usage: a prompt row (unless logging is skipped) and a
/// cost-ledger row with `cache_hit = true`, `cost_usd = 0`, and the avoided cost
/// in `saved_usd`. The caller awaits it before the cached response is returned.
/// Next fallback candidate after `current_model` that passes policy model-permission
/// checks and is not operator-disabled. A candidate denied by policy or disabled by
/// an administrator is skipped, not fatal — the chain exists to find a working
/// alternative. Bounded by MAX_FALLBACK_HOPS so a looping chain terminates.
async fn next_available_fallback_with_policy(
    state: &AppState,
    user: &crate::db::models::User,
    current_model: &str,
    require_tools: bool,
) -> Option<(String, String)> {
    const MAX_FALLBACK_HOPS: usize = 16;

    let mut cursor = current_model.to_string();
    for _ in 0..MAX_FALLBACK_HOPS {
        let next_model = state.fallback.next_after(&cursor)?;
        let (next_provider, next_canonical) = state.router.for_chat(state.router.resolve(&next_model));

        // Check operator availability first
        if !state.router.is_available(&next_provider, &next_canonical) {
            tracing::info!(
                skipped_model = next_model.as_str(),
                "fallback candidate is disabled by an administrator, trying the next one"
            );
            cursor = next_model;
            continue;
        }

        // A request carrying tools can only fall back to an adapter that
        // forwards them (issue #88); anything else would silently drop the
        // caller's tools mid-conversation.
        if require_tools {
            let forwards_tools = state
                .provider_registry
                .get(&next_provider)
                .map(|a| a.supports_tools(&next_canonical))
                .unwrap_or(false);
            if !forwards_tools {
                tracing::info!(
                    skipped_model = next_model.as_str(),
                    "fallback candidate does not support tools, trying the next one"
                );
                cursor = next_model;
                continue;
            }
        }

        // Check policy model permissions (no rate-limit increment, no budget sum)
        match state.policy.model_permitted_denial(user, &next_canonical).await {
            Ok(None) => {
                // Permitted
                return Some((next_provider, next_canonical));
            }
            Ok(Some(reason)) => {
                // Policy denies this model for this user — skip it
                tracing::warn!(
                    model = next_canonical.as_str(),
                    user_id = user.id,
                    reason = reason.as_str(),
                    "fallback candidate denied by policy, trying the next one"
                );
                cursor = next_model;
            }
            Err(e) => {
                // Policy engine error — fail closed for this candidate (skip it)
                tracing::warn!(
                    model = next_canonical.as_str(),
                    error = %e,
                    "policy check error for fallback candidate, skipping"
                );
                cursor = next_model;
            }
        }
    }
    None
}

pub(crate) async fn record_cache_hit(
    state: &AppState,
    ctx: CacheHitCtx,
    result: &crate::providers::adapter::CompletionResult,
) {
    use crate::api::ledger::record_cache_hit_usage;
    use crate::db::repositories::prompts::PromptRepository;

    #[cfg(feature = "otel")]
    {
        crate::telemetry::metrics::record_request(&ctx.canonical_model, &ctx.provider, "cache_hit");
    }
    #[cfg(feature = "prometheus")]
    if let Some(ref metrics) = state.app_metrics {
        metrics.record_request(&ctx.canonical_model, &ctx.provider, "cache_hit");
    }

    {
        // `cost_usd` here is the *avoided* cost; `create_cache_hit` writes it to
        // saved_usd and forces cost_usd to zero, so it can never inflate spend.
        let ledger = NewCostLedgerEntry {
            user_id: ctx.user_id,
            prompt_id: None,
            model: ctx.canonical_model.clone(),
            provider: ctx.provider.clone(),
            project: ctx.user_project.clone(),
            tokens_in: result.prompt_tokens as i64,
            tokens_out: result.completion_tokens as i64,
            cost_usd: ctx.avoided_cost,
            api_key_id: ctx.api_key_id,
            attribution_correlation_id: ctx.attribution.correlation_id.clone(),
            attribution_tags: ctx.attribution.tags_json(),
            experiment_id: None,
            experiment_variant: None,
            call_kind: crate::db::models::CallKind::Chat,
            tokens_estimated: result.tokens_estimated,
            cache_read_tokens: result.cache_read_tokens as i64,
            cache_write_tokens: result.cache_write_tokens as i64,
            request_fingerprint: ctx.request_fingerprint.clone(),
        };

        let prompt_id = if ctx.skip_log {
            None
        } else {
            let prompt = NewPrompt {
                user_id: ctx.user_id,
                session_id: None,
                request_model: ctx.request_model.clone(),
                routed_model: ctx.canonical_model.clone(),
                provider: ctx.provider.clone(),
                messages: ctx.messages_json.clone(),
                response: Some(result.content.clone()),
                finish_reason: Some(result.finish_reason.clone()),
                prompt_tokens: result.prompt_tokens as i64,
                completion_tokens: result.completion_tokens as i64,
                cache_read_tokens: result.cache_read_tokens as i64,
                cache_write_tokens: result.cache_write_tokens as i64,
                // Zero: the router paid nothing for this response.
                cost_usd: 0.0,
                latency_ms: Some(0),
                // The cached result carries the *original* call's TTFT, which
                // says nothing about this request. Never persisted on a hit;
                // likewise no attempts — no provider was called.
                ttft_ms: None,
                attempts: None,
                tags: "[]".to_string(),
                project: ctx.user_project.clone(),
                attribution_correlation_id: ctx.attribution.correlation_id.clone(),
                attribution_tags: ctx.attribution.tags_json(),
                experiment_id: None,
                experiment_variant: None,
                call_kind: crate::db::models::CallKind::Chat,
            };
            let mut prompt = prompt;
            crate::db::prompt_store::redact_prompt_content(&state.storage.load(), &mut prompt);
            match PromptRepository::create(&*state.prompt_db, prompt).await {
                Ok(saved) => Some(saved.id),
                Err(e) => {
                    tracing::error!("Failed to record cache-hit prompt: {}", e);
                    None
                }
            }
        };

        let ledger = NewCostLedgerEntry { prompt_id, ..ledger };
        if let Err(e) = record_cache_hit_usage(&*state.db, &state.callbacks, ledger).await {
            tracing::error!("Failed to record cache-hit usage: {}", e);
        }
    }
}

#[derive(Clone)]
struct StreamLogCtx {
    state: AppState,
    /// Id stamped on the cost chunk the router appends to the stream.
    request_id: String,
    /// Request receipt, for `x_router.timing.total_ms`.
    received: Instant,
    /// The model name the caller sent (`x_router.requested_model`).
    requested_model: String,
    /// `x_router.settings` for the dispatch.
    settings: Value,
    user_id: i64,
    api_key_id: Option<i64>,
    user_project: Option<String>,
    user_name: String,
    model: String,
    canonical_model: String,
    provider: String,
    messages_json: String,
    start: Instant,
    /// See `write_prompt` in the handler: the prompt-row gate, with a
    /// retaining experiment already folded in.
    write_prompt: bool,
    /// The policy the prompt row is redacted under (content storage forced on
    /// for a retaining binding), fixed at request time.
    storage: StorageConfig,
    attribution: crate::api::attribution::Attribution,
    experiment_id: Option<i64>,
    experiment_variant: Option<String>,
    /// Response-cache key when the request is cacheable; a stream that
    /// completes cleanly is stored under it.
    cache_key: Option<String>,
    /// The caller's cache directives; they set the stored entry's TTL.
    cache_directives: crate::router::cache::CacheDirectives,
    /// Fingerprint of the request, cached or not; the ledger row carries it.
    request_fingerprint: String,
    /// Drain accounting for a ledger write that outlives the response body.
    readiness: crate::api::readiness::Readiness,
}

/// Usage as the provider reported it inside a streamed chunk (OpenAI shape:
/// `prompt_tokens` is the whole prompt, `cached_tokens` the subset served from
/// the provider's prompt cache).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReportedUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub cached_tokens: u32,
    /// `prompt_tokens_details.cache_creation_tokens`: prompt tokens written to
    /// the provider's prompt cache (Anthropic), also part of `prompt_tokens`.
    pub cache_write_tokens: u32,
    /// `completion_tokens_details.reasoning_tokens`, when reported.
    pub reasoning_tokens: Option<u32>,
    /// The router's own `tokens_estimated` extension: the counts are an
    /// estimate (a stream the router replays from an estimated result).
    pub estimated: bool,
}

/// What one SSE chunk contributed to a stream's accounting.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SseChunkInfo {
    /// Delta text from every `data:` line in the chunk, concatenated.
    pub text: String,
    /// The last `usage` object in the chunk, if any line carried one.
    pub usage: Option<ReportedUsage>,
    /// The last non-null `finish_reason` in the chunk.
    pub finish_reason: Option<String>,
    /// Whether the terminal `[DONE]` marker was in this chunk.
    pub done: bool,
}

/// Read everything the ledger cares about out of one SSE chunk. A chunk may
/// carry several `data:` lines (the terminal chunk usually carries the last
/// delta, the usage-bearing chunk and `[DONE]` together), so every line is
/// examined rather than just the first.
pub fn parse_sse_chunk(chunk: &[u8]) -> SseChunkInfo {
    let mut info = SseChunkInfo::default();
    let Ok(text) = std::str::from_utf8(chunk) else {
        return info;
    };
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        if data.trim() == "[DONE]" {
            info.done = true;
            continue;
        }
        let Ok(json) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        if let Some(content) = json["choices"][0]["delta"]["content"].as_str() {
            info.text.push_str(content);
        }
        if let Some(reason) = json["choices"][0]["finish_reason"].as_str() {
            info.finish_reason = Some(reason.to_string());
        }
        // OpenAI sends `"usage": null` on every chunk but the last when
        // `include_usage` is set; only an object with both counts is usage.
        let usage = &json["usage"];
        if let (Some(prompt), Some(completion)) = (
            usage["prompt_tokens"].as_u64(),
            usage["completion_tokens"].as_u64(),
        ) {
            info.usage = Some(ReportedUsage {
                prompt_tokens: prompt as u32,
                completion_tokens: completion as u32,
                cached_tokens: usage["prompt_tokens_details"]["cached_tokens"]
                    .as_u64()
                    .unwrap_or(0) as u32,
                cache_write_tokens: usage["prompt_tokens_details"]["cache_creation_tokens"]
                    .as_u64()
                    .unwrap_or(0) as u32,
                reasoning_tokens: usage["completion_tokens_details"]["reasoning_tokens"]
                    .as_u64()
                    .map(|n| n as u32),
                estimated: usage["tokens_estimated"] == true,
            });
        }
    }
    info
}

/// Running totals for one stream, folded from each chunk as it passes.
#[derive(Default)]
struct StreamAcc {
    content: String,
    usage: Option<ReportedUsage>,
    finish_reason: Option<String>,
    /// Elapsed time at the first body chunk — the stream's time to first
    /// token, measured from just before the provider dispatch.
    ttft_ms: Option<i64>,
    /// Set once a ledger write has been spawned so the drop guard never writes
    /// a second row for the same stream.
    recorded: bool,
}

/// Token counts and cost settled for one stream, ready to write.
struct StreamSettlement {
    content: String,
    finish_reason: String,
    prompt_tokens: u32,
    completion_tokens: u32,
    cache_read_tokens: u32,
    cache_write_tokens: u32,
    reasoning_tokens: Option<u32>,
    /// True when the provider never reported usage and the counts above are
    /// the character-count estimate.
    tokens_estimated: bool,
    cost: f64,
    /// `cost` with no prompt cache (`CostCalculator::calculate_no_cache`).
    no_cache_cost: f64,
    latency_ms: i64,
    ttft_ms: Option<i64>,
}

/// Owns the accounting for one streamed response and writes it exactly once:
/// when `[DONE]` passes, when the provider errors mid-stream, or — via `Drop` —
/// when the body is dropped before either (the client went away, or the
/// provider closed the connection without a terminal chunk). Before the guard
/// an early end left no ledger row at all, so the tokens already streamed were
/// never charged against any budget.
struct StreamLogger {
    ctx: StreamLogCtx,
    acc: StreamAcc,
    /// Assembles the response for the cache; `None` when the request is not
    /// cacheable or the stream broke.
    capture: Option<crate::router::cache::stream::ChatStreamCapture>,
}

impl StreamLogger {
    fn observe(&mut self, chunk_result: anyhow::Result<bytes::Bytes>) -> Observed {
        let chunk = match chunk_result {
            Ok(chunk) => chunk,
            Err(e) => {
                self.capture = None;
                let message = e.to_string();
                let ledger = if self.acc.recorded {
                    None
                } else {
                    self.acc.recorded = true;
                    Some(PendingLedger {
                        ctx: self.ctx.clone(),
                        settlement: self.settle(self.finish_reason(Some(&message))),
                        provider_error: Some(message),
                    })
                };
                return Observed {
                    result: Err(e),
                    ledger,
                };
            }
        };
        if let Some(capture) = self.capture.as_mut() {
            capture.feed(&chunk);
            if capture.is_done() {
                self.spawn_cache_store();
            }
        }
        if self.acc.ttft_ms.is_none() {
            self.acc.ttft_ms = Some(self.ctx.start.elapsed().as_millis() as i64);
        }
        let info = parse_sse_chunk(&chunk);
        self.acc.content.push_str(&info.text);
        if info.usage.is_some() {
            self.acc.usage = info.usage;
        }
        if info.finish_reason.is_some() {
            self.acc.finish_reason = info.finish_reason;
        }
        if !info.done || self.acc.recorded {
            return Observed {
                result: Ok(chunk),
                ledger: None,
            };
        }
        // Terminal chunk: settle once, tell the caller what it cost in a final
        // usage chunk ahead of `[DONE]`, and hand the same settlement back so
        // the stream awaits the ledger write before `[DONE]` is forwarded.
        self.acc.recorded = true;
        let settlement = self.settle(self.finish_reason(None));
        let event = cost_chunk_event(&self.ctx.request_id, &stream_meta(&self.ctx, &settlement));
        let chunk = insert_before_done(&chunk, &event);
        Observed {
            result: Ok(chunk),
            ledger: Some(PendingLedger {
                ctx: self.ctx.clone(),
                settlement,
                provider_error: None,
            }),
        }
    }

    /// Store the captured response, priced as the ledger prices it, after the
    /// same response guardrails a non-streamed answer passes before it is
    /// cached. The caller already has the stream; this only decides what a
    /// later hit replays.
    fn spawn_cache_store(&mut self) {
        let (Some(capture), Some(key)) = (self.capture.take(), self.ctx.cache_key.clone()) else {
            return;
        };
        let Some(mut result) = capture.finish() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let ctx = self.ctx.clone();
        handle.spawn(async move {
            let guardrail_ctx = crate::guardrails::GuardrailContext {
                messages: serde_json::from_str(&ctx.messages_json).unwrap_or(Value::Null),
                model: ctx.model.clone(),
                user_id: ctx.user_id,
            };
            match ctx
                .state
                .guardrails
                .check_response(&guardrail_ctx, &result.content)
                .await
            {
                crate::guardrails::GuardrailDecision::Allow => {}
                crate::guardrails::GuardrailDecision::Block { .. } => return,
                crate::guardrails::GuardrailDecision::Replace { content } => {
                    result.content = content
                }
            }
            let cost = ctx.state.cost_calc.calculate_result(&ctx.canonical_model, &result);
            ctx.state
                .response_cache
                .put_completion(
                    &key,
                    &ctx.canonical_model,
                    &result,
                    cost,
                    &ctx.cache_directives,
                )
                .await;
        });
    }

    fn finish_reason(&self, provider_error: Option<&String>) -> String {
        match provider_error {
            Some(_) => "error".to_string(),
            None => self
                .acc
                .finish_reason
                .clone()
                .unwrap_or_else(|| "stop".to_string()),
        }
    }

    /// Provider-reported usage when the stream carried it; otherwise the
    /// character-count estimate, flagged as such.
    fn settle(&self, finish_reason: String) -> StreamSettlement {
        let content = self.acc.content.clone();
        let (prompt_tokens, completion_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, tokens_estimated) =
            match self.acc.usage {
                Some(u) => (
                    u.prompt_tokens,
                    u.completion_tokens,
                    u.cached_tokens,
                    u.cache_write_tokens,
                    u.reasoning_tokens,
                    u.estimated,
                ),
                None => (
                    (self.ctx.messages_json.chars().count() / 4) as u32,
                    (content.chars().count() / 4) as u32,
                    0,
                    0,
                    None,
                    true,
                ),
            };
        // OpenAI's `prompt_tokens` includes cache reads and writes.
        let cost = self.ctx.state.cost_calc.calculate_whole_prompt(
            &self.ctx.canonical_model,
            prompt_tokens,
            completion_tokens,
            cache_read_tokens,
            cache_write_tokens,
        );
        let no_cache_cost = self.ctx.state.cost_calc.calculate(&self.ctx.canonical_model, prompt_tokens, completion_tokens);
        StreamSettlement {
            content,
            finish_reason,
            prompt_tokens,
            completion_tokens,
            cache_read_tokens,
            cache_write_tokens,
            reasoning_tokens,
            tokens_estimated,
            cost,
            no_cache_cost,
            latency_ms: self.ctx.start.elapsed().as_millis() as i64,
            ttft_ms: self.acc.ttft_ms,
        }
    }

    /// Spawn the ledger write. `provider_error` is set when the stream broke
    /// with an error, which additionally records a failure at stage `provider`
    /// so the break is diagnosable alongside non-streaming provider failures.
    fn record(&mut self, provider_error: Option<String>) {
        if self.acc.recorded {
            return;
        }
        self.acc.recorded = true;
        let settlement = self.settle(self.finish_reason(provider_error.as_ref()));
        self.spawn_ledger_write(settlement, provider_error);
    }

    fn spawn_ledger_write(&self, settlement: StreamSettlement, provider_error: Option<String>) {
        let ctx = self.ctx.clone();

        // `Drop` runs wherever the body is released; without a runtime there
        // is nothing to spawn onto, and panicking in Drop would abort.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!("streaming ledger write skipped: no tokio runtime");
            return;
        };
        // The body's own in-flight guard drops with the body. This one keeps
        // the drain waiting until the insert returns.
        let guard = ctx.readiness.hold_work();
        handle.spawn(async move {
            let _guard = guard;
            await_stream_ledger(PendingLedger {
                ctx,
                settlement,
                provider_error,
            })
            .await;
        });
    }
}

struct PendingLedger {
    ctx: StreamLogCtx,
    settlement: StreamSettlement,
    provider_error: Option<String>,
}

struct Observed {
    result: anyhow::Result<bytes::Bytes>,
    ledger: Option<PendingLedger>,
}

/// The ledger write for one streamed response. Awaited before the terminal
/// chunk is forwarded, and spawned from `Drop` when the body is abandoned.
async fn await_stream_ledger(pending: PendingLedger) {
    let PendingLedger {
        ctx,
        settlement,
        provider_error,
    } = pending;
    if let Some(message) = provider_error {
        let failure_ctx = crate::api::failure_log::FailureContext {
            endpoint: "/v1/chat/completions",
            request_model: ctx.model.clone(),
            routed_model: Some(ctx.canonical_model.clone()),
            provider: Some(ctx.provider.clone()),
            user_id: Some(ctx.user_id),
            api_key_id: ctx.api_key_id,
            project: ctx.user_project.clone(),
            attribution_correlation_id: ctx.attribution.correlation_id.clone(),
            attribution_tags: ctx.attribution.tags_json(),
            latency_ms: Some(settlement.latency_ms),
            experiment_id: ctx.experiment_id,
            experiment_variant: ctx.experiment_variant.clone(),
        };
        let err = ApiError::ProviderError(anyhow::anyhow!("{message}"));
        crate::api::failure_log::record_failure(&ctx.state, failure_ctx, &err).await;
    }
    write_stream_ledger(ctx, settlement).await;
}

/// Resolves to `value` only after `ledger` finishes. The chat response uses
/// this so the caller cannot observe the body before the cost row is written.
pub(crate) async fn release_after_ledger<T>(
    ledger: impl std::future::Future<Output = ()> + Send,
    value: T,
) -> T {
    ledger.await;
    value
}

impl Drop for StreamLogger {
    fn drop(&mut self) {
        if !self.acc.recorded {
            self.acc.finish_reason = Some("aborted".to_string());
            self.record(None);
        }
    }
}

/// Persist one streamed response: prompt row (unless logging is skipped),
/// ledger row, lifecycle hooks. Mirrors the non-streaming write.
async fn write_stream_ledger(ctx: StreamLogCtx, s: StreamSettlement) {
    use crate::api::ledger::record_usage;
    use crate::db::repositories::prompts::PromptRepository;

    let attr_correlation = ctx.attribution.correlation_id.clone();
    let attr_tags = ctx.attribution.tags_json();
    let ledger = NewCostLedgerEntry {
        user_id: ctx.user_id,
        prompt_id: None,
        model: ctx.canonical_model.clone(),
        provider: ctx.provider.clone(),
        project: ctx.user_project.clone(),
        tokens_in: s.prompt_tokens as i64,
        tokens_out: s.completion_tokens as i64,
        cost_usd: s.cost,
        api_key_id: ctx.api_key_id,
        attribution_correlation_id: attr_correlation.clone(),
        attribution_tags: attr_tags.clone(),
        experiment_id: ctx.experiment_id,
        experiment_variant: ctx.experiment_variant.clone(),
        call_kind: crate::db::models::CallKind::Chat,
        tokens_estimated: s.tokens_estimated,
        cache_read_tokens: s.cache_read_tokens as i64,
        cache_write_tokens: s.cache_write_tokens as i64,
        request_fingerprint: Some(ctx.request_fingerprint.clone()),
    };

    let prompt_id = if !ctx.write_prompt {
        // Skip logging but still record cost for budget enforcement
        None
    } else {
        let mut prompt = NewPrompt {
            user_id: ctx.user_id,
            session_id: None,
            request_model: ctx.model.clone(),
            routed_model: ctx.canonical_model.clone(),
            provider: ctx.provider.clone(),
            messages: ctx.messages_json.clone(),
            response: Some(s.content),
            finish_reason: Some(s.finish_reason),
            prompt_tokens: s.prompt_tokens as i64,
            completion_tokens: s.completion_tokens as i64,
            cache_read_tokens: s.cache_read_tokens as i64,
            cache_write_tokens: s.cache_write_tokens as i64,
            cost_usd: s.cost,
            latency_ms: Some(s.latency_ms),
            ttft_ms: s.ttft_ms,
            // The streaming path has no retry or fallback loop: one dispatch.
            attempts: Some(1),
            tags: "[]".to_string(),
            project: ctx.user_project.clone(),
            attribution_correlation_id: attr_correlation,
            attribution_tags: attr_tags,
            experiment_id: ctx.experiment_id,
            experiment_variant: ctx.experiment_variant.clone(),
            call_kind: crate::db::models::CallKind::Chat,
        };
        crate::db::prompt_store::redact_prompt_content(&ctx.storage, &mut prompt);
        match PromptRepository::create(&*ctx.state.prompt_db, prompt).await {
            Ok(saved) => Some(saved.id),
            Err(e) => {
                tracing::error!("Failed to log streaming prompt: {}", e);
                None
            }
        }
    };

    let ledger = NewCostLedgerEntry { prompt_id, ..ledger };
    if let Err(e) = record_usage(&*ctx.state.db, &ctx.state.callbacks, ledger).await {
        tracing::error!("Failed to log streaming cost: {}", e);
    }

    // Fire on_response_sent lifecycle hooks
    for hook in &ctx.state.settings.hooks.lifecycle {
        if hook.event == "on_response_sent" {
            let payload = crate::hooks::lifecycle::response_sent_payload(
                &ctx.user_name,
                &ctx.model,
                &ctx.canonical_model,
                s.cost,
                s.latency_ms,
            );
            crate::hooks::lifecycle::fire(hook, payload);
        }
    }
}

/// Wraps an SSE stream so its prompt and cost are recorded in the DB: on the
/// terminal `[DONE]` chunk, on a provider error, or when the body is dropped
/// early. See [`StreamLogger`].
fn log_streaming_request(
    stream: crate::providers::adapter::SseStream,
    ctx: StreamLogCtx,
) -> impl futures::Stream<Item = anyhow::Result<bytes::Bytes>> + Send {
    use futures::StreamExt;

    let capture = ctx
        .cache_key
        .as_ref()
        .map(|_| crate::router::cache::stream::ChatStreamCapture::new());
    let mut logger = StreamLogger {
        ctx,
        acc: StreamAcc::default(),
        capture,
    };
    // The closure owns the logger, so dropping the mapped stream drops the
    // logger and its guard fires. The terminal chunk is not yielded until
    // the ledger insert has finished. The insert is spawned, not only awaited,
    // so a client that disconnects during it does not cancel the write; the
    // spawned task holds its own in-flight guard until the insert returns.
    stream.then(move |chunk_result| {
        let observed = logger.observe(chunk_result);
        let task = observed.ledger.and_then(|pending| {
            let Ok(handle) = tokio::runtime::Handle::try_current() else {
                tracing::warn!("streaming ledger write skipped: no tokio runtime");
                return None;
            };
            let guard = pending.ctx.readiness.hold_work();
            Some(handle.spawn(async move {
                let _guard = guard;
                await_stream_ledger(pending).await;
            }))
        });
        async move {
            if let Some(task) = task {
                release_after_ledger(
                    async move {
                        let _ = task.await;
                    },
                    (),
                )
                .await;
            }
            observed.result
        }
    })
}

/// `x_router` for a settled stream — the settlement's figures, which are the
/// ones `write_stream_ledger` records. The streaming path has one dispatch
/// and no retry or fallback loop.
fn stream_meta(ctx: &StreamLogCtx, s: &StreamSettlement) -> RouterMeta {
    RouterMeta {
        requested_model: ctx.requested_model.clone(),
        model: ctx.canonical_model.clone(),
        provider: ctx.provider.clone(),
        settings: ctx.settings.clone(),
        tokens: Some(TokenMeta {
            cache_read: s.cache_read_tokens,
            cache_write: s.cache_write_tokens,
            reasoning: s.reasoning_tokens,
            estimated: s.tokens_estimated,
            ..TokenMeta::new(s.prompt_tokens, s.completion_tokens)
        }),
        results: None,
        cost: CallCost::spent(s.cost).with_no_cache_cost(s.no_cache_cost).priced_if(ctx.state.cost_calc.has_price(&ctx.canonical_model)),
        timing: TimingMeta {
            total_ms: ctx.received.elapsed().as_millis() as i64,
            latency_ms: s.latency_ms,
            provider_ms: Some(s.latency_ms),
            ttft_ms: s.ttft_ms,
            attempts: 1,
            fallbacks: 0,
        },
    }
}

/// The SSE event carrying a stream's settled cost: an OpenAI-shaped usage
/// chunk (`choices: []`, as OpenAI's own `include_usage` chunk) whose `usage`
/// adds `cost_usd` — the ledger row's value — and `tokens_estimated` when the
/// provider never reported usage, plus the full `x_router` object.
fn cost_chunk_event(request_id: &str, meta: &RouterMeta) -> String {
    let mut chunk = serde_json::json!({
        "id": request_id,
        "object": "chat.completion.chunk",
        "created": chrono::Utc::now().timestamp(),
        "model": meta.model,
        "choices": [],
        "usage": openai_usage(&meta.tokens.unwrap_or_default(), meta.cost),
    });
    meta.attach(&mut chunk);
    format!("data: {chunk}\n\n")
}

/// Splice `event` into an SSE chunk immediately before its `data: [DONE]`
/// line, so the cost is the last thing a client reads before the stream ends.
/// A chunk without a recognisable `[DONE]` line gets the event appended.
fn insert_before_done(chunk: &[u8], event: &str) -> bytes::Bytes {
    let Ok(text) = std::str::from_utf8(chunk) else {
        let mut out = chunk.to_vec();
        out.extend_from_slice(event.as_bytes());
        return bytes::Bytes::from(out);
    };
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let is_done = line
            .strip_prefix("data: ")
            .is_some_and(|data| data.trim() == "[DONE]");
        if is_done {
            let mut out = String::with_capacity(text.len() + event.len());
            out.push_str(&text[..offset]);
            out.push_str(event);
            out.push_str(&text[offset..]);
            return bytes::Bytes::from(out);
        }
        offset += line.len();
    }
    let mut out = String::with_capacity(text.len() + event.len());
    out.push_str(text);
    out.push_str(event);
    bytes::Bytes::from(out)
}

/// Count a dispatch whose `temperature` was removed because of a learned
/// entry (the admin API reports the count per model).
fn note_learned_temperature_strip(
    state: &AppState,
    body: &Value,
    req: &crate::providers::adapter::NormalizedRequest,
) {
    let learned = state.router.learned_capabilities();
    if body["temperature"].is_number()
        && req.temperature.is_none()
        && learned.temperature(&req.model) == Some(false)
    {
        learned.note_stripped(&req.model);
    }
}

fn build_normalized_request(
    body: &Value,
    model: String,
    requested_model: &str,
    capabilities: &[crate::config::schema::ModelCapabilityEntry],
    learned: &crate::router::learned_capabilities::LearnedCapabilities,
) -> crate::providers::adapter::NormalizedRequest {
    // Drop sampling parameters the resolved model rejects. Callers address a
    // routing alias and cannot know what it resolves to, so forwarding
    // `temperature` verbatim to a Claude 5 model turns every such request into
    // a 400 — and, before the breaker learned to ignore client errors, took the
    // whole provider down with it. Stripping here rather than in each adapter
    // covers every provider from one place.
    let temperature = body["temperature"].as_f64().filter(|_| {
        let supported =
            crate::router::model_capabilities::temperature_allowed(&model, capabilities, learned);
        if !supported {
            tracing::debug!(
                model = model.as_str(),
                "model does not accept `temperature`; dropping it from the provider request"
            );
        }
        supported
    });

    let (tools, tool_choice) = forwarded_tools(body);

    let model_for_reasoning = model.clone();
    crate::providers::adapter::NormalizedRequest {
        model,
        request_model: requested_model.to_string(),
        messages: body["messages"].as_array().cloned().unwrap_or_default(),
        stream: body["stream"].as_bool().unwrap_or(false),
        temperature,
        max_tokens: crate::router::model_capabilities::clamp_max_tokens(
            &model_for_reasoning,
            body["max_tokens"].as_u64().map(|v| v as u32),
            capabilities,
        ),
        tools,
        tool_choice,
        // Resolved against the model the request actually reaches, like
        // `temperature` above: an alias caller cannot know whether its target
        // thinks by default or which reasoning fields it accepts.
        reasoning: crate::router::model_capabilities::resolve_reasoning(
            &model_for_reasoning,
            body["reasoning_effort"].as_str(),
            capabilities,
        ),
        response_format: forwarded_response_format(body),
        extra_params: serde_json::Value::Object(Default::default()),
        session_scope: None,
    }
}

/// Build the non-streamed chat-completion body: OpenAI's shape, with the
/// router's figures in `usage` (see [`openai_usage`]) and in `x_router`.
fn build_openai_response(
    request_id: String,
    result: &crate::providers::adapter::CompletionResult,
    meta: &RouterMeta,
) -> Value {
    let message = assistant_message(result);
    let usage = openai_usage(&meta.tokens.unwrap_or_default(), meta.cost);
    let mut body = serde_json::json!({
        "id": request_id,
        "object": "chat.completion",
        // The concrete backing model this request actually dispatched to —
        // not the caller's requested alias/pool name. Per the OpenAI
        // chat-completions contract, `model` should report what served the
        // request; omitting it left OpenAI-compatible clients unable to
        // learn the resolved model at all, and the `ai` SDK fell back to
        // the requested id, corrupting the caller's cost attribution.
        "model": meta.model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": result.finish_reason
        }],
        "usage": usage
    });
    meta.attach(&mut body);
    body
}

/// An OpenAI-shaped `usage` object carrying the router's figures: the token
/// counts (with OpenAI's `prompt_tokens_details.cached_tokens` and
/// `completion_tokens_details.reasoning_tokens` where known), the router
/// extension `tokens_estimated` when the counts are an estimate, and the
/// ledger cost (`cost_usd`, plus `cache_hit`/`saved_usd` on a hit).
fn openai_usage(tokens: &TokenMeta, cost: CallCost) -> Value {
    let mut usage = serde_json::json!({
        "prompt_tokens": tokens.prompt,
        "completion_tokens": tokens.completion,
        "total_tokens": tokens.total,
    });
    if tokens.cache_read > 0 {
        usage["prompt_tokens_details"] = serde_json::json!({ "cached_tokens": tokens.cache_read });
    }
    if let Some(reasoning) = tokens.reasoning {
        usage["completion_tokens_details"] = serde_json::json!({ "reasoning_tokens": reasoning });
    }
    if tokens.estimated {
        usage["tokens_estimated"] = Value::Bool(true);
    }
    cost.write_into(&mut usage);
    usage
}

/// Token accounting of a (non-streamed or cached) completion result — the
/// counts its ledger and prompt rows record.
fn completion_tokens(result: &crate::providers::adapter::CompletionResult) -> TokenMeta {
    TokenMeta {
        cache_read: result.cache_read_tokens,
        cache_write: result.cache_write_tokens,
        reasoning: result.reasoning_tokens,
        estimated: result.tokens_estimated,
        ..TokenMeta::new(result.prompt_tokens, result.completion_tokens)
    }
}

/// `x_router.settings` for a chat completion: what the adapter sends the
/// provider (`temperature`, `max_tokens` incl. adapter defaults,
/// `timeout_secs`), plus the router-resolved request shape (`stream`, tool
/// count, `tool_choice`) and `dropped` — caller parameters the router
/// deliberately did not forward (e.g. `temperature` to a model that rejects it).
fn completion_settings(
    effective: crate::providers::adapter::EffectiveSettings,
    req: &crate::providers::adapter::NormalizedRequest,
    body: &Value,
) -> Value {
    let mut dropped = Vec::new();
    if body["temperature"].is_number() && req.temperature.is_none() {
        dropped.push("temperature");
    }
    // A reasoning_effort that produced no provider field (unrecognised value,
    // a model without reasoning controls, or `none` on a model that does not
    // think unless asked) is reported rather than silently ignored.
    if body["reasoning_effort"].is_string() && effective.reasoning.is_none() {
        dropped.push("reasoning_effort");
    }
    // A structured-output request the resolved adapter does not forward is
    // reported, so a caller that validates the answer itself knows the
    // provider was never asked for the shape.
    if req.response_format.is_some() && !effective.response_format_forwarded {
        dropped.push("response_format");
    }
    serde_json::json!({
        "temperature": effective.temperature,
        "reasoning": effective.reasoning,
        "max_tokens": effective.max_tokens,
        "timeout_secs": effective.timeout_secs,
        "stream": req.stream,
        "tools": req.tools.as_ref().map(Vec::len),
        "tool_choice": req.tool_choice,
        "response_format": req.response_format.as_ref().map(|rf| rf["type"].clone()),
        "dropped": dropped,
    })
}

fn streaming_response(
    sse_stream: crate::providers::adapter::SseStream,
    _request_id: String,
) -> impl IntoResponse {
    use axum::body::Body;
    use axum::http::{header, StatusCode};
    use axum::response::Response;
    use futures::TryStreamExt;

    let body = Body::from_stream(
        sse_stream.map_err(|e| std::io::Error::other(e.to_string())),
    );

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("X-Accel-Buffering", "no")
        .body(body)
        .unwrap()
}

pub fn should_skip_affinity(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get("x-session-lb")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

pub fn should_skip_logging(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get("x-no-log")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

#[cfg(test)]
mod openai_response_tests {
    use super::{
        build_openai_response, completion_settings, completion_tokens, openai_usage, CallCost,
        RouterMeta, TimingMeta, TokenMeta,
    };
    use crate::providers::adapter::{CompletionResult, EffectiveSettings, NormalizedRequest};

    fn meta(model: &str, result: &CompletionResult, cost: CallCost) -> RouterMeta {
        RouterMeta {
            requested_model: "balanced".to_string(),
            model: model.to_string(),
            provider: "p".to_string(),
            settings: serde_json::json!({}),
            tokens: Some(completion_tokens(result)),
            results: None,
            cost,
            timing: TimingMeta::default(),
        }
    }

    fn respond(model: &str, result: &CompletionResult, cost: CallCost) -> serde_json::Value {
        build_openai_response("chatcmpl-mr-test".to_string(), result, &meta(model, result, cost))
    }

    #[test]
    fn includes_the_resolved_backing_model() {
        // Issue: the response previously omitted "model" entirely, so an
        // OpenAI-compatible client (e.g. the `ai` npm SDK) could not learn
        // which concrete model actually served the request and silently
        // fell back to echoing the client's own requested alias instead.
        let result = CompletionResult {
            content: "hello".to_string(),
            prompt_tokens: 1,
            completion_tokens: 1,
            finish_reason: "stop".to_string(),
            ..Default::default()
        };
        let response = respond("gpt-4o-2026-01-01", &result, CallCost::spent(0.25));
        assert_eq!(response["model"], "gpt-4o-2026-01-01");
        assert_eq!(response["x_router"]["model"], "gpt-4o-2026-01-01");
        // A plain text turn keeps string content and no tool_calls key.
        assert_eq!(response["choices"][0]["message"]["content"], "hello");
        assert!(response["choices"][0]["message"].get("tool_calls").is_none());
    }

    #[test]
    fn tool_call_turn_reports_null_content_and_tool_calls(/* issue #88 */) {
        let result = CompletionResult {
            content: String::new(),
            prompt_tokens: 1,
            completion_tokens: 1,
            finish_reason: "tool_calls".to_string(),
            tool_calls: Some(serde_json::json!([{
                "id": "call_1",
                "type": "function",
                "function": {"name": "get_weather", "arguments": "{\"city\":\"Oslo\"}"}
            }])),
            ..Default::default()
        };
        let response = respond("m", &result, CallCost::spent(0.0));
        let message = &response["choices"][0]["message"];
        // OpenAI reports content: null on a pure tool-call turn and SDKs
        // branch on exactly that.
        assert!(message["content"].is_null());
        assert_eq!(message["tool_calls"][0]["function"]["name"], "get_weather");
        assert_eq!(response["choices"][0]["finish_reason"], "tool_calls");
    }

    fn plain_result() -> CompletionResult {
        CompletionResult {
            content: "hi".to_string(),
            prompt_tokens: 10,
            completion_tokens: 5,
            finish_reason: "stop".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn reports_the_call_cost_in_usage() {
        let response = respond("m", &plain_result(), CallCost::spent(0.0123));
        assert_eq!(response["usage"]["cost_usd"].as_f64(), Some(0.0123));
        assert_eq!(response["usage"]["total_tokens"], 15);
        // A live call carries no cache-hit fields; its uncached cost is
        // what it paid.
        assert!(response["usage"].get("cache_hit").is_none());
        assert!(response["usage"].get("saved_usd").is_none());
        assert_eq!(
            response["usage"]["uncached_cost_usd"].as_f64(),
            Some(0.0123)
        );
        assert_eq!(
            response["x_router"]["cost"]["cost_usd"].as_f64(),
            Some(0.0123)
        );
        assert_eq!(response["x_router"]["tokens"]["prompt"], 10);
    }

    #[test]
    fn a_cache_hit_reports_zero_cost_and_the_saving() {
        let response = respond("m", &plain_result(), CallCost::cache_hit(0.5));
        assert_eq!(response["usage"]["cost_usd"].as_f64(), Some(0.0));
        assert_eq!(response["usage"]["cache_hit"], true);
        assert_eq!(response["usage"]["saved_usd"].as_f64(), Some(0.5));
        assert_eq!(response["usage"]["uncached_cost_usd"].as_f64(), Some(0.5));
        assert_eq!(response["x_router"]["cost"]["cache_hit"], true);
        assert_eq!(
            response["x_router"]["cost"]["uncached_cost_usd"].as_f64(),
            Some(0.5)
        );
    }

    #[test]
    fn usage_carries_cached_reasoning_and_estimate_details() {
        let tokens = TokenMeta {
            cache_read: 4,
            reasoning: Some(3),
            estimated: true,
            ..TokenMeta::new(10, 5)
        };
        let usage = openai_usage(&tokens, CallCost::spent(1.0));
        assert_eq!(usage["prompt_tokens_details"]["cached_tokens"], 4);
        assert_eq!(usage["completion_tokens_details"]["reasoning_tokens"], 3);
        assert_eq!(usage["tokens_estimated"], true);
        // Absent figures stay absent rather than reading as a zero.
        let bare = openai_usage(&TokenMeta::new(1, 1), CallCost::spent(0.0));
        assert!(bare.get("prompt_tokens_details").is_none());
        assert!(bare.get("completion_tokens_details").is_none());
        assert!(bare.get("tokens_estimated").is_none());
    }

    #[test]
    fn completion_tokens_mirror_the_result() {
        let result = CompletionResult {
            prompt_tokens: 7,
            completion_tokens: 2,
            cache_read_tokens: 3,
            cache_write_tokens: 1,
            reasoning_tokens: Some(2),
            ..Default::default()
        };
        let t = completion_tokens(&result);
        assert_eq!((t.prompt, t.completion, t.total), (7, 2, 9));
        assert_eq!((t.cache_read, t.cache_write, t.reasoning), (3, 1, Some(2)));
        assert!(!t.estimated);
    }

    fn norm_req(temperature: Option<f64>) -> NormalizedRequest {
        NormalizedRequest {
            model: "m".into(),
            request_model: "balanced".into(),
            messages: vec![],
            stream: false,
            temperature,
            max_tokens: None,
            tools: Some(vec![serde_json::json!({}), serde_json::json!({})]),
            tool_choice: Some(serde_json::json!("auto")),
            reasoning: None,
            response_format: None,
            extra_params: serde_json::json!({}),
            session_scope: None,
        }
    }

    #[test]
    fn settings_report_what_the_adapter_sends() {
        let effective = EffectiveSettings {
            reasoning: None,
            temperature: Some(0.3),
            max_tokens: Some(4096),
            timeout_secs: Some(600),
            response_format_forwarded: false,
        };
        let body = serde_json::json!({"temperature": 0.3});
        let s = completion_settings(effective, &norm_req(Some(0.3)), &body);
        assert_eq!(s["temperature"].as_f64(), Some(0.3));
        assert_eq!(s["max_tokens"], 4096, "adapter default, not the caller's null");
        assert_eq!(s["timeout_secs"], 600);
        assert_eq!(s["stream"], false);
        assert_eq!(s["tools"], 2);
        assert_eq!(s["tool_choice"], "auto");
        assert_eq!(s["dropped"], serde_json::json!([]));
    }

    #[test]
    fn settings_name_a_temperature_the_router_dropped() {
        let body = serde_json::json!({"temperature": 0.7});
        let s = completion_settings(EffectiveSettings::default(), &norm_req(None), &body);
        assert!(s["temperature"].is_null());
        assert_eq!(s["dropped"], serde_json::json!(["temperature"]));
    }

    #[test]
    fn settings_report_the_reasoning_control_sent() {
        let effective = EffectiveSettings {
            reasoning: Some(crate::providers::adapter::ReasoningControl {
                disable_thinking: true,
                effort: None,
            }),
            ..Default::default()
        };
        let body = serde_json::json!({"reasoning_effort": "none"});
        let s = completion_settings(effective, &norm_req(None), &body);
        assert_eq!(s["reasoning"]["disable_thinking"], true);
        assert_eq!(s["dropped"], serde_json::json!([]));
    }

    #[test]
    fn settings_name_a_reasoning_effort_the_target_cannot_honour() {
        let body = serde_json::json!({"reasoning_effort": "none"});
        let s = completion_settings(EffectiveSettings::default(), &norm_req(None), &body);
        assert!(s["reasoning"].is_null());
        assert_eq!(s["dropped"], serde_json::json!(["reasoning_effort"]));
    }
}

#[cfg(test)]
mod tools_request_tests {
    use super::build_normalized_request;
    use serde_json::json;

    #[test]
    fn normalized_request_carries_tools_and_tool_choice(/* issue #88 */) {
        let body = json!({
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {"name": "f"}}],
            "tool_choice": "auto",
        });
        let req = build_normalized_request(&body, "m".to_string(), "m", &[], &Default::default());
        assert_eq!(req.tools.as_ref().unwrap().len(), 1);
        assert_eq!(req.tool_choice, Some(json!("auto")));
    }

    #[test]
    fn max_tokens_above_the_resolved_models_ceiling_is_clamped() {
        // An alias caller sized max_tokens for the largest model it might reach.
        let body = json!({"messages": [], "max_tokens": 128000});
        let req = build_normalized_request(&body, "foundry/gpt-4.1".to_string(), "balanced", &[], &Default::default());
        assert_eq!(req.max_tokens, Some(32768));
        // Below the ceiling, and for a model with no known ceiling, it passes through.
        let body = json!({"messages": [], "max_tokens": 900});
        assert_eq!(build_normalized_request(&body, "foundry/gpt-4.1".to_string(), "fast", &[], &Default::default()).max_tokens, Some(900));
        let body = json!({"messages": [], "max_tokens": 128000});
        assert_eq!(build_normalized_request(&body, "m".to_string(), "m", &[], &Default::default()).max_tokens, Some(128000));
    }

    #[test]
    fn tool_choice_never_rides_without_tools(/* issue #88 */) {
        let body = json!({
            "messages": [],
            "tool_choice": "none",
        });
        let req = build_normalized_request(&body, "m".to_string(), "m", &[], &Default::default());
        assert!(req.tools.is_none());
        assert!(req.tool_choice.is_none());

        let body = json!({"messages": [], "tools": []});
        let req = build_normalized_request(&body, "m".to_string(), "m", &[], &Default::default());
        assert!(req.tools.is_none());
    }

    #[test]
    fn reasoning_effort_none_resolves_against_the_target_model() {
        let body = json!({"messages": [], "reasoning_effort": "none"});
        // A model that thinks by default gets thinking disabled...
        let req = build_normalized_request(
            &body,
            "anthropic/claude-sonnet-5".to_string(),
            "balanced",
            &[],
            &Default::default(),
        );
        let r = req.reasoning.expect("reasoning control resolved");
        assert!(r.disable_thinking);
        assert_eq!(r.effort, None);
        // ...a model that does not think by default gets nothing.
        let req = build_normalized_request(
            &body,
            "anthropic/claude-haiku-4-5".to_string(),
            "fast",
            &[],
            &Default::default(),
        );
        assert!(req.reasoning.is_none());
    }

    #[test]
    fn absent_reasoning_effort_sends_no_reasoning_control() {
        let body = json!({"messages": []});
        let req = build_normalized_request(
            &body,
            "anthropic/claude-sonnet-5".to_string(),
            "balanced",
            &[],
            &Default::default(),
        );
        assert!(req.reasoning.is_none());
    }
}

#[cfg(test)]
mod sse_chunk_tests {
    use super::{parse_sse_chunk, ReportedUsage};

    #[test]
    fn reads_text_usage_finish_reason_and_done_from_one_chunk() {
        let chunk = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"},\"finish_reason\":null}],\"usage\":null}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":2,",
            "\"prompt_tokens_details\":{\"cached_tokens\":4}}}\n\n",
            "data: [DONE]\n\n",
        );
        let info = parse_sse_chunk(chunk.as_bytes());
        assert_eq!(info.text, "Hello");
        assert_eq!(info.finish_reason.as_deref(), Some("stop"));
        assert_eq!(
            info.usage,
            Some(ReportedUsage { prompt_tokens: 12, completion_tokens: 2, cached_tokens: 4, cache_write_tokens: 0, reasoning_tokens: None, estimated: false })
        );
        assert!(info.done);
    }

    #[test]
    fn reads_cache_writes_from_prompt_tokens_details() {
        let chunk = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":350,\"completion_tokens\":7,\"prompt_tokens_details\":{\"cached_tokens\":10,\"cache_creation_tokens\":300}}}\n\n";
        let usage = parse_sse_chunk(chunk.as_bytes()).usage.unwrap();
        assert_eq!(usage.cached_tokens, 10);
        assert_eq!(usage.cache_write_tokens, 300);
    }

    #[test]
    fn reads_the_routers_own_estimate_flag() {
        let flagged = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"tokens_estimated\":true}}\n\n";
        assert!(parse_sse_chunk(flagged.as_bytes()).usage.unwrap().estimated);
        let plain = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\n";
        assert!(!parse_sse_chunk(plain.as_bytes()).usage.unwrap().estimated);
    }

    #[test]
    fn usage_null_is_not_usage() {
        let chunk = b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}],\"usage\":null}\n\n";
        let info = parse_sse_chunk(chunk);
        assert_eq!(info.usage, None);
        assert!(!info.done);
    }
}

#[cfg(test)]
mod affinity_tests {
    use super::should_skip_affinity;
    use axum::http::HeaderMap;

    #[test]
    fn detects_x_session_lb_true() {
        let mut h = HeaderMap::new();
        h.insert("x-session-lb", "true".parse().unwrap());
        assert!(should_skip_affinity(&h));
    }

    #[test]
    fn x_session_lb_false_is_not_skipped() {
        let mut h = HeaderMap::new();
        h.insert("x-session-lb", "false".parse().unwrap());
        assert!(!should_skip_affinity(&h));
    }

    #[test]
    fn absent_x_session_lb_is_false() {
        assert!(!should_skip_affinity(&HeaderMap::new()));
    }

    #[test]
    fn case_insensitive_true() {
        let mut h = HeaderMap::new();
        h.insert("x-session-lb", "TRUE".parse().unwrap());
        assert!(should_skip_affinity(&h));
    }
}

#[cfg(test)]
mod no_log_tests {
    use super::should_skip_logging;
    use axum::http::HeaderMap;

    #[test]
    fn detects_true_value() {
        let mut h = HeaderMap::new();
        h.insert("x-no-log", "true".parse().unwrap());
        assert!(should_skip_logging(&h));
    }
    #[test]
    fn ignores_false_value() {
        let mut h = HeaderMap::new();
        h.insert("x-no-log", "false".parse().unwrap());
        assert!(!should_skip_logging(&h));
    }
    #[test]
    fn absent_header_is_false() {
        assert!(!should_skip_logging(&HeaderMap::new()));
    }
    #[test]
    fn case_insensitive() {
        let mut h = HeaderMap::new();
        h.insert("x-no-log", "TRUE".parse().unwrap());
        assert!(should_skip_logging(&h));
    }
}

#[cfg(test)]
mod stream_cost_chunk_tests {
    use super::{cost_chunk_event, insert_before_done, parse_sse_chunk, CallCost, RouterMeta, TimingMeta, TokenMeta};

    fn meta(estimated: bool) -> RouterMeta {
        RouterMeta {
            requested_model: "balanced".into(),
            model: "big-model".into(),
            provider: "p".into(),
            settings: serde_json::json!({"stream": true}),
            tokens: Some(TokenMeta {
                estimated,
                ..TokenMeta::new(40, 6)
            }),
            results: None,
            cost: CallCost::spent(0.046),
            timing: TimingMeta {
                attempts: 1,
                ..Default::default()
            },
        }
    }

    fn event_json(event: &str) -> serde_json::Value {
        let data = event.strip_prefix("data: ").unwrap().trim_end();
        serde_json::from_str(data).unwrap()
    }

    #[test]
    fn cost_chunk_is_an_openai_usage_chunk_with_the_settled_cost() {
        let event = cost_chunk_event("chatcmpl-mr-x", &meta(false));
        assert!(event.ends_with("\n\n"));
        let json = event_json(&event);
        assert_eq!(json["id"], "chatcmpl-mr-x");
        assert_eq!(json["object"], "chat.completion.chunk");
        assert_eq!(json["model"], "big-model");
        assert_eq!(json["choices"].as_array().map(Vec::len), Some(0));
        assert_eq!(json["usage"]["prompt_tokens"], 40);
        assert_eq!(json["usage"]["completion_tokens"], 6);
        assert_eq!(json["usage"]["cost_usd"].as_f64(), Some(0.046));
        assert!(json["usage"].get("tokens_estimated").is_none());
        assert_eq!(json["x_router"]["cost"]["cost_usd"].as_f64(), Some(0.046));
        assert_eq!(json["x_router"]["timing"]["attempts"], 1);
        // The router's own accounting reads it back as usage, unchanged.
        let info = parse_sse_chunk(event.as_bytes());
        assert_eq!(info.usage.map(|u| u.prompt_tokens), Some(40));
    }

    #[test]
    fn estimated_usage_is_flagged_in_the_cost_chunk() {
        let json = event_json(&cost_chunk_event("id", &meta(true)));
        assert_eq!(json["usage"]["tokens_estimated"], true);
        assert_eq!(json["x_router"]["tokens"]["estimated"], true);
    }

    #[test]
    fn reasoning_tokens_are_read_from_a_stream_usage_chunk() {
        let chunk = b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":9,\"completion_tokens_details\":{\"reasoning_tokens\":5}}}\n\n";
        let usage = parse_sse_chunk(chunk).usage.expect("usage");
        assert_eq!(usage.reasoning_tokens, Some(5));
    }

    #[test]
    fn event_is_spliced_in_immediately_before_done() {
        let chunk = b"data: {\"a\":1}\n\ndata: [DONE]\n\n";
        let out = insert_before_done(chunk, "data: {\"cost\":1}\n\n");
        assert_eq!(
            std::str::from_utf8(&out).unwrap(),
            "data: {\"a\":1}\n\ndata: {\"cost\":1}\n\ndata: [DONE]\n\n"
        );
    }

    #[test]
    fn a_chunk_that_is_only_done_gets_the_event_first() {
        let out = insert_before_done(b"data: [DONE]\n\n", "data: {}\n\n");
        assert_eq!(std::str::from_utf8(&out).unwrap(), "data: {}\n\ndata: [DONE]\n\n");
    }

    #[test]
    fn a_chunk_without_a_done_line_gets_the_event_appended() {
        let out = insert_before_done(b"data: {}\n\n", "data: {\"cost\":1}\n\n");
        assert_eq!(
            std::str::from_utf8(&out).unwrap(),
            "data: {}\n\ndata: {\"cost\":1}\n\n"
        );
    }
}

#[cfg(test)]
mod cached_prompt_pricing_parity_tests {
    use super::parse_sse_chunk;
    use crate::providers::adapter::CompletionResult;
    use crate::providers::anthropic::{completion_from_response, AnthropicSseTranslator};
    use crate::router::cost::CostCalculator;

    const MODEL: &str = "claude-sonnet-4-6";

    /// What Anthropic bills: uncached input, output, cache reads and cache writes, each at its rate.
    fn anthropic_price(calc: &CostCalculator) -> f64 {
        calc.calculate_with_cache(MODEL, 40, 7, 1000, 300)
    }

    fn streamed_cost(calc: &CostCalculator) -> f64 {
        let mut t = AnthropicSseTranslator::new();
        let chunks: Vec<_> = [
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":40,"cache_read_input_tokens":1000,"cache_creation_input_tokens":300,"output_tokens":1}}}"#,
            r#"data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"hi"}}"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}"#,
            r#"data: {"type":"message_stop"}"#,
        ]
        .iter()
        .filter_map(|l| t.translate_line(l))
        .collect();
        let usage = chunks
            .iter()
            .filter_map(|c| parse_sse_chunk(c).usage)
            .last()
            .expect("the final chunk carries usage");
        calc.calculate_whole_prompt(MODEL, usage.prompt_tokens, usage.completion_tokens, usage.cached_tokens, usage.cache_write_tokens)
    }

    fn non_streamed(body: serde_json::Value, parse: fn(serde_json::Value) -> anyhow::Result<CompletionResult>) -> CompletionResult {
        parse(body).unwrap()
    }

    fn body() -> serde_json::Value {
        serde_json::json!({
            "content": [{"type": "text", "text": "hi"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 40, "output_tokens": 7, "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 300}
        })
    }

    #[test]
    fn a_cached_claude_response_costs_the_same_streamed_and_non_streamed() {
        let calc = CostCalculator::default();
        let expected = anthropic_price(&calc);
        assert!(expected > 0.0);
        let direct = non_streamed(body(), completion_from_response);
        let vertex = non_streamed(body(), crate::providers::vertex::claude::parse_response);
        for (path, cost) in [
            ("streamed", streamed_cost(&calc)),
            ("non-streamed direct", calc.calculate_result(MODEL, &direct)),
            ("non-streamed vertex", calc.calculate_result(MODEL, &vertex)),
        ] {
            assert!((cost - expected).abs() < 1e-12, "{path}: {cost} != {expected}");
        }
    }

    #[test]
    fn non_streamed_claude_results_report_the_whole_prompt() {
        for r in [non_streamed(body(), completion_from_response), non_streamed(body(), crate::providers::vertex::claude::parse_response)] {
            assert_eq!((r.prompt_tokens, r.cache_read_tokens, r.cache_write_tokens), (1340, 1000, 300));
            assert_eq!(r.uncached_prompt_tokens(), 40);
        }
    }

    #[test]
    fn a_cached_openai_shaped_result_is_not_billed_twice_for_its_cache_reads() {
        // OpenAI-shaped adapters report the whole prompt; the cache reads must
        // not also be priced at the input rate.
        let calc = CostCalculator::default();
        let r = CompletionResult { prompt_tokens: 1040, completion_tokens: 7, cache_read_tokens: 1000, ..Default::default() };
        let cost = calc.calculate_result(MODEL, &r);
        assert!((cost - calc.calculate_with_cache(MODEL, 40, 7, 1000, 0)).abs() < 1e-12, "{cost}");
        assert!((calc.calculate_result_no_cache(MODEL, &r) - calc.calculate(MODEL, 1040, 7)).abs() < 1e-12);
    }
}

#[cfg(test)]
mod response_format_request_tests {
    use super::{build_normalized_request, completion_settings};
    use crate::providers::adapter::EffectiveSettings;
    use serde_json::json;

    fn normalized(body: &serde_json::Value) -> crate::providers::adapter::NormalizedRequest {
        let learned = crate::router::learned_capabilities::LearnedCapabilities::default();
        build_normalized_request(body, "m".into(), "balanced", &[], &learned)
    }

    #[test]
    fn normalized_request_carries_a_valid_response_format_and_nothing_else() {
        let schema = json!({"type": "json_schema", "json_schema": {"name": "answer", "schema": {"type": "object"}}});
        let body = json!({"messages": [{"role": "user", "content": "hi"}], "response_format": schema});
        assert_eq!(normalized(&body).response_format, Some(schema));
        let none = json!({"messages": [{"role": "user", "content": "hi"}]});
        assert_eq!(normalized(&none).response_format, None);
    }

    #[test]
    fn settings_report_the_mode_sent_and_name_a_drop() {
        let body = json!({"response_format": {"type": "json_object"}});
        let req = normalized(&body);
        let forwarded = EffectiveSettings { response_format_forwarded: true, ..Default::default() };
        let s = completion_settings(forwarded, &req, &body);
        assert_eq!(s["response_format"], "json_object");
        assert_eq!(s["dropped"], json!([]));

        let dropped = completion_settings(EffectiveSettings::default(), &req, &body);
        assert_eq!(dropped["dropped"], json!(["response_format"]));

        let plain = completion_settings(EffectiveSettings::default(), &normalized(&json!({})), &json!({}));
        assert!(plain["response_format"].is_null());
        assert_eq!(plain["dropped"], json!([]));
    }
}

#[cfg(test)]
mod ledger_before_response_tests {
    use super::release_after_ledger;

    /// The issue's contract: the response value is not observable until the
    /// ledger future has finished.
    #[tokio::test]
    async fn the_response_is_not_ready_until_the_ledger_insert_finishes() {
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let ledger = async move {
            let _ = started_tx.send(());
            let _ = gate_rx.await;
        };
        let response = tokio::spawn(release_after_ledger(ledger, "body"));
        started_rx.await.expect("ledger future started");
        assert!(
            !response.is_finished(),
            "response resolved before the ledger insert"
        );
        gate_tx.send(()).expect("ledger gate still open");
        let body = tokio::time::timeout(std::time::Duration::from_secs(1), response)
            .await
            .expect("ledger insert finished")
            .expect("task");
        assert_eq!(body, "body");
    }
}
