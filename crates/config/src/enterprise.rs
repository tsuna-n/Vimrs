//! Enterprise LLM endpoint profiles, custom headers, TLS options, and per-role model selection
//! loaded from user `~/.config/vimrs/config.toml` and project `.vimrs/config.toml`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::ConfigError;

/// Default HTTP request timeout for enterprise LLM endpoints (seconds).
pub const DEFAULT_ENDPOINT_TIMEOUT_SECS: u64 = 60;

/// Supported enterprise and self-hosted LLM endpoint protocols.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointProviderKind {
    /// Generic OpenAI-compatible gateway (`/v1/chat/completions`).
    #[default]
    #[serde(
        rename = "openai_compatible",
        alias = "openai",
        alias = "open_ai_compatible"
    )]
    OpenAiCompatible,
    /// Azure OpenAI Service (`/openai/deployments/<deployment>/chat/completions?api-version=...`).
    #[serde(rename = "azure_openai", alias = "azure", alias = "azure_open_ai")]
    AzureOpenAi,
    /// AWS Bedrock OpenAI/Anthropic-compatible enterprise proxy gateway.
    #[serde(alias = "bedrock")]
    AwsBedrockProxy,
    /// Self-hosted vLLM inference server.
    Vllm,
    /// Local or intranet Ollama server (`http://127.0.0.1:11434`).
    Ollama,
    /// Anthropic Messages API-compatible enterprise gateway (`/v1/messages`).
    #[serde(alias = "anthropic")]
    AnthropicCompatible,
}

/// Minimum allowed TLS protocol version for custom enterprise endpoints.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TlsMinVersion {
    /// TLS 1.2 (widely compatible enterprise default).
    #[default]
    #[serde(alias = "1.2")]
    Tls12,
    /// Strict TLS 1.3 only.
    #[serde(alias = "1.3")]
    Tls13,
}

/// Enterprise TLS and proxy settings for an [`EndpointProfile`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TlsConfig {
    /// Path to an enterprise root CA certificate PEM bundle.
    pub ca_cert_path: Option<PathBuf>,
    /// Optional path to a PEM mTLS client certificate + private key identity.
    pub client_cert_path: Option<PathBuf>,
    /// Minimum TLS protocol version (`tls12` or `tls13`).
    pub min_tls_version: TlsMinVersion,
    /// Explicit opt-in to accept self-signed certificates on internal dev proxies (`false` by default).
    pub danger_accept_invalid_certs: bool,
    /// Optional HTTP/HTTPS/SOCKS5 corporate proxy URL.
    pub proxy_url: Option<String>,
}

impl Default for TlsConfig {
    fn default() -> Self {
        Self {
            ca_cert_path: None,
            client_cert_path: None,
            min_tls_version: TlsMinVersion::Tls12,
            danger_accept_invalid_certs: false,
            proxy_url: None,
        }
    }
}

/// Named custom/local LLM endpoint configured under `[enterprise.endpoints.<name>]`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EndpointProfile {
    /// Protocol dialect (`open_ai_compatible`, `azure_open_ai`, `aws_bedrock_proxy`, `vllm`, `ollama`, `anthropic_compatible`).
    pub provider: EndpointProviderKind,
    /// Base URL (e.g. `https://my-corp.openai.azure.com`, `http://127.0.0.1:11434`).
    pub base_url: String,
    /// Default model identifier when no role-specific model overrides it.
    pub default_model: Option<String>,
    /// Environment variable name holding the bearer / API key (secret values are never stored inline).
    pub api_key_env: Option<String>,
    /// Azure OpenAI `api-version` query parameter (e.g. `"2024-10-21"`).
    pub api_version: Option<String>,
    /// Azure OpenAI deployment name (defaults to selected model when omitted).
    pub deployment: Option<String>,
    /// Custom HTTP headers; values may reference environment variables via `${ENV_VAR}`.
    pub headers: BTreeMap<String, String>,
    /// TLS, custom CA, mTLS, and corporate proxy options.
    pub tls: TlsConfig,
    /// Per-request timeout in seconds (default `60`).
    pub timeout_secs: u64,
}

impl Default for EndpointProfile {
    fn default() -> Self {
        Self {
            provider: EndpointProviderKind::OpenAiCompatible,
            base_url: String::new(),
            default_model: None,
            api_key_env: None,
            api_version: None,
            deployment: None,
            headers: BTreeMap::new(),
            tls: TlsConfig::default(),
            timeout_secs: DEFAULT_ENDPOINT_TIMEOUT_SECS,
        }
    }
}

/// Custom `Debug` implementation redacting sensitive header values so secrets never leak to logs.
impl fmt::Debug for EndpointProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let safe_headers: BTreeMap<&str, &str> = self
            .headers
            .iter()
            .map(|(k, v)| {
                if Self::is_sensitive_header_name(k) {
                    (k.as_str(), "[REDACTED]")
                } else {
                    (k.as_str(), v.as_str())
                }
            })
            .collect();
        f.debug_struct("EndpointProfile")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("default_model", &self.default_model)
            .field("api_key_env", &self.api_key_env)
            .field("api_version", &self.api_version)
            .field("deployment", &self.deployment)
            .field("headers", &safe_headers)
            .field("tls", &self.tls)
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

impl EndpointProfile {
    /// Returns `true` when `header_name` likely carries a credential or authentication secret
    /// (used for `Debug` redaction and marking `HeaderValue::set_sensitive(true)`).
    #[must_use]
    pub fn is_sensitive_header_name(header_name: &str) -> bool {
        let lower = header_name.trim().to_ascii_lowercase();
        lower == "authorization"
            || lower == "api-key"
            || lower == "x-api-key"
            || lower.contains("auth")
            || lower.contains("key")
            || lower.contains("token")
            || lower.contains("secret")
            || lower.contains("cookie")
            || lower.contains("credential")
            || lower.contains("password")
    }

    /// Validates basic URL scheme, host presence, and timeout bounds.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidEnterpriseConfig`] if `base_url` is missing or invalid.
    pub fn validate(&self, profile_name: &str) -> Result<(), ConfigError> {
        let trimmed = self.base_url.trim();
        if trimmed.is_empty() {
            return Err(ConfigError::InvalidEnterpriseConfig(format!(
                "endpoint '{profile_name}' must specify a non-empty base_url"
            )));
        }
        let rest = if let Some(r) = trimmed.strip_prefix("https://") {
            r
        } else if let Some(r) = trimmed.strip_prefix("http://") {
            r
        } else {
            return Err(ConfigError::InvalidEnterpriseConfig(format!(
                "endpoint '{profile_name}' base_url must start with https:// or http://"
            )));
        };
        if rest.is_empty()
            || rest.starts_with('/')
            || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(ConfigError::InvalidEnterpriseConfig(format!(
                "endpoint '{profile_name}' base_url '{trimmed}' is malformed"
            )));
        }
        if self.timeout_secs == 0 {
            return Err(ConfigError::InvalidEnterpriseConfig(format!(
                "endpoint '{profile_name}' timeout_secs must be > 0"
            )));
        }
        Ok(())
    }

    /// Computes the effective chat/completions URL for `model`.
    ///
    /// URL-encodes Azure `deployment` and `api_version` components and prevents path doubling
    /// when `base_url` already terminates in `/chat/completions` or `/messages`.
    #[must_use]
    pub fn chat_completions_url(&self, model: &str) -> String {
        let base = self.base_url.trim().trim_end_matches('/');
        let base_path = base.split('?').next().unwrap_or(base).trim_end_matches('/');
        match self.provider {
            EndpointProviderKind::AzureOpenAi => {
                let version = percent_encode_component(
                    self.api_version
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .unwrap_or("2024-10-21"),
                );
                if base_path.ends_with("/chat/completions") {
                    if base.contains("api-version=") {
                        return base.to_owned();
                    }
                    let sep = if base.contains('?') { '&' } else { '?' };
                    return format!("{base}{sep}api-version={version}");
                }
                let deployment = percent_encode_component(
                    self.deployment
                        .as_deref()
                        .map(str::trim)
                        .filter(|d| !d.is_empty())
                        .unwrap_or_else(|| model.trim()),
                );
                format!(
                    "{base_path}/openai/deployments/{deployment}/chat/completions?api-version={version}"
                )
            }
            EndpointProviderKind::AnthropicCompatible => {
                if base_path.ends_with("/v1/messages") || base_path.ends_with("/messages") {
                    base.to_owned()
                } else if base_path.ends_with("/v1") {
                    format!("{base_path}/messages")
                } else {
                    format!("{base_path}/v1/messages")
                }
            }
            EndpointProviderKind::OpenAiCompatible
            | EndpointProviderKind::AwsBedrockProxy
            | EndpointProviderKind::Vllm
            | EndpointProviderKind::Ollama => {
                if base_path.ends_with("/v1/chat/completions")
                    || base_path.ends_with("/chat/completions")
                {
                    base.to_owned()
                } else if base_path.ends_with("/v1") {
                    format!("{base_path}/chat/completions")
                } else {
                    format!("{base_path}/v1/chat/completions")
                }
            }
        }
    }

    /// Resolves configured headers and optional `api_key_env` using `env_lookup` (lenient).
    #[must_use]
    pub fn resolve_headers(
        &self,
        env_lookup: impl Fn(&str) -> Option<String>,
    ) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for (name, raw_val) in &self.headers {
            out.insert(name.clone(), interpolate_env_vars(raw_val, &env_lookup));
        }

        if let Some(key_env) = self.api_key_env.as_deref().filter(|s| !s.trim().is_empty()) {
            if let Some(secret) = env_lookup(key_env.trim()).filter(|v| !v.is_empty()) {
                insert_provider_auth_header(self.provider, &mut out, secret);
            }
        }

        out
    }

    /// Resolves configured headers and required `api_key_env` strictly using `env_lookup`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidEnterpriseConfig`] if any `${ENV_VAR}` placeholder in
    /// custom headers cannot be resolved (or is empty), or if `api_key_env` is configured
    /// but unset/empty.
    pub fn resolve_headers_strict(
        &self,
        env_lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<BTreeMap<String, String>, ConfigError> {
        let mut out = BTreeMap::new();
        for (name, raw_val) in &self.headers {
            let resolved = interpolate_env_vars_strict(raw_val, &env_lookup).map_err(|err| {
                ConfigError::InvalidEnterpriseConfig(format!("header '{name}': {err}"))
            })?;
            out.insert(name.clone(), resolved);
        }

        if let Some(key_env) = self
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let secret = env_lookup(key_env)
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| {
                    ConfigError::InvalidEnterpriseConfig(format!(
                        "required api_key_env '{key_env}' is unset or empty"
                    ))
                })?;
            insert_provider_auth_header(self.provider, &mut out, secret);
        }

        Ok(out)
    }
}

fn insert_provider_auth_header(
    provider: EndpointProviderKind,
    out: &mut BTreeMap<String, String>,
    secret: String,
) {
    match provider {
        EndpointProviderKind::AzureOpenAi => {
            if !has_header_case_insensitive(out, "api-key") {
                out.insert("api-key".to_owned(), secret);
            }
        }
        EndpointProviderKind::AnthropicCompatible => {
            if !has_header_case_insensitive(out, "x-api-key") {
                out.insert("x-api-key".to_owned(), secret);
            }
        }
        EndpointProviderKind::OpenAiCompatible
        | EndpointProviderKind::AwsBedrockProxy
        | EndpointProviderKind::Vllm
        | EndpointProviderKind::Ollama => {
            if !has_header_case_insensitive(out, "authorization") {
                out.insert("Authorization".to_owned(), format!("Bearer {secret}"));
            }
        }
    }
}

fn has_header_case_insensitive(map: &BTreeMap<String, String>, target: &str) -> bool {
    map.keys().any(|k| k.eq_ignore_ascii_case(target))
}

fn percent_encode_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(*byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    out
}

/// Per-role model selection binding under `[enterprise.role_models.<role>]`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoleModelBinding {
    /// Optional endpoint key in [`EnterpriseConfig::endpoints`] (falls back to `default_endpoint`).
    pub endpoint: Option<String>,
    /// Model or deployment identifier (e.g. `"gpt-4o"`, `"claude-3-7-sonnet"`, `"qwen2.5-coder:32b"`).
    pub model: String,
    /// Optional sampling temperature override.
    pub temperature: Option<f32>,
    /// Optional max output tokens override.
    pub max_tokens: Option<u32>,
}

/// Fully resolved endpoint + model selection for a specific AI Team / Code Assist role.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedRoleEndpoint {
    /// Normalized role name (e.g. `"architect"`, `"reviewer"`, `"coder"`).
    pub role: String,
    /// Endpoint profile name from `[enterprise.endpoints]`.
    pub endpoint_name: String,
    /// Endpoint configuration profile.
    pub profile: EndpointProfile,
    /// Selected model name.
    pub model: String,
    /// Effective chat completion endpoint URL.
    pub chat_url: String,
    /// Optional sampling temperature override.
    pub temperature: Option<f32>,
    /// Optional max output token cap.
    pub max_tokens: Option<u32>,
}

/// Top-level enterprise endpoint and per-role model configuration (`[enterprise]` in `config.toml`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnterpriseConfig {
    /// Default endpoint profile name used when a role binding omits `endpoint`.
    pub default_endpoint: Option<String>,
    /// Named enterprise/local LLM endpoints (`azure`, `bedrock`, `vllm`, `ollama`, etc.).
    pub endpoints: BTreeMap<String, EndpointProfile>,
    /// Per-role model routing (e.g. `lead`, `architect`, `coder`, `reviewer`, `assist`, `inline`).
    #[serde(alias = "roles")]
    pub role_models: BTreeMap<String, RoleModelBinding>,
}

impl EnterpriseConfig {
    /// Resolves the effective endpoint profile and model for `role` (case-insensitive).
    #[must_use]
    pub fn resolve_for_role(&self, role: &str) -> Option<ResolvedRoleEndpoint> {
        let normalized = role.trim().to_ascii_lowercase();
        let binding = self
            .role_models
            .iter()
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(&normalized))
            .map(|(_, v)| v);

        let endpoint_name = binding
            .and_then(|b| b.endpoint.as_deref())
            .or(self.default_endpoint.as_deref())?;
        let profile = self.endpoints.get(endpoint_name)?.clone();

        let model = binding
            .map(|b| b.model.trim())
            .filter(|m| !m.is_empty())
            .or_else(|| {
                profile
                    .default_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
            })
            .or_else(|| {
                profile
                    .deployment
                    .as_deref()
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
            })?
            .to_owned();

        let chat_url = profile.chat_completions_url(&model);
        Some(ResolvedRoleEndpoint {
            role: normalized,
            endpoint_name: endpoint_name.to_owned(),
            profile,
            model,
            chat_url,
            temperature: binding.and_then(|b| b.temperature),
            max_tokens: binding.and_then(|b| b.max_tokens),
        })
    }

    /// Validates all configured endpoints and role-to-endpoint references.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidEnterpriseConfig`] on malformed URLs or dangling references.
    pub fn validate(&self) -> Result<(), ConfigError> {
        for (name, profile) in &self.endpoints {
            profile.validate(name)?;
        }
        if let Some(def) = &self.default_endpoint {
            if !self.endpoints.contains_key(def) {
                return Err(ConfigError::InvalidEnterpriseConfig(format!(
                    "default_endpoint '{def}' does not exist in [enterprise.endpoints]"
                )));
            }
        }
        for (role, binding) in &self.role_models {
            if let Some(ep) = &binding.endpoint {
                if !self.endpoints.contains_key(ep) {
                    return Err(ConfigError::InvalidEnterpriseConfig(format!(
                        "role_models.{role} references unknown endpoint '{ep}'"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Expands `${ENV_VAR}` placeholders in header values using `lookup`, failing cleanly if any
/// referenced environment variable is missing, empty, or malformed.
///
/// # Errors
///
/// Returns [`ConfigError::InvalidEnterpriseConfig`] on unclosed `${...}`, empty `${}`, or
/// missing/empty environment variable values.
pub fn interpolate_env_vars_strict(
    raw: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<String, ConfigError> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            return Err(ConfigError::InvalidEnterpriseConfig(
                "unclosed '${' environment placeholder".to_owned(),
            ));
        };
        let var_name = after[..end].trim();
        if var_name.is_empty() {
            return Err(ConfigError::InvalidEnterpriseConfig(
                "empty '${}' environment placeholder".to_owned(),
            ));
        }
        let val = lookup(var_name).filter(|v| !v.is_empty()).ok_or_else(|| {
            ConfigError::InvalidEnterpriseConfig(format!(
                "required environment variable '{var_name}' is unset or empty"
            ))
        })?;
        out.push_str(&val);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Expands `${ENV_VAR}` placeholders in header values using `lookup`, leaving unknown references intact.
#[must_use]
pub fn interpolate_env_vars(raw: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find('}') {
            let var_name = after[..end].trim();
            if !var_name.is_empty() {
                if let Some(val) = lookup(var_name) {
                    out.push_str(&val);
                } else {
                    out.push_str(&rest[start..start + 2 + end + 1]);
                }
            }
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enterprise_endpoints_support_azure_bedrock_vllm_ollama_tls_and_roles() {
        let toml_src = r#"
[enterprise]
default_endpoint = "ollama_local"

[enterprise.endpoints.azure_corp]
provider = "azure_open_ai"
base_url = "https://corp-eastus.openai.azure.com"
deployment = "gpt-4o-enterprise"
api_version = "2024-10-21"
api_key_env = "AZURE_OPENAI_API_KEY"
timeout_secs = 45

[enterprise.endpoints.azure_corp.headers]
X-Corp-Tenant = "eng-platform"
X-Trace-Token = "${CORP_TRACE_TOKEN}"

[enterprise.endpoints.azure_corp.tls]
ca_cert_path = "/etc/ssl/certs/corp-root.pem"
min_tls_version = "tls13"
proxy_url = "http://proxy.corp.internal:8080"

[enterprise.endpoints.bedrock_proxy]
provider = "aws_bedrock_proxy"
base_url = "https://bedrock-gw.internal.corp"
default_model = "anthropic.claude-3-7-sonnet"
api_key_env = "BEDROCK_PROXY_KEY"

[enterprise.endpoints.vllm_gpu]
provider = "vllm"
base_url = "https://vllm.gpu.internal/v1"
default_model = "Qwen/Qwen2.5-Coder-32B-Instruct"

[enterprise.endpoints.ollama_local]
provider = "ollama"
base_url = "http://127.0.0.1:11434"
default_model = "qwen2.5-coder:14b"

[enterprise.role_models.architect]
endpoint = "bedrock_proxy"
model = "anthropic.claude-3-7-sonnet"
temperature = 0.2

[enterprise.role_models.reviewer]
endpoint = "azure_corp"
model = "gpt-4o-enterprise"
max_tokens = 4096

[enterprise.role_models.coder]
endpoint = "vllm_gpu"
model = "Qwen/Qwen2.5-Coder-32B-Instruct"
"#;

        let cfg = crate::Config::from_toml(toml_src).expect("parse enterprise toml");
        cfg.enterprise.validate().expect("valid enterprise config");

        let rev = cfg
            .enterprise
            .resolve_for_role("Reviewer")
            .expect("reviewer resolved");
        assert_eq!(rev.endpoint_name, "azure_corp");
        assert_eq!(
            rev.chat_url,
            "https://corp-eastus.openai.azure.com/openai/deployments/gpt-4o-enterprise/chat/completions?api-version=2024-10-21"
        );
        assert_eq!(rev.profile.tls.min_tls_version, TlsMinVersion::Tls13);
        assert_eq!(
            rev.profile.tls.ca_cert_path,
            Some(PathBuf::from("/etc/ssl/certs/corp-root.pem"))
        );

        let headers = rev.profile.resolve_headers(|var| match var {
            "AZURE_OPENAI_API_KEY" => Some("az-secret-999".to_owned()),
            "CORP_TRACE_TOKEN" => Some("trace-abc".to_owned()),
            _ => None,
        });
        assert_eq!(
            headers.get("api-key").map(String::as_str),
            Some("az-secret-999")
        );
        assert_eq!(
            headers.get("X-Trace-Token").map(String::as_str),
            Some("trace-abc")
        );
        assert_eq!(
            headers.get("X-Corp-Tenant").map(String::as_str),
            Some("eng-platform")
        );

        // Debug representation must redact sensitive headers.
        let dbg = format!("{:?}", rev.profile);
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("CORP_TRACE_TOKEN"));

        // Default fallback resolves ollama_local for unmapped role.
        let default_role = cfg
            .enterprise
            .resolve_for_role("helper")
            .expect("default endpoint fallback");
        assert_eq!(default_role.endpoint_name, "ollama_local");
        assert_eq!(
            default_role.chat_url,
            "http://127.0.0.1:11434/v1/chat/completions"
        );
        assert_eq!(default_role.model, "qwen2.5-coder:14b");
    }

    #[test]
    fn url_encodes_azure_fields_prevents_url_doubling_and_fails_on_missing_env() {
        let azure = EndpointProfile {
            provider: EndpointProviderKind::AzureOpenAi,
            base_url: "https://corp.openai.azure.com/".to_owned(),
            deployment: Some("team/gpt 4o+prod".to_owned()),
            api_version: Some("2024-10-21&evil=1".to_owned()),
            api_key_env: Some("MISSING_AZURE_KEY".to_owned()),
            ..EndpointProfile::default()
        };
        assert_eq!(
            azure.chat_completions_url("ignored"),
            "https://corp.openai.azure.com/openai/deployments/team%2Fgpt%204o%2Bprod/chat/completions?api-version=2024-10-21%26evil%3D1"
        );
        let err = azure
            .resolve_headers_strict(|_| None)
            .expect_err("missing api_key_env must fail strictly");
        assert!(err.to_string().contains("MISSING_AZURE_KEY"));

        // Prevent `/chat/completions` and `/messages` URL doubling.
        let openai_full = EndpointProfile {
            provider: EndpointProviderKind::OpenAiCompatible,
            base_url: "https://gateway.corp.internal/v1/chat/completions/".to_owned(),
            ..EndpointProfile::default()
        };
        assert_eq!(
            openai_full.chat_completions_url("gpt-4o"),
            "https://gateway.corp.internal/v1/chat/completions"
        );

        let ollama_custom = EndpointProfile {
            provider: EndpointProviderKind::Ollama,
            base_url: "http://127.0.0.1:11434/custom/chat/completions".to_owned(),
            ..EndpointProfile::default()
        };
        assert_eq!(
            ollama_custom.chat_completions_url("qwen"),
            "http://127.0.0.1:11434/custom/chat/completions"
        );

        let anthropic_full = EndpointProfile {
            provider: EndpointProviderKind::AnthropicCompatible,
            base_url: "https://anthropic.corp.internal/v1/messages".to_owned(),
            ..EndpointProfile::default()
        };
        assert_eq!(
            anthropic_full.chat_completions_url("claude-3-7-sonnet"),
            "https://anthropic.corp.internal/v1/messages"
        );

        // Missing `${ENV_VAR}` in custom headers fails strictly.
        let mut hdrs = BTreeMap::new();
        hdrs.insert(
            "X-Corp-Auth".to_owned(),
            "Token ${UNSET_CORP_TOKEN}".to_owned(),
        );
        let with_hdr = EndpointProfile {
            provider: EndpointProviderKind::Vllm,
            base_url: "https://vllm.internal/v1".to_owned(),
            headers: hdrs,
            ..EndpointProfile::default()
        };
        let hdr_err = with_hdr
            .resolve_headers_strict(|_| None)
            .expect_err("missing ${ENV_VAR} header must fail strictly");
        assert!(hdr_err.to_string().contains("UNSET_CORP_TOKEN"));

        let ok_hdrs = with_hdr
            .resolve_headers_strict(|k| (k == "UNSET_CORP_TOKEN").then(|| "tok-123".to_owned()))
            .expect("resolved strict headers");
        assert_eq!(
            ok_hdrs.get("X-Corp-Auth").map(String::as_str),
            Some("Token tok-123")
        );
    }
}
