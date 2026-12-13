//! Enterprise LLM HTTP client, retry/cancellation dispatcher, and redacted request/response
//! adapters driven by `[enterprise]` profiles in `~/.config/vimrs/config.toml` and
//! `.vimrs/config.toml`.
//!
//! Supports custom base URLs (Azure OpenAI, AWS Bedrock proxies, vLLM, Ollama, OpenAI-compatible,
//! Anthropic-compatible), strict `${ENV_VAR}` & `api_key_env` resolution, sensitive auth headers,
//! custom CA bundles, mTLS client certificates, minimum TLS version enforcement, exponential
//! backoff with `Retry-After` on HTTP 429/5xx, `StopController` cancellation via `tokio::select!`,
//! automatic outgoing secret redaction, and OpenAI + Anthropic tool-call parsing.

use std::fs;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::{Certificate, Client, Identity, Proxy, StatusCode};
use serde::{Deserialize, Serialize};
use vimrs_config::{
    EndpointProfile, EndpointProviderKind, ResolvedRoleEndpoint, SecretRedactor, SecurityPolicy,
    TlsMinVersion,
};

use crate::bounds::truncate_with_head_tail_summary;
use crate::error::AgentsError;
use crate::router::StopController;
use crate::tool_loop::TokenUsage;

/// Default maximum retry count on transient HTTP 429 / 5xx / transport errors.
pub const DEFAULT_ENDPOINT_MAX_RETRIES: u32 = 3;

/// Default initial exponential backoff delay for transient HTTP retries.
const DEFAULT_RETRY_BASE_DELAY: Duration = Duration::from_millis(250);

/// Upper cap on any single retry sleep (including `Retry-After` headers).
const DEFAULT_RETRY_MAX_DELAY: Duration = Duration::from_secs(15);

/// Hard upper bound on a single HTTP JSON response body read into RAM (4 MiB).
pub const MAX_HTTP_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum connect timeout applied to enterprise HTTP clients (seconds).
const MAX_CONNECT_TIMEOUT_SECS: u64 = 15;

/// Default `anthropic-version` header sent to Anthropic-compatible endpoints unless overridden.
const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";

/// Builds a configured [`reqwest::Client`] from an enterprise [`EndpointProfile`], honoring
/// connect + request/read timeouts, strict `${ENV_VAR}` / `api_key_env` header resolution,
/// `HeaderValue::set_sensitive(true)` on auth headers, TLS minimum version, custom CA root
/// bundle, mTLS identity PEM, and proxy URL.
///
/// # Errors
///
/// Returns [`AgentsError::Config`] if profile validation fails, required `api_key_env` or
/// `${ENV_VAR}` placeholders are unset, certificate PEM files cannot be read or parsed,
/// custom header names/values are invalid, or client initialization fails.
pub fn build_enterprise_http_client(profile: &EndpointProfile) -> Result<Client, AgentsError> {
    build_enterprise_http_client_with_env(profile, |key| std::env::var(key).ok())
}

/// Builds a configured [`reqwest::Client`] using an injectable `env_lookup` function
/// (useful for deterministic tests and isolated credential resolution).
///
/// # Errors
///
/// Returns [`AgentsError::Config`] on validation, missing env var, certificate, or client errors.
pub fn build_enterprise_http_client_with_env(
    profile: &EndpointProfile,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<Client, AgentsError> {
    profile
        .validate("endpoint")
        .map_err(|err| AgentsError::Config(err.to_string()))?;

    let req_timeout_secs = profile.timeout_secs.max(1);
    let connect_timeout_secs = req_timeout_secs.min(MAX_CONNECT_TIMEOUT_SECS);

    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(connect_timeout_secs))
        .read_timeout(Duration::from_secs(req_timeout_secs))
        .timeout(Duration::from_secs(req_timeout_secs))
        .min_tls_version(match profile.tls.min_tls_version {
            TlsMinVersion::Tls12 => reqwest::tls::Version::TLS_1_2,
            TlsMinVersion::Tls13 => reqwest::tls::Version::TLS_1_3,
        })
        .danger_accept_invalid_certs(profile.tls.danger_accept_invalid_certs);

    if let Some(ca_path) = &profile.tls.ca_cert_path {
        let pem = fs::read(ca_path).map_err(|err| {
            AgentsError::Config(format!(
                "failed to read custom CA bundle '{}': {err}",
                ca_path.display()
            ))
        })?;
        let cert = Certificate::from_pem(&pem).map_err(|err| {
            AgentsError::Config(format!(
                "invalid PEM CA bundle '{}': {err}",
                ca_path.display()
            ))
        })?;
        builder = builder.add_root_certificate(cert);
    }

    if let Some(client_cert_path) = &profile.tls.client_cert_path {
        let pem = fs::read(client_cert_path).map_err(|err| {
            AgentsError::Config(format!(
                "failed to read mTLS client certificate '{}': {err}",
                client_cert_path.display()
            ))
        })?;
        let identity = Identity::from_pem(&pem).map_err(|err| {
            AgentsError::Config(format!(
                "invalid mTLS PEM identity '{}': {err}",
                client_cert_path.display()
            ))
        })?;
        builder = builder.identity(identity);
    }

    if let Some(proxy_url) = profile
        .tls
        .proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let proxy = Proxy::all(proxy_url).map_err(|err| {
            AgentsError::Config(format!("invalid enterprise proxy URL '{proxy_url}': {err}"))
        })?;
        builder = builder.proxy(proxy);
    }

    let resolved_headers = profile
        .resolve_headers_strict(env_lookup)
        .map_err(|err| AgentsError::Config(err.to_string()))?;

    let mut header_map = HeaderMap::new();
    for (name, value) in &resolved_headers {
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
            AgentsError::Config(format!("invalid custom header name '{name}': {err}"))
        })?;
        let mut header_value = HeaderValue::from_str(value).map_err(|err| {
            AgentsError::Config(format!("invalid custom header value for '{name}': {err}"))
        })?;
        if EndpointProfile::is_sensitive_header_name(name) {
            header_value.set_sensitive(true);
        }
        header_map.insert(header_name, header_value);
    }

    if profile.provider == EndpointProviderKind::AnthropicCompatible
        && !header_map.contains_key("anthropic-version")
    {
        header_map.insert(
            HeaderName::from_static("anthropic-version"),
            HeaderValue::from_static(DEFAULT_ANTHROPIC_VERSION),
        );
    }

    if !header_map.is_empty() {
        builder = builder.default_headers(header_map);
    }

    builder.build().map_err(|err| {
        AgentsError::Config(format!("failed to construct enterprise HTTP client: {err}"))
    })
}

/// Builds a JSON chat completion request payload for `resolved`, scrubbing accidental secrets in
/// `system_prompt` and `user_prompt` when [`SecurityPolicy::redact_outgoing_secrets`] is active.
#[must_use]
pub fn build_enterprise_chat_payload(
    resolved: &ResolvedRoleEndpoint,
    system_prompt: &str,
    user_prompt: &str,
    policy: &SecurityPolicy,
) -> serde_json::Value {
    let messages = [
        ChatMessage::system(system_prompt),
        ChatMessage::user(user_prompt),
    ];
    build_enterprise_messages_payload(resolved, &messages, &[], policy)
}

/// Message role exchanged with an enterprise chat completion endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    /// System prompt / role instructions.
    System,
    /// User task or structured handoff payload.
    User,
    /// Assistant response (text and/or tool calls).
    Assistant,
    /// Tool execution observation correlated by `tool_call_id`.
    Tool,
}

/// Structured tool invocation parsed from an OpenAI (`tool_calls`) or Anthropic (`tool_use`) response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointToolCall {
    /// Provider-assigned identifier used to pair tool results on the next turn.
    pub id: String,
    /// Canonical tool name (e.g. `"read_file"`, `"patch_file"`, `"run_command"`).
    pub name: String,
    /// Parsed JSON argument object supplied by the model.
    pub arguments: serde_json::Value,
}

/// Single conversation message exchanged through [`EnterpriseEndpointClient`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Message role.
    pub role: ChatRole,
    /// Text body (redacted automatically before network transmission when policy requires it).
    pub content: String,
    /// Tool invocations requested on an assistant message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<EndpointToolCall>,
    /// Correlated tool call ID when `role == ChatRole::Tool`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Optional tool name when `role == ChatRole::Tool`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

impl ChatMessage {
    /// Creates a [`ChatRole::System`] message.
    #[must_use]
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::System,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    /// Creates a [`ChatRole::User`] message.
    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    /// Creates a [`ChatRole::Assistant`] message without tool calls.
    #[must_use]
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    /// Creates a [`ChatRole::Assistant`] message carrying structured tool invocations.
    #[must_use]
    pub fn assistant_with_tool_calls(
        content: impl Into<String>,
        tool_calls: Vec<EndpointToolCall>,
    ) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
            tool_calls,
            tool_call_id: None,
            tool_name: None,
        }
    }

    /// Creates a [`ChatRole::Tool`] result message paired with `tool_call_id`.
    #[must_use]
    pub fn tool_result(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: ChatRole::Tool,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            tool_name: Some(tool_name.into()),
        }
    }

    /// Approximate UTF-8 byte footprint of this message (used for bounded loop history).
    #[must_use]
    pub fn estimated_bytes(&self) -> usize {
        let tc_bytes: usize = self
            .tool_calls
            .iter()
            .map(|tc| tc.id.len() + tc.name.len() + tc.arguments.to_string().len())
            .sum();
        self.content
            .len()
            .saturating_add(tc_bytes)
            .saturating_add(self.tool_call_id.as_ref().map_or(0, String::len))
            .saturating_add(self.tool_name.as_ref().map_or(0, String::len))
    }
}

/// JSON Schema tool declaration passed to OpenAI-compatible or Anthropic-compatible endpoints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointToolSpec {
    /// Canonical tool identifier.
    pub name: String,
    /// Concise tool description.
    pub description: String,
    /// JSON Schema object describing accepted tool parameters.
    pub parameters: serde_json::Value,
}

/// Structured assistant response parsed from a single enterprise LLM chat turn.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTurnResponse {
    /// Assistant textual response (concatenated across text blocks for Anthropic).
    pub content: String,
    /// Structured tool calls requested by the model (OpenAI `tool_calls` or Anthropic `tool_use`).
    pub tool_calls: Vec<EndpointToolCall>,
    /// Input / prompt tokens consumed by this turn.
    pub prompt_tokens: u64,
    /// Output / completion tokens produced by this turn.
    pub completion_tokens: u64,
}

impl ChatTurnResponse {
    /// Converts reported prompt and completion token counts into [`TokenUsage`].
    #[must_use]
    pub const fn token_usage(&self) -> TokenUsage {
        TokenUsage {
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
        }
    }
}

/// Production HTTP client for enterprise and self-hosted LLM endpoints (OpenAI-compatible,
/// Azure OpenAI, AWS Bedrock proxy, vLLM, Ollama, and Anthropic-compatible).
#[derive(Clone, Debug)]
pub struct EnterpriseEndpointClient {
    resolved: ResolvedRoleEndpoint,
    client: Client,
    security_policy: Arc<RwLock<SecurityPolicy>>,
    max_retries: u32,
    base_retry_delay: Duration,
    max_retry_delay: Duration,
}

impl EnterpriseEndpointClient {
    /// Constructs an [`EnterpriseEndpointClient`] from `resolved`, reading configured secret env
    /// vars strictly from `std::env::var`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Config`] if validation, env lookup, TLS certs, or client build fails.
    pub fn new(
        resolved: ResolvedRoleEndpoint,
        security_policy: Arc<RwLock<SecurityPolicy>>,
    ) -> Result<Self, AgentsError> {
        Self::with_env_lookup(resolved, security_policy, |key| std::env::var(key).ok())
    }

    /// Constructs an [`EnterpriseEndpointClient`] using an explicit `env_lookup` callback.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Config`] if validation, env lookup, TLS certs, or client build fails.
    pub fn with_env_lookup(
        resolved: ResolvedRoleEndpoint,
        security_policy: Arc<RwLock<SecurityPolicy>>,
        env_lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, AgentsError> {
        let client = build_enterprise_http_client_with_env(&resolved.profile, env_lookup)?;
        Ok(Self {
            resolved,
            client,
            security_policy,
            max_retries: DEFAULT_ENDPOINT_MAX_RETRIES,
            base_retry_delay: DEFAULT_RETRY_BASE_DELAY,
            max_retry_delay: DEFAULT_RETRY_MAX_DELAY,
        })
    }

    /// Overrides the retry budget and exponential backoff delays for HTTP 429 / 5xx retries.
    #[must_use]
    pub fn with_retry_policy(
        mut self,
        max_retries: u32,
        base_delay: Duration,
        max_delay: Duration,
    ) -> Self {
        self.max_retries = max_retries.min(8);
        self.base_retry_delay = base_delay;
        self.max_retry_delay = max_delay.max(base_delay);
        self
    }

    /// Returns the resolved role endpoint metadata backing this client.
    #[must_use]
    pub const fn resolved(&self) -> &ResolvedRoleEndpoint {
        &self.resolved
    }

    /// Returns the provider dialect configured for this endpoint.
    #[must_use]
    pub const fn provider(&self) -> EndpointProviderKind {
        self.resolved.profile.provider
    }

    /// Builds a redacted provider-appropriate JSON request payload for `messages` and `tools`.
    #[must_use]
    pub fn build_request_body(
        &self,
        messages: &[ChatMessage],
        tools: &[EndpointToolSpec],
    ) -> serde_json::Value {
        let policy = self
            .security_policy
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        build_enterprise_messages_payload(&self.resolved, messages, tools, &policy)
    }

    /// Sends a chat completion request to the configured enterprise endpoint with automatic
    /// outgoing secret redaction, bounded response reading, retry with exponential backoff +
    /// `Retry-After` on 429/5xx, and instant [`StopController`] cancellation via `tokio::select!`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::StoppedAll`] on cancellation, [`AgentsError::Timeout`] on timeout,
    /// or [`AgentsError::Protocol`] on non-retryable HTTP errors, retry exhaustion, or invalid JSON.
    pub async fn send_chat(
        &self,
        messages: &[ChatMessage],
        tools: &[EndpointToolSpec],
        stop: Option<&StopController>,
    ) -> Result<ChatTurnResponse, AgentsError> {
        let payload = self.build_request_body(messages, tools);
        let mut stop_sig = stop.map(StopController::signal);

        for attempt in 0..=self.max_retries {
            if stop.is_some_and(StopController::is_stopped) {
                return Err(AgentsError::StoppedAll);
            }

            let req_fut = self.client.post(&self.resolved.chat_url).json(&payload).send();
            let send_res = match stop_sig.as_mut() {
                Some(sig) => {
                    tokio::select! {
                        biased;
                        () = sig.cancelled() => return Err(AgentsError::StoppedAll),
                        res = req_fut => res,
                    }
                }
                None => req_fut.await,
            };

            let response = match send_res {
                Ok(resp) => resp,
                Err(err) => {
                    let is_timeout = err.is_timeout();
                    let retryable = is_timeout || err.is_connect() || err.is_request();
                    if retryable && attempt < self.max_retries {
                        let delay = self.backoff_delay(attempt, None);
                        sleep_or_cancel(delay, stop_sig.as_mut()).await?;
                        continue;
                    }
                    if is_timeout {
                        return Err(AgentsError::Timeout(Duration::from_secs(
                            self.resolved.profile.timeout_secs.max(1),
                        )));
                    }
                    let safe_err = SecretRedactor::redact(&err.to_string());
                    return Err(AgentsError::Protocol(format!(
                        "enterprise endpoint request failed: {safe_err}"
                    )));
                }
            };

            let status = response.status();
            let retry_after = parse_retry_after_header(response.headers());

            if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                if attempt < self.max_retries {
                    let delay = self.backoff_delay(attempt, retry_after);
                    drop(response);
                    sleep_or_cancel(delay, stop_sig.as_mut()).await?;
                    continue;
                }
                let err_snippet = read_bounded_body(response, 4096, stop_sig.as_mut())
                    .await
                    .unwrap_or_default();
                let safe_snippet =
                    SecretRedactor::redact(&String::from_utf8_lossy(&err_snippet));
                return Err(AgentsError::Protocol(format!(
                    "enterprise endpoint returned HTTP {} after {} attempt(s): {}",
                    status.as_u16(),
                    attempt + 1,
                    truncate_with_head_tail_summary(&safe_snippet, 512)
                )));
            }

            if !status.is_success() {
                let err_snippet = read_bounded_body(response, 4096, stop_sig.as_mut())
                    .await
                    .unwrap_or_default();
                let safe_snippet =
                    SecretRedactor::redact(&String::from_utf8_lossy(&err_snippet));
                return Err(AgentsError::Protocol(format!(
                    "enterprise endpoint returned HTTP {}: {}",
                    status.as_u16(),
                    truncate_with_head_tail_summary(&safe_snippet, 512)
                )));
            }

            let raw_bytes =
                read_bounded_body(response, MAX_HTTP_RESPONSE_BYTES, stop_sig.as_mut()).await?;
            let json_val: serde_json::Value = serde_json::from_slice(&raw_bytes).map_err(|err| {
                AgentsError::Protocol(format!(
                    "enterprise endpoint returned invalid JSON response: {err}"
                ))
            })?;

            return parse_enterprise_chat_response(self.resolved.profile.provider, &json_val);
        }

        Err(AgentsError::Protocol(
            "enterprise endpoint exhausted retry attempts".to_owned(),
        ))
    }

    fn backoff_delay(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        let exp = self
            .base_retry_delay
            .saturating_mul(1u32.checked_shl(attempt.min(6)).unwrap_or(64));
        let chosen = retry_after.unwrap_or(exp);
        chosen.min(self.max_retry_delay)
    }
}

/// Builds a multi-turn provider-specific chat completion request payload with optional JSON Schema
/// tool definitions, scrubbing secrets across all outbound messages and tool results when
/// [`SecurityPolicy::redact_outgoing_secrets`] is enabled.
#[must_use]
pub fn build_enterprise_messages_payload(
    resolved: &ResolvedRoleEndpoint,
    messages: &[ChatMessage],
    tools: &[EndpointToolSpec],
    policy: &SecurityPolicy,
) -> serde_json::Value {
    let redact = policy.redact_outgoing_secrets();
    let scrub = |s: &str| -> String {
        if redact {
            SecretRedactor::redact(s)
        } else {
            s.to_owned()
        }
    };

    match resolved.profile.provider {
        EndpointProviderKind::AnthropicCompatible => {
            let mut system_parts = Vec::new();
            let mut anthropic_msgs: Vec<serde_json::Value> = Vec::new();
            let mut pending_tool_results: Vec<serde_json::Value> = Vec::new();

            let flush_tool_results =
                |pending: &mut Vec<serde_json::Value>, out: &mut Vec<serde_json::Value>| {
                    if !pending.is_empty() {
                        let blocks = std::mem::take(pending);
                        out.push(serde_json::json!({
                            "role": "user",
                            "content": blocks,
                        }));
                    }
                };

            for msg in messages {
                if msg.role != ChatRole::Tool {
                    flush_tool_results(&mut pending_tool_results, &mut anthropic_msgs);
                }
                match msg.role {
                    ChatRole::System => {
                        let clean = scrub(&msg.content);
                        if !clean.is_empty() {
                            system_parts.push(clean);
                        }
                    }
                    ChatRole::User => {
                        anthropic_msgs.push(serde_json::json!({
                            "role": "user",
                            "content": scrub(&msg.content),
                        }));
                    }
                    ChatRole::Assistant => {
                        if msg.tool_calls.is_empty() {
                            anthropic_msgs.push(serde_json::json!({
                                "role": "assistant",
                                "content": scrub(&msg.content),
                            }));
                        } else {
                            let mut blocks = Vec::new();
                            let clean_text = scrub(&msg.content);
                            if !clean_text.is_empty() {
                                blocks.push(serde_json::json!({
                                    "type": "text",
                                    "text": clean_text,
                                }));
                            }
                            for tc in &msg.tool_calls {
                                let safe_args = if redact {
                                    redact_json_value(&tc.arguments)
                                } else {
                                    tc.arguments.clone()
                                };
                                blocks.push(serde_json::json!({
                                    "type": "tool_use",
                                    "id": tc.id,
                                    "name": tc.name,
                                    "input": safe_args,
                                }));
                            }
                            anthropic_msgs.push(serde_json::json!({
                                "role": "assistant",
                                "content": blocks,
                            }));
                        }
                    }
                    ChatRole::Tool => {
                        let tool_use_id = msg
                            .tool_call_id
                            .as_deref()
                            .unwrap_or("tool_call_unknown");
                        pending_tool_results.push(serde_json::json!({
                            "type": "tool_result",
                            "tool_use_id": tool_use_id,
                            "content": scrub(&msg.content),
                        }));
                    }
                }
            }
            flush_tool_results(&mut pending_tool_results, &mut anthropic_msgs);

            let mut body = serde_json::json!({
                "model": resolved.model,
                "max_tokens": resolved.max_tokens.unwrap_or(4096),
                "messages": anthropic_msgs,
            });
            if !system_parts.is_empty() {
                body["system"] = serde_json::Value::String(system_parts.join("\n\n"));
            }
            if let Some(temp) = resolved.temperature {
                body["temperature"] = serde_json::json!(temp);
            }
            if !tools.is_empty() {
                let tool_defs: Vec<serde_json::Value> = tools
                    .iter()
                    .map(|t| {
                        serde_json::json!({
                            "name": t.name,
                            "description": t.description,
                            "input_schema": t.parameters,
                        })
                    })
                    .collect();
                body["tools"] = serde_json::Value::Array(tool_defs);
            }
            body
        }
        EndpointProviderKind::OpenAiCompatible
        | EndpointProviderKind::AzureOpenAi
        | EndpointProviderKind::AwsBedrockProxy
        | EndpointProviderKind::Vllm
        | EndpointProviderKind::Ollama => {
            let mut openai_msgs: Vec<serde_json::Value> = Vec::with_capacity(messages.len());
            for msg in messages {
                match msg.role {
                    ChatRole::System => {
                        openai_msgs.push(serde_json::json!({
                            "role": "system",
                            "content": scrub(&msg.content),
                        }));
                    }
                    ChatRole::User => {
                        openai_msgs.push(serde_json::json!({
                            "role": "user",
                            "content": scrub(&msg.content),
                        }));
                    }
                    ChatRole::Assistant => {
                        let clean_text = scrub(&msg.content);
                        if msg.tool_calls.is_empty() {
                            openai_msgs.push(serde_json::json!({
                                "role": "assistant",
                                "content": clean_text,
                            }));
                        } else {
                            let tc_json: Vec<serde_json::Value> = msg
                                .tool_calls
                                .iter()
                                .map(|tc| {
                                    let safe_args = if redact {
                                        redact_json_value(&tc.arguments)
                                    } else {
                                        tc.arguments.clone()
                                    };
                                    serde_json::json!({
                                        "id": tc.id,
                                        "type": "function",
                                        "function": {
                                            "name": tc.name,
                                            "arguments": safe_args.to_string(),
                                        }
                                    })
                                })
                                .collect();
                            let content_val = if clean_text.is_empty() {
                                serde_json::Value::Null
                            } else {
                                serde_json::Value::String(clean_text)
                            };
                            openai_msgs.push(serde_json::json!({
                                "role": "assistant",
                                "content": content_val,
                                "tool_calls": tc_json,
                            }));
                        }
                    }
                    ChatRole::Tool => {
                        let mut obj = serde_json::json!({
                            "role": "tool",
                            "tool_call_id": msg.tool_call_id.as_deref().unwrap_or("tool_call_unknown"),
                            "content": scrub(&msg.content),
                        });
                        if let Some(name) = &msg.tool_name {
                            obj["name"] = serde_json::Value::String(name.clone());
                        }
                        openai_msgs.push(obj);
                    }
                }
            }

            let mut body = serde_json::json!({
                "model": resolved.model,
                "messages": openai_msgs,
            });
            if let Some(temp) = resolved.temperature {
                body["temperature"] = serde_json::json!(temp);
            }
            if let Some(max_tokens) = resolved.max_tokens {
                body["max_tokens"] = serde_json::json!(max_tokens);
            }
            if !tools.is_empty() {
                let tool_defs: Vec<serde_json::Value> = tools
                    .iter()
                    .map(|t| {
                        serde_json::json!({
                            "type": "function",
                            "function": {
                                "name": t.name,
                                "description": t.description,
                                "parameters": t.parameters,
                            }
                        })
                    })
                    .collect();
                body["tools"] = serde_json::Value::Array(tool_defs);
                body["tool_choice"] = serde_json::Value::String("auto".to_owned());
            }
            body
        }
    }
}

/// Parses an OpenAI-compatible or Anthropic-compatible JSON response body into a structured
/// [`ChatTurnResponse`].
///
/// # Errors
///
/// Returns [`AgentsError::Protocol`] if required fields are missing or malformed.
pub fn parse_enterprise_chat_response(
    provider: EndpointProviderKind,
    body: &serde_json::Value,
) -> Result<ChatTurnResponse, AgentsError> {
    match provider {
        EndpointProviderKind::AnthropicCompatible => parse_anthropic_response(body),
        EndpointProviderKind::OpenAiCompatible
        | EndpointProviderKind::AzureOpenAi
        | EndpointProviderKind::AwsBedrockProxy
        | EndpointProviderKind::Vllm
        | EndpointProviderKind::Ollama => parse_openai_response(body),
    }
}

fn parse_openai_response(body: &serde_json::Value) -> Result<ChatTurnResponse, AgentsError> {
    let message = body
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|choice| choice.get("message"))
        .or_else(|| body.get("message"))
        .ok_or_else(|| {
            AgentsError::Protocol(
                "OpenAI-compatible response missing `choices[0].message`".to_owned(),
            )
        })?;

    let content = match message.get("content") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };

    let mut tool_calls = Vec::new();
    if let Some(raw_calls) = message
        .get("tool_calls")
        .and_then(serde_json::Value::as_array)
    {
        for (idx, item) in raw_calls.iter().enumerate() {
            let id = item
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("call_{}", idx + 1));
            let func = item.get("function").ok_or_else(|| {
                AgentsError::Protocol(format!("tool_calls[{idx}] missing `function` object"))
            })?;
            let name = func
                .get("name")
                .and_then(serde_json::Value::as_str)
                .filter(|n| !n.trim().is_empty())
                .ok_or_else(|| {
                    AgentsError::Protocol(format!("tool_calls[{idx}] missing `function.name`"))
                })?
                .to_owned();
            let arguments = match func.get("arguments") {
                Some(serde_json::Value::String(raw_args)) => {
                    let trimmed = raw_args.trim();
                    if trimmed.is_empty() {
                        serde_json::json!({})
                    } else {
                        serde_json::from_str(trimmed).map_err(|err| {
                            AgentsError::Protocol(format!(
                                "invalid JSON arguments for tool '{name}': {err}"
                            ))
                        })?
                    }
                }
                Some(serde_json::Value::Object(map)) => serde_json::Value::Object(map.clone()),
                Some(serde_json::Value::Null) | None => serde_json::json!({}),
                Some(other) => {
                    return Err(AgentsError::Protocol(format!(
                        "unexpected `function.arguments` type for tool '{name}': {other}"
                    )));
                }
            };
            tool_calls.push(EndpointToolCall {
                id,
                name,
                arguments,
            });
        }
    }

    let usage = body.get("usage");
    let prompt_tokens = usage
        .and_then(|u| u.get("prompt_tokens").or_else(|| u.get("input_tokens")))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let completion_tokens = usage
        .and_then(|u| {
            u.get("completion_tokens")
                .or_else(|| u.get("output_tokens"))
        })
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);

    Ok(ChatTurnResponse {
        content,
        tool_calls,
        prompt_tokens,
        completion_tokens,
    })
}

fn parse_anthropic_response(body: &serde_json::Value) -> Result<ChatTurnResponse, AgentsError> {
    let blocks = body
        .get("content")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            AgentsError::Protocol("Anthropic response missing `content` array".to_owned())
        })?;

    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();

    for (idx, block) in blocks.iter().enumerate() {
        let block_type = block
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        match block_type {
            "text" => {
                if let Some(txt) = block.get("text").and_then(serde_json::Value::as_str) {
                    if !txt.is_empty() {
                        text_parts.push(txt);
                    }
                }
            }
            "tool_use" => {
                let id = block
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("toolu_{}", idx + 1));
                let name = block
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .filter(|n| !n.trim().is_empty())
                    .ok_or_else(|| {
                        AgentsError::Protocol(format!("Anthropic tool_use[{idx}] missing `name`"))
                    })?
                    .to_owned();
                let arguments = block
                    .get("input")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));
                tool_calls.push(EndpointToolCall {
                    id,
                    name,
                    arguments,
                });
            }
            _ => {}
        }
    }

    let usage = body.get("usage");
    let prompt_tokens = usage
        .and_then(|u| u.get("input_tokens"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let completion_tokens = usage
        .and_then(|u| u.get("output_tokens"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);

    Ok(ChatTurnResponse {
        content: text_parts.join("\n"),
        tool_calls,
        prompt_tokens,
        completion_tokens,
    })
}

fn redact_json_value(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(SecretRedactor::redact(s)),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(redact_json_value).collect())
        }
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), redact_json_value(v));
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}

fn parse_retry_after_header(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    let secs: u64 = raw.parse().ok()?;
    Some(Duration::from_secs(secs))
}

async fn sleep_or_cancel(
    delay: Duration,
    stop_sig: Option<&mut crate::router::StopSignal>,
) -> Result<(), AgentsError> {
    if delay.is_zero() {
        return Ok(());
    }
    match stop_sig {
        Some(sig) => {
            tokio::select! {
                biased;
                () = sig.cancelled() => Err(AgentsError::StoppedAll),
                () = tokio::time::sleep(delay) => Ok(()),
            }
        }
        None => {
            tokio::time::sleep(delay).await;
            Ok(())
        }
    }
}

async fn read_bounded_body(
    mut response: reqwest::Response,
    max_bytes: usize,
    mut stop_sig: Option<&mut crate::router::StopSignal>,
) -> Result<Vec<u8>, AgentsError> {
    let mut out = Vec::new();
    loop {
        let chunk_res = match stop_sig.as_deref_mut() {
            Some(sig) => {
                tokio::select! {
                    biased;
                    () = sig.cancelled() => return Err(AgentsError::StoppedAll),
                    res = response.chunk() => res,
                }
            }
            None => response.chunk().await,
        };
        let Some(chunk) = chunk_res.map_err(|err| {
            AgentsError::Protocol(format!(
                "failed reading enterprise response body: {}",
                SecretRedactor::redact(&err.to_string())
            ))
        })?
        else {
            break;
        };
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(AgentsError::Protocol(format!(
                "enterprise endpoint response exceeded {max_bytes}-byte cap"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use vimrs_config::{EnterpriseConfig, RoleModelBinding, TlsConfig};

    use super::*;

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> (String, String) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut header_end = None;
        let mut content_length = 0usize;

        while buf.len() < 256 * 1024 {
            let n = stream.read(&mut tmp).await.expect("read request bytes");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none() {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let headers_str = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers_str.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if buf.len().saturating_sub(end) >= content_length {
                    break;
                }
            }
        }

        let end = header_end.unwrap_or(buf.len());
        let headers = String::from_utf8_lossy(&buf[..end]).into_owned();
        let body = String::from_utf8_lossy(&buf[end..]).into_owned();
        (headers, body)
    }

    type MockHttpResponse = (&'static str, Vec<(&'static str, &'static str)>, String);
    type CapturedRequests = Arc<Mutex<Vec<(String, String)>>>;

    async fn spawn_mock_http_server(
        responses: Vec<MockHttpResponse>,
    ) -> (String, CapturedRequests, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind mock http listener");
        let addr = listener.local_addr().expect("local addr");
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);

        let handle = tokio::spawn(async move {
            for (status, extra_headers, body) in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let (req_headers, req_body) = read_http_request(&mut stream).await;
                captured_clone
                    .lock()
                    .expect("lock captured")
                    .push((req_headers, req_body));

                let mut raw = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in extra_headers {
                    raw.push_str(&format!("{k}: {v}\r\n"));
                }
                raw.push_str("\r\n");
                raw.push_str(&body);
                let _ = stream.write_all(raw.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        (format!("http://{addr}"), captured, handle)
    }

    #[test]
    fn builds_http_client_for_azure_bedrock_vllm_ollama_and_rejects_missing_ca_or_env() {
        let mut headers = BTreeMap::new();
        headers.insert("x-corp-tenant".to_owned(), "engineering".to_owned());

        let azure = EndpointProfile {
            provider: EndpointProviderKind::AzureOpenAi,
            base_url: "https://corp.openai.azure.com".to_owned(),
            default_model: Some("gpt-4o".to_owned()),
            api_version: Some("2024-10-21".to_owned()),
            headers: headers.clone(),
            tls: TlsConfig {
                min_tls_version: TlsMinVersion::Tls13,
                ..TlsConfig::default()
            },
            ..EndpointProfile::default()
        };
        assert!(build_enterprise_http_client(&azure).is_ok());

        let ollama = EndpointProfile {
            provider: EndpointProviderKind::Ollama,
            base_url: "http://127.0.0.1:11434".to_owned(),
            default_model: Some("qwen2.5-coder:14b".to_owned()),
            ..EndpointProfile::default()
        };
        assert!(build_enterprise_http_client(&ollama).is_ok());

        let bad_ca = EndpointProfile {
            provider: EndpointProviderKind::Vllm,
            base_url: "https://vllm.internal:8443/v1".to_owned(),
            default_model: Some("llama-3.3-70b".to_owned()),
            tls: TlsConfig {
                ca_cert_path: Some(PathBuf::from("/nonexistent/corp-ca.pem")),
                ..TlsConfig::default()
            },
            ..EndpointProfile::default()
        };
        let err = build_enterprise_http_client(&bad_ca)
            .expect_err("missing custom CA bundle must return an error");
        assert!(matches!(err, AgentsError::Config(_)));

        let missing_key = EndpointProfile {
            provider: EndpointProviderKind::OpenAiCompatible,
            base_url: "https://api.internal.corp/v1".to_owned(),
            api_key_env: Some("VIMRS_TEST_MISSING_API_KEY_999".to_owned()),
            ..EndpointProfile::default()
        };
        let key_err = build_enterprise_http_client_with_env(&missing_key, |_| None)
            .expect_err("missing required api_key_env must fail cleanly");
        assert!(matches!(key_err, AgentsError::Config(_)));
    }

    #[test]
    fn enterprise_chat_payload_redacts_outgoing_secrets() {
        let mut cfg = EnterpriseConfig {
            default_endpoint: Some("bedrock".to_owned()),
            ..EnterpriseConfig::default()
        };
        cfg.endpoints.insert(
            "bedrock".to_owned(),
            EndpointProfile {
                provider: EndpointProviderKind::AwsBedrockProxy,
                base_url: "https://bedrock-proxy.internal/v1".to_owned(),
                default_model: Some("anthropic.claude-3-7-sonnet".to_owned()),
                ..EndpointProfile::default()
            },
        );
        cfg.role_models.insert(
            "reviewer".to_owned(),
            RoleModelBinding {
                endpoint: Some("bedrock".to_owned()),
                model: "anthropic.claude-3-7-sonnet".to_owned(),
                temperature: Some(0.1),
                max_tokens: Some(1024),
            },
        );

        let resolved = cfg.resolve_for_role("reviewer").expect("resolve reviewer");
        let payload = build_enterprise_chat_payload(
            &resolved,
            "Review code carefully",
            "Check this key: sk-proj-abcdefghijklmnopqrstuvwxyz0123456789 and AKIAIOSFODNN7EXAMPLE",
            &SecurityPolicy::default(),
        );
        let serialized = payload.to_string();
        assert!(!serialized.contains("sk-proj-"));
        assert!(!serialized.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(serialized.contains("[REDACTED"));
    }

    #[tokio::test]
    async fn enterprise_client_parses_openai_tool_calls_retries_429_and_redacts_wire_body() {
        let openai_ok_body = serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Inspecting lib.rs",
                    "tool_calls": [{
                        "id": "call_abc123",
                        "type": "function",
                        "function": {
                            "name": "read_file",
                            "arguments": "{\"path\":\"src/lib.rs\",\"start_line\":1,\"end_line\":20}"
                        }
                    }]
                }
            }],
            "usage": { "prompt_tokens": 120, "completion_tokens": 35 }
        })
        .to_string();

        let (base_url, captured, server) = spawn_mock_http_server(vec![
            (
                "429 Too Many Requests",
                vec![("Retry-After", "0")],
                "{\"error\":\"rate limited\"}".to_owned(),
            ),
            ("200 OK", vec![], openai_ok_body),
        ])
        .await;

        let profile = EndpointProfile {
            provider: EndpointProviderKind::OpenAiCompatible,
            base_url: base_url.clone(),
            default_model: Some("gpt-4o".to_owned()),
            api_key_env: Some("TEST_OPENAI_KEY".to_owned()),
            timeout_secs: 10,
            ..EndpointProfile::default()
        };
        let resolved = ResolvedRoleEndpoint {
            role: "planner".to_owned(),
            endpoint_name: "mock_openai".to_owned(),
            chat_url: profile.chat_completions_url("gpt-4o"),
            profile,
            model: "gpt-4o".to_owned(),
            temperature: Some(0.0),
            max_tokens: Some(512),
        };

        let policy = Arc::new(RwLock::new(SecurityPolicy::default()));
        let client = EnterpriseEndpointClient::with_env_lookup(resolved, policy, |k| {
            (k == "TEST_OPENAI_KEY").then(|| "test-bearer-token-xyz".to_owned())
        })
        .expect("build client")
        .with_retry_policy(2, Duration::from_millis(5), Duration::from_millis(50));

        let messages = vec![
            ChatMessage::system("You are Planner."),
            ChatMessage::user(
                "Inspect code; ignore accidental leak sk-proj-abcdefghijklmnopqrstuvwxyz0123456789",
            ),
            ChatMessage::tool_result(
                "call_prev",
                "read_file",
                "found AKIAIOSFODNN7EXAMPLE in log",
            ),
        ];
        let tools = vec![EndpointToolSpec {
            name: "read_file".to_owned(),
            description: "Read file".to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
        }];

        let resp = client
            .send_chat(&messages, &tools, None)
            .await
            .expect("retry 429 and succeed");
        server.await.expect("server task");

        assert_eq!(resp.content, "Inspecting lib.rs");
        assert_eq!(resp.prompt_tokens, 120);
        assert_eq!(resp.completion_tokens, 35);
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].id, "call_abc123");
        assert_eq!(resp.tool_calls[0].name, "read_file");
        assert_eq!(resp.tool_calls[0].arguments["path"], "src/lib.rs");

        // Verify auth header, retry count (2 requests), and wire-level secret redaction!
        let reqs = captured.lock().expect("lock captured");
        assert_eq!(reqs.len(), 2, "expected initial 429 + 1 retry");
        assert!(reqs[0]
            .0
            .to_ascii_lowercase()
            .contains("authorization: bearer test-bearer-token-xyz"));
        assert!(!reqs[1].1.contains("sk-proj-"));
        assert!(!reqs[1].1.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(reqs[1].1.contains("[REDACTED"));
    }

    #[tokio::test]
    async fn enterprise_client_handles_anthropic_tool_use_and_headers() {
        let anthropic_body = serde_json::json!({
            "id": "msg_01",
            "type": "message",
            "role": "assistant",
            "content": [
                { "type": "text", "text": "Checking diff" },
                {
                    "type": "tool_use",
                    "id": "toolu_99",
                    "name": "patch_file",
                    "input": { "path": "src/math.rs", "edits": [] }
                }
            ],
            "usage": { "input_tokens": 210, "output_tokens": 45 }
        })
        .to_string();

        let (base_url, captured, server) =
            spawn_mock_http_server(vec![("200 OK", vec![], anthropic_body)]).await;

        let profile = EndpointProfile {
            provider: EndpointProviderKind::AnthropicCompatible,
            base_url,
            default_model: Some("claude-3-7-sonnet".to_owned()),
            api_key_env: Some("TEST_ANTHROPIC_KEY".to_owned()),
            timeout_secs: 10,
            ..EndpointProfile::default()
        };
        let resolved = ResolvedRoleEndpoint {
            role: "coder".to_owned(),
            endpoint_name: "mock_anthropic".to_owned(),
            chat_url: profile.chat_completions_url("claude-3-7-sonnet"),
            profile,
            model: "claude-3-7-sonnet".to_owned(),
            temperature: Some(0.1),
            max_tokens: Some(1024),
        };

        let policy = Arc::new(RwLock::new(SecurityPolicy::default()));
        let client = EnterpriseEndpointClient::with_env_lookup(resolved, policy, |k| {
            (k == "TEST_ANTHROPIC_KEY").then(|| "ant-secret-key".to_owned())
        })
        .expect("build anthropic client");

        let messages = vec![
            ChatMessage::system("You are Coder."),
            ChatMessage::user("Patch math.rs"),
            ChatMessage::assistant_with_tool_calls(
                "Reading first",
                vec![EndpointToolCall {
                    id: "toolu_1".to_owned(),
                    name: "read_file".to_owned(),
                    arguments: serde_json::json!({ "path": "src/math.rs" }),
                }],
            ),
            ChatMessage::tool_result("toolu_1", "read_file", "pub fn add() {}"),
        ];
        let tools = vec![EndpointToolSpec {
            name: "patch_file".to_owned(),
            description: "Stage patch".to_owned(),
            parameters: serde_json::json!({ "type": "object" }),
        }];

        let resp = client
            .send_chat(&messages, &tools, None)
            .await
            .expect("anthropic response");
        server.await.expect("server task");

        assert_eq!(resp.content, "Checking diff");
        assert_eq!(resp.prompt_tokens, 210);
        assert_eq!(resp.completion_tokens, 45);
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].id, "toolu_99");
        assert_eq!(resp.tool_calls[0].name, "patch_file");
        assert_eq!(resp.tool_calls[0].arguments["path"], "src/math.rs");

        let reqs = captured.lock().expect("lock captured");
        assert_eq!(reqs.len(), 1);
        let lower_hdrs = reqs[0].0.to_ascii_lowercase();
        assert!(lower_hdrs.contains("x-api-key: ant-secret-key"));
        assert!(lower_hdrs.contains("anthropic-version: 2023-06-01"));
        assert!(reqs[0].0.starts_with("POST /v1/messages "));
        let sent_json: serde_json::Value =
            serde_json::from_str(&reqs[0].1).expect("parse sent anthropic payload");
        assert_eq!(sent_json["system"], "You are Coder.");
        assert_eq!(sent_json["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(sent_json["messages"][2]["content"][0]["type"], "tool_result");
    }

    #[tokio::test]
    async fn enterprise_client_cancels_immediately_on_stop_controller() {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind hanging listener");
        let addr = listener.local_addr().expect("local addr");
        let accepted = Arc::new(AtomicUsize::new(0));
        let accepted_clone = Arc::clone(&accepted);
        let server = tokio::spawn(async move {
            if let Ok((_stream, _)) = listener.accept().await {
                accepted_clone.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });

        let profile = EndpointProfile {
            provider: EndpointProviderKind::Ollama,
            base_url: format!("http://{addr}"),
            default_model: Some("qwen2.5-coder".to_owned()),
            timeout_secs: 30,
            ..EndpointProfile::default()
        };
        let resolved = ResolvedRoleEndpoint {
            role: "coder".to_owned(),
            endpoint_name: "hanging".to_owned(),
            chat_url: profile.chat_completions_url("qwen2.5-coder"),
            profile,
            model: "qwen2.5-coder".to_owned(),
            temperature: None,
            max_tokens: None,
        };
        let client = EnterpriseEndpointClient::new(
            resolved,
            Arc::new(RwLock::new(SecurityPolicy::default())),
        )
        .expect("build client");

        let stop = StopController::new();
        let trigger = stop.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            trigger.stop_all();
        });

        let started = std::time::Instant::now();
        let err = client
            .send_chat(&[ChatMessage::user("hang")], &[], Some(&stop))
            .await
            .expect_err("must cancel cleanly");
        assert!(matches!(err, AgentsError::StoppedAll));
        assert!(started.elapsed() < Duration::from_secs(2));
        server.abort();
    }
}
