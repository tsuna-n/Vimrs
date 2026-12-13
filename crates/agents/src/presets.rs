//! Auto-detection of locally installed official AI CLIs and Safe Mode readiness probing.
//!
//! Probes installed official binaries (`agy`, `codex`, `claude`, `opencode`), verifies policy
//! eligibility and required API key environment variables, and selects the preferred provider
//! for AI Code Assist.
//!
//! Zero `egui` deps, zero `unsafe`, zero `unwrap`/`expect` in library code, 0% idle CPU.

use std::path::PathBuf;

use crate::compliance::{
    probe_binary_on_path, AuthMode, BinaryVerifier, ComplianceGuard, LoginCommand,
    OfficialProvider, OsBinaryVerifier, PolicyDecision,
};

/// High-level readiness classification for a [`DetectedProvider`], suitable for UI badges.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProviderReadiness {
    /// Binary is installed, policy-allowed, and required environment variables are configured.
    Ready,
    /// Binary is installed and policy-allowed, but a required API key env var is missing/empty.
    NeedsApiKey,
    /// Binary is installed, but `(provider, recommended_auth)` is blocked by Safe Mode policy.
    PolicyBlocked,
    /// Official CLI binary was not found on `PATH`.
    NotInstalled,
}

impl ProviderReadiness {
    /// Short human-readable badge label for UI status pills (zero emojis).
    #[must_use]
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::NeedsApiKey => "Needs API Key",
            Self::PolicyBlocked => "Blocked",
            Self::NotInstalled => "Not found",
        }
    }
}

/// Returns the environment variable required for `(provider, auth)` in Safe Mode, if any.
///
/// Safe Mode never reads OAuth tokens, cookies, or credential files on disk; this check only
/// applies to explicit `AuthMode::ApiKey` configurations where the official CLI reads an API
/// key from the process environment.
#[must_use]
pub const fn required_env_var_for_auth(
    provider: OfficialProvider,
    auth: AuthMode,
) -> Option<&'static str> {
    match (provider, auth) {
        (OfficialProvider::Claude, AuthMode::ApiKey) => Some("ANTHROPIC_API_KEY"),
        (OfficialProvider::Codex, AuthMode::ApiKey) => Some("OPENAI_API_KEY"),
        _ => None,
    }
}

/// Runtime detection and Safe Mode compliance summary for one official AI CLI provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedProvider {
    /// Official provider identifier (`agy`, `codex`, `claude`, `opencode`).
    pub provider: OfficialProvider,
    /// `true` if the official binary was found on `PATH`.
    pub installed: bool,
    /// Resolved executable path when `installed == true`.
    pub binary_path: Option<PathBuf>,
    /// Verified `<binary> --version` output when checked asynchronously.
    pub version: Option<String>,
    /// Recommended Safe Mode authentication mode for automated orchestration.
    pub recommended_auth: AuthMode,
    /// `true` if `(provider, recommended_auth)` is permitted by `policies.toml`.
    pub policy_allowed: bool,
    /// `true` if all environment credentials required by `(provider, recommended_auth)`
    /// (such as `ANTHROPIC_API_KEY` for `Claude` with `AuthMode::ApiKey`) are non-empty.
    ///
    /// Never reads, stores, or logs secret values — checks presence and non-emptiness only.
    pub env_ready: bool,
    /// Human-readable Safe Mode policy or environment note.
    pub policy_note: String,
    /// Official interactive CLI login command for terminal auth.
    pub login_command: LoginCommand,
}

impl DetectedProvider {
    /// Returns `true` if this provider is installed on disk, allowed by Safe Mode policy,
    /// and has any required API key environment variables configured.
    #[must_use]
    pub const fn is_ready_for_orchestration(&self) -> bool {
        self.installed && self.policy_allowed && self.env_ready
    }

    /// Returns `true` if this provider is installed and policy-allowed, but missing a required
    /// API key environment variable (for example `ANTHROPIC_API_KEY` for `claude` + `api_key`).
    #[must_use]
    pub const fn needs_api_key(&self) -> bool {
        self.installed && self.policy_allowed && !self.env_ready
    }

    /// Returns the environment variable required for `(provider, recommended_auth)`, if any.
    #[must_use]
    pub const fn required_env_var(&self) -> Option<&'static str> {
        required_env_var_for_auth(self.provider, self.recommended_auth)
    }

    /// Classifies this provider into a [`ProviderReadiness`] state for UI badges and tooltips.
    #[must_use]
    pub const fn readiness(&self) -> ProviderReadiness {
        if !self.installed {
            ProviderReadiness::NotInstalled
        } else if !self.policy_allowed {
            ProviderReadiness::PolicyBlocked
        } else if !self.env_ready {
            ProviderReadiness::NeedsApiKey
        } else {
            ProviderReadiness::Ready
        }
    }

    /// Concise status badge label (`"Ready"`, `"Needs API Key"`, `"Blocked"`, or `"Not found"`).
    #[must_use]
    pub const fn status_label(&self) -> &'static str {
        self.readiness().badge_label()
    }

    /// Human-readable explanation when this provider is not ready, or `None` when ready.
    #[must_use]
    pub fn readiness_reason(&self) -> Option<String> {
        match self.readiness() {
            ProviderReadiness::Ready => None,
            ProviderReadiness::NotInstalled => Some(format!(
                "Official '{}' CLI binary not found on PATH.",
                self.provider.binary_name()
            )),
            ProviderReadiness::PolicyBlocked => Some(self.policy_note.clone()),
            ProviderReadiness::NeedsApiKey => {
                if let Some(env_var) = self.required_env_var() {
                    Some(format!(
                        "Set {env_var} in the environment to use {} ({}) in Code Assist.",
                        self.provider.display_name(),
                        self.recommended_auth
                    ))
                } else {
                    Some("Required API key environment variable is not set.".to_string())
                }
            }
        }
    }
}

/// Fast synchronous `PATH` scan of all official Safe Mode providers without spawning processes.
///
/// Suitable for UI startup and settings panels (0% idle CPU, sub-millisecond).
#[must_use]
pub fn probe_installed_providers_fast(guard: &ComplianceGuard) -> Vec<DetectedProvider> {
    OfficialProvider::ALL
        .iter()
        .copied()
        .map(|provider| {
            let binary_path = probe_binary_on_path(provider);
            let installed = binary_path.is_some();
            build_detected_provider(guard, provider, installed, binary_path, None)
        })
        .collect()
}

/// Asynchronous provider probe that checks `PATH` and runs `<binary> --version` concurrently
/// via [`OsBinaryVerifier`] for every installed official CLI.
pub async fn probe_installed_providers_verified(guard: &ComplianceGuard) -> Vec<DetectedProvider> {
    let fast = probe_installed_providers_fast(guard);
    let verifier = OsBinaryVerifier;

    let futures_list = fast.into_iter().map(|mut entry| async move {
        if entry.installed {
            match verifier
                .verify(entry.provider.binary_name(), entry.provider)
                .await
            {
                Ok(verified) => {
                    entry.binary_path = Some(verified.resolved_path);
                    entry.version = Some(verified.version_output);
                }
                Err(err) => {
                    entry.policy_note = format!("{} (version check: {err})", entry.policy_note);
                }
            }
        }
        entry
    });

    futures::future::join_all(futures_list).await
}

/// Selects the best installed, policy-allowed [`OfficialProvider`] for AI Code Assist.
#[must_use]
pub fn preferred_assist_provider(detected: &[DetectedProvider]) -> Option<OfficialProvider> {
    const PRIORITY: [OfficialProvider; 4] = [
        OfficialProvider::Agy,
        OfficialProvider::Codex,
        OfficialProvider::OpenCode,
        OfficialProvider::Claude,
    ];
    for provider in PRIORITY {
        if detected
            .iter()
            .any(|d| d.provider == provider && d.is_ready_for_orchestration())
        {
            return Some(provider);
        }
    }
    detected
        .iter()
        .find(|d| d.is_ready_for_orchestration())
        .map(|d| d.provider)
}

fn env_var_is_non_empty(key: &str) -> bool {
    std::env::var_os(key).is_some_and(|val| {
        val.to_str()
            .map_or(!val.is_empty(), |text| !text.trim().is_empty())
    })
}

fn build_detected_provider(
    guard: &ComplianceGuard,
    provider: OfficialProvider,
    installed: bool,
    binary_path: Option<PathBuf>,
    version: Option<String>,
) -> DetectedProvider {
    build_detected_provider_with_env(
        guard,
        provider,
        installed,
        binary_path,
        version,
        env_var_is_non_empty,
    )
}

fn build_detected_provider_with_env<F>(
    guard: &ComplianceGuard,
    provider: OfficialProvider,
    installed: bool,
    binary_path: Option<PathBuf>,
    version: Option<String>,
    env_is_non_empty: F,
) -> DetectedProvider
where
    F: Fn(&str) -> bool,
{
    let recommended_auth = provider.default_safe_auth();
    let decision = guard.evaluate_policy(provider, recommended_auth);
    let policy_allowed = decision.is_allowed();
    let mut policy_note = match decision {
        PolicyDecision::Allowed { reason, .. }
        | PolicyDecision::AllowedWithRateLimit { reason, .. }
        | PolicyDecision::BlockedInOrchestration { reason, .. }
        | PolicyDecision::Blocked { reason, .. } => reason,
    };

    let required_env = required_env_var_for_auth(provider, recommended_auth);
    let env_ready = required_env.is_none_or(&env_is_non_empty);
    if let Some(env_var) = required_env {
        if !env_ready {
            policy_note.push_str(&format!(
                " (Needs API Key: requires {env_var} in environment)"
            ));
        }
    }

    DetectedProvider {
        provider,
        installed,
        binary_path,
        version,
        recommended_auth,
        policy_allowed,
        env_ready,
        policy_note,
        login_command: provider.login_command(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compliance::PolicyTable;

    fn mock_detected(installed: &[OfficialProvider]) -> Vec<DetectedProvider> {
        OfficialProvider::ALL
            .iter()
            .copied()
            .map(|provider| {
                let is_inst = installed.contains(&provider);
                DetectedProvider {
                    provider,
                    installed: is_inst,
                    binary_path: is_inst
                        .then(|| PathBuf::from(format!("/usr/bin/{}", provider.binary_name()))),
                    version: is_inst.then(|| format!("{} 1.0.0", provider.binary_name())),
                    recommended_auth: provider.default_safe_auth(),
                    policy_allowed: true,
                    env_ready: true,
                    policy_note: "Allowed".to_string(),
                    login_command: provider.login_command(),
                }
            })
            .collect()
    }

    #[test]
    fn fast_probe_returns_all_four_official_providers_with_safe_defaults() {
        let guard = ComplianceGuard::new(PolicyTable::bundled_default().expect("policies"));
        let detected = probe_installed_providers_fast(&guard);
        assert_eq!(detected.len(), 4);
        for d in &detected {
            assert!(
                d.policy_allowed,
                "default safe auth for {} should be policy-allowed",
                d.provider
            );
            if d.provider != OfficialProvider::Claude {
                assert!(
                    d.env_ready,
                    "default interactive auth for {} should not require an API key env var",
                    d.provider
                );
            }
        }
    }

    #[test]
    fn claude_env_ready_checks_anthropic_api_key_without_leaking_value() {
        let guard = ComplianceGuard::new(PolicyTable::bundled_default().expect("policies"));

        // Installed `claude` WITHOUT `ANTHROPIC_API_KEY` -> env_ready == false, NeedsApiKey.
        let missing = build_detected_provider_with_env(
            &guard,
            OfficialProvider::Claude,
            true,
            Some(PathBuf::from("/usr/local/bin/claude")),
            Some("claude 1.0.0".to_string()),
            |_| false,
        );
        assert!(missing.installed);
        assert!(missing.policy_allowed);
        assert!(!missing.env_ready);
        assert!(!missing.is_ready_for_orchestration());
        assert!(missing.needs_api_key());
        assert_eq!(missing.readiness(), ProviderReadiness::NeedsApiKey);
        assert_eq!(missing.status_label(), "Needs API Key");
        assert_eq!(missing.required_env_var(), Some("ANTHROPIC_API_KEY"));
        assert!(missing.policy_note.contains("ANTHROPIC_API_KEY"));
        assert!(missing
            .readiness_reason()
            .expect("reason present")
            .contains("ANTHROPIC_API_KEY"));

        // Installed `claude` WITH non-empty `ANTHROPIC_API_KEY` -> env_ready == true, Ready.
        let configured = build_detected_provider_with_env(
            &guard,
            OfficialProvider::Claude,
            true,
            Some(PathBuf::from("/usr/local/bin/claude")),
            Some("claude 1.0.0".to_string()),
            |key| key == "ANTHROPIC_API_KEY",
        );
        assert!(configured.env_ready);
        assert!(configured.is_ready_for_orchestration());
        assert!(!configured.needs_api_key());
        assert_eq!(configured.readiness(), ProviderReadiness::Ready);
        assert_eq!(configured.status_label(), "Ready");
        assert_eq!(configured.readiness_reason(), None);
        assert!(!configured.policy_note.contains("Needs API Key"));

        // Uninstalled `claude` without key -> NotInstalled (not NeedsApiKey).
        let not_installed = build_detected_provider_with_env(
            &guard,
            OfficialProvider::Claude,
            false,
            None,
            None,
            |_| false,
        );
        assert!(!not_installed.env_ready);
        assert!(!not_installed.is_ready_for_orchestration());
        assert!(!not_installed.needs_api_key());
        assert_eq!(not_installed.readiness(), ProviderReadiness::NotInstalled);
        assert_eq!(not_installed.status_label(), "Not found");

        // Policy-blocked installed provider -> PolicyBlocked ("Blocked").
        let mut policy_blocked = configured.clone();
        policy_blocked.policy_allowed = false;
        assert!(!policy_blocked.is_ready_for_orchestration());
        assert!(!policy_blocked.needs_api_key());
        assert_eq!(policy_blocked.readiness(), ProviderReadiness::PolicyBlocked);
        assert_eq!(policy_blocked.status_label(), "Blocked");
        assert!(policy_blocked.readiness_reason().is_some());

        // Verify env var mapping across all official providers & auth modes.
        assert_eq!(
            required_env_var_for_auth(OfficialProvider::Claude, AuthMode::ApiKey),
            Some("ANTHROPIC_API_KEY")
        );
        assert_eq!(
            required_env_var_for_auth(OfficialProvider::Codex, AuthMode::ApiKey),
            Some("OPENAI_API_KEY")
        );
        assert_eq!(
            required_env_var_for_auth(OfficialProvider::Codex, AuthMode::ChatGpt),
            None
        );
        assert_eq!(
            required_env_var_for_auth(OfficialProvider::Agy, AuthMode::Google),
            None
        );
        assert_eq!(
            required_env_var_for_auth(OfficialProvider::OpenCode, AuthMode::Other),
            None
        );
    }

    #[test]
    fn preferred_assist_provider_respects_priority_and_skips_missing_api_key() {
        let two = mock_detected(&[OfficialProvider::Agy, OfficialProvider::OpenCode]);
        assert_eq!(preferred_assist_provider(&two), Some(OfficialProvider::Agy));

        // agy + opencode ready, claude installed but missing ANTHROPIC_API_KEY.
        let mut detected = mock_detected(&[
            OfficialProvider::Agy,
            OfficialProvider::OpenCode,
            OfficialProvider::Claude,
        ]);
        for entry in &mut detected {
            if entry.provider == OfficialProvider::Claude {
                entry.env_ready = false;
            }
        }
        assert_eq!(
            preferred_assist_provider(&detected),
            Some(OfficialProvider::Agy)
        );

        // When ONLY claude is installed and missing ANTHROPIC_API_KEY -> None.
        let mut claude_only = mock_detected(&[OfficialProvider::Claude]);
        for entry in &mut claude_only {
            if entry.provider == OfficialProvider::Claude {
                entry.env_ready = false;
            }
        }
        assert_eq!(preferred_assist_provider(&claude_only), None);

        // Once ANTHROPIC_API_KEY is configured (`env_ready == true`), Assist selects claude.
        for entry in &mut claude_only {
            if entry.provider == OfficialProvider::Claude {
                entry.env_ready = true;
            }
        }
        assert_eq!(
            preferred_assist_provider(&claude_only),
            Some(OfficialProvider::Claude)
        );
    }
}
