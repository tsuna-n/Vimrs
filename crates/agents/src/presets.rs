//! Auto-detection of locally installed official AI CLIs and one-click compliant team presets.
//!
//! Eliminates manual TOML editing and missing-binary errors by probing installed official
//! binaries (`agy`, `codex`, `claude`, `opencode`) and dynamically building ready-to-connect
//! [`TeamConfig`] presets with correct default ACP arguments and Safe Mode auth modes.
//!
//! Zero `egui` deps, zero `unsafe`, zero `unwrap`/`expect` in library code, 0% idle CPU.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::compliance::{
    probe_binary_on_path, AuthMode, BinaryVerifier, ComplianceGuard, LoginCommand,
    OfficialProvider, OsBinaryVerifier, PolicyDecision,
};
use crate::team::{ChannelConfig, SafetyLevel, TeamConfig, TeamMember, TeamMode};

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
    /// Human-readable Safe Mode policy or environment note.
    pub policy_note: String,
    /// Official interactive CLI login command for terminal auth.
    pub login_command: LoginCommand,
}

impl DetectedProvider {
    /// Returns `true` if this provider is installed on disk and allowed in ACP orchestration.
    #[must_use]
    pub const fn is_ready_for_orchestration(&self) -> bool {
        self.installed && self.policy_allowed
    }
}

/// Built-in one-click team presets for Quick Start and the New Team wizard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TeamPresetId {
    /// Single-agent fast assistant (Lead mode — no `@mention` needed).
    QuickSolo,
    /// Automatically builds a balanced team from all installed compliant CLIs.
    SmartAuto,
    /// Web & UI feature development squad (`lead` mode with `#frontend` & `#review`).
    WebDevSquad,
    /// Structured bug-hunting & code review (`debate` 3 rounds with `#bugs`).
    BugfixReview,
    /// Parallel multi-perspective brainstorming (`parallel` mode with `#ideas`).
    ParallelBrainstorm,
    /// Manual `@mention`-controlled team chat (`chat` mode).
    ManualChat,
}

impl TeamPresetId {
    /// All built-in presets in recommended display order.
    pub const ALL: [Self; 6] = [
        Self::SmartAuto,
        Self::QuickSolo,
        Self::WebDevSquad,
        Self::BugfixReview,
        Self::ParallelBrainstorm,
        Self::ManualChat,
    ];

    /// Default filesystem slug for `.agents/teams/<slug>.toml`.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::QuickSolo => "quick-solo",
            Self::SmartAuto => "smart-team",
            Self::WebDevSquad => "web-squad",
            Self::BugfixReview => "review-squad",
            Self::ParallelBrainstorm => "brainstorm-team",
            Self::ManualChat => "custom-team",
        }
    }

    /// Concise display title for preset cards and menus.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::QuickSolo => "Quick Solo Assistant",
            Self::SmartAuto => "Smart Auto Team",
            Self::WebDevSquad => "Web & Feature Squad",
            Self::BugfixReview => "Bugfix & Code Review",
            Self::ParallelBrainstorm => "Parallel Brainstorm",
            Self::ManualChat => "Manual @Mention Chat",
        }
    }

    /// One-line explanation shown underneath the preset title.
    #[must_use]
    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::QuickSolo => "Single installed AI agent ready immediately — just type and send.",
            Self::SmartAuto => "Automatically combines every installed compliant CLI into a Lead + Workers squad.",
            Self::WebDevSquad => "Lead plans and delegates to Coder and Reviewer across #general, #frontend, and #review.",
            Self::BugfixReview => "Agents critique and verify fixes across 3 structured Debate rounds.",
            Self::ParallelBrainstorm => "Runs all agents concurrently in one round to compare approaches fast.",
            Self::ManualChat => "Agents reply only when explicitly addressed via @name, @role, or @all.",
        }
    }

    /// Default collaboration mode for this preset.
    #[must_use]
    pub const fn default_mode(self) -> TeamMode {
        match self {
            Self::QuickSolo | Self::SmartAuto | Self::WebDevSquad => TeamMode::Lead,
            Self::BugfixReview => TeamMode::Debate,
            Self::ParallelBrainstorm => TeamMode::Parallel,
            Self::ManualChat => TeamMode::Chat,
        }
    }
}

/// Fast synchronous `PATH` scan of all official Safe Mode providers without spawning processes.
///
/// Suitable for UI startup and onboarding panels (0% idle CPU, sub-millisecond).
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

/// Selects the best installed, policy-allowed [`OfficialProvider`] for single-agent tasks
/// (such as Quick Solo or AI Code Assist).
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

/// Constructs a ready-to-connect [`TeamMember`] for `provider` with its default ACP arguments,
/// Safe Mode authentication mode, and distinct badge color.
#[must_use]
pub fn default_member_for_provider(
    provider: OfficialProvider,
    role: &str,
    is_lead: bool,
) -> TeamMember {
    named_member_for_provider(provider.binary_name(), provider, role, is_lead)
}

fn named_member_for_provider(
    name: &str,
    provider: OfficialProvider,
    role: &str,
    is_lead: bool,
) -> TeamMember {
    let args: Vec<String> = provider
        .default_acp_args()
        .iter()
        .map(|arg| (*arg).to_string())
        .collect();
    TeamMember {
        name: name.to_string(),
        role: role.to_string(),
        role_aliases: Vec::new(),
        provider: Some(provider),
        auth: provider.default_safe_auth(),
        command: provider.binary_name().to_string(),
        args,
        env: BTreeMap::new(),
        color: provider_accent_color(provider).to_string(),
        system_prompt: None,
        is_lead,
        use_worktree: false,
    }
}

/// Builds a validated, Safe-Mode-compliant [`TeamConfig`] for `preset`, dynamically prioritizing
/// locally installed & policy-allowed providers from `detected`.
///
/// Behavior by installed provider count:
/// - **2+ installed CLIs**: assigns distinct installed providers to roles (e.g., `agy` + `opencode`).
/// - **1 installed CLI**: uses that CLI directly for solo/manual/smart teams, or pairs two
///   distinct role personas (`<cli>-lead` & `<cli>-reviewer`) on multi-agent Debate/Squad/Parallel
///   presets so one-click start never fails with `BinaryNotFound`.
/// - **0 installed CLIs**: falls back to compliant starter defaults so the UI remains editable.
#[must_use]
pub fn build_preset_team(
    preset: TeamPresetId,
    detected: &[DetectedProvider],
    safety: SafetyLevel,
) -> TeamConfig {
    let ready: Vec<OfficialProvider> = ordered_ready_providers(detected);
    let members = build_members_for_preset(preset, &ready);
    let channels = build_channels_for_preset(preset);

    TeamConfig {
        name: preset.slug().to_string(),
        description: preset.subtitle().to_string(),
        mode: preset.default_mode(),
        safety,
        limits: safety.recommended_limits(),
        worktree_per_agent: false,
        members,
        channels,
    }
}

fn build_detected_provider(
    guard: &ComplianceGuard,
    provider: OfficialProvider,
    installed: bool,
    binary_path: Option<PathBuf>,
    version: Option<String>,
) -> DetectedProvider {
    let recommended_auth = provider.default_safe_auth();
    let decision = guard.evaluate_policy(provider, recommended_auth);
    let policy_allowed = decision.is_allowed();
    let mut policy_note = match decision {
        PolicyDecision::Allowed { reason, .. }
        | PolicyDecision::AllowedWithRateLimit { reason, .. }
        | PolicyDecision::BlockedInOrchestration { reason, .. }
        | PolicyDecision::Blocked { reason, .. } => reason,
    };

    if provider == OfficialProvider::Claude
        && recommended_auth == AuthMode::ApiKey
        && std::env::var_os("ANTHROPIC_API_KEY").is_none_or(|v| v.is_empty())
    {
        policy_note.push_str(" (requires ANTHROPIC_API_KEY in environment)");
    }

    DetectedProvider {
        provider,
        installed,
        binary_path,
        version,
        recommended_auth,
        policy_allowed,
        policy_note,
        login_command: provider.login_command(),
    }
}

fn ordered_ready_providers(detected: &[DetectedProvider]) -> Vec<OfficialProvider> {
    let mut ready = Vec::new();
    const ORDER: [OfficialProvider; 4] = [
        OfficialProvider::Codex,
        OfficialProvider::Agy,
        OfficialProvider::OpenCode,
        OfficialProvider::Claude,
    ];
    for prov in ORDER {
        if detected
            .iter()
            .any(|d| d.provider == prov && d.is_ready_for_orchestration())
        {
            ready.push(prov);
        }
    }
    ready
}

fn build_members_for_preset(
    preset: TeamPresetId,
    ready: &[OfficialProvider],
) -> Vec<TeamMember> {
    match preset {
        TeamPresetId::QuickSolo => {
            let provider = ready
                .first()
                .copied()
                .unwrap_or(OfficialProvider::Agy);
            vec![default_member_for_provider(provider, "lead", true)]
        }
        TeamPresetId::SmartAuto => match ready {
            [] => vec![
                default_member_for_provider(OfficialProvider::Agy, "lead", true),
                default_member_for_provider(OfficialProvider::OpenCode, "reviewer", false),
            ],
            [only] => vec![default_member_for_provider(*only, "lead", true)],
            many => assign_roles_to_providers(many, &["lead", "coder", "reviewer", "researcher"]),
        },
        TeamPresetId::WebDevSquad => match ready {
            [] => vec![
                default_member_for_provider(OfficialProvider::Codex, "lead", true),
                default_member_for_provider(OfficialProvider::Agy, "coder", false),
                default_member_for_provider(OfficialProvider::OpenCode, "reviewer", false),
            ],
            [only] => vec![
                named_member_for_provider(
                    &format!("{}-lead", only.binary_name()),
                    *only,
                    "lead",
                    true,
                ),
                named_member_for_provider(
                    &format!("{}-reviewer", only.binary_name()),
                    *only,
                    "reviewer",
                    false,
                ),
            ],
            many => assign_roles_to_providers(many, &["lead", "coder", "reviewer", "tester"]),
        },
        TeamPresetId::BugfixReview => match ready {
            [] => vec![
                default_member_for_provider(OfficialProvider::Codex, "debugger", true),
                default_member_for_provider(OfficialProvider::OpenCode, "reviewer", false),
            ],
            [only] => vec![
                named_member_for_provider(
                    &format!("{}-debugger", only.binary_name()),
                    *only,
                    "debugger",
                    true,
                ),
                named_member_for_provider(
                    &format!("{}-reviewer", only.binary_name()),
                    *only,
                    "reviewer",
                    false,
                ),
            ],
            many => assign_roles_to_providers(many, &["debugger", "reviewer", "tester", "architect"]),
        },
        TeamPresetId::ParallelBrainstorm => match ready {
            [] => vec![
                default_member_for_provider(OfficialProvider::Codex, "architect", true),
                default_member_for_provider(OfficialProvider::Agy, "researcher", false),
            ],
            [only] => vec![
                named_member_for_provider(
                    &format!("{}-architect", only.binary_name()),
                    *only,
                    "architect",
                    true,
                ),
                named_member_for_provider(
                    &format!("{}-researcher", only.binary_name()),
                    *only,
                    "researcher",
                    false,
                ),
            ],
            many => {
                assign_roles_to_providers(many, &["architect", "researcher", "reviewer", "planner"])
            }
        },
        TeamPresetId::ManualChat => match ready {
            [] => vec![
                default_member_for_provider(OfficialProvider::Agy, "architect", true),
                default_member_for_provider(OfficialProvider::OpenCode, "coder", false),
            ],
            [only] => vec![default_member_for_provider(*only, "architect", true)],
            many => {
                assign_roles_to_providers(many, &["architect", "coder", "reviewer", "researcher"])
            }
        },
    }
}

fn assign_roles_to_providers(
    providers: &[OfficialProvider],
    roles: &[&str],
) -> Vec<TeamMember> {
    providers
        .iter()
        .enumerate()
        .map(|(idx, &prov)| {
            let role = roles.get(idx).copied().unwrap_or("coder");
            default_member_for_provider(prov, role, idx == 0)
        })
        .collect()
}

fn build_channels_for_preset(preset: TeamPresetId) -> Vec<ChannelConfig> {
    match preset {
        TeamPresetId::QuickSolo | TeamPresetId::ManualChat => vec![ChannelConfig::general()],
        TeamPresetId::SmartAuto => vec![
            ChannelConfig::general(),
            ChannelConfig {
                name: "review".to_string(),
                description: "Focused code review & verification".to_string(),
                mode: Some(TeamMode::Debate),
                members: Vec::new(),
            },
        ],
        TeamPresetId::WebDevSquad => vec![
            ChannelConfig::general(),
            ChannelConfig {
                name: "frontend".to_string(),
                description: "UI, styling, and interaction tasks".to_string(),
                mode: None,
                members: Vec::new(),
            },
            ChannelConfig {
                name: "review".to_string(),
                description: "Structured code review (3 debate rounds)".to_string(),
                mode: Some(TeamMode::Debate),
                members: Vec::new(),
            },
        ],
        TeamPresetId::BugfixReview => vec![
            ChannelConfig::general(),
            ChannelConfig {
                name: "bugs".to_string(),
                description: "Root-cause analysis & regression checks".to_string(),
                mode: Some(TeamMode::Debate),
                members: Vec::new(),
            },
        ],
        TeamPresetId::ParallelBrainstorm => vec![
            ChannelConfig::general(),
            ChannelConfig {
                name: "ideas".to_string(),
                description: "Compare multiple approaches in parallel".to_string(),
                mode: Some(TeamMode::Parallel),
                members: Vec::new(),
            },
        ],
    }
}

const fn provider_accent_color(provider: OfficialProvider) -> &'static str {
    match provider {
        OfficialProvider::Codex => "#10B981",
        OfficialProvider::Agy => "#6366F1",
        OfficialProvider::OpenCode => "#38BDF8",
        OfficialProvider::Claude => "#F59E0B",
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
                    policy_note: "Allowed".to_string(),
                    login_command: provider.login_command(),
                }
            })
            .collect()
    }

    #[test]
    fn builds_valid_compliant_presets_for_zero_one_two_and_four_installed_clis() {
        let guard = ComplianceGuard::new(PolicyTable::bundled_default().expect("policies"));

        // 0 installed CLIs -> falls back cleanly to valid compliant starter members with ACP args.
        let zero = mock_detected(&[]);
        for preset in TeamPresetId::ALL {
            let team = build_preset_team(preset, &zero, SafetyLevel::Standard);
            team.validate().expect("0-cli preset validates");
            assert!(
                team.audit_compliance(&guard)
                    .iter()
                    .all(|r| r.is_allowed_in_orchestration()),
                "preset {preset:?} must be 100% compliant"
            );
            for member in &team.members {
                assert!(
                    !member.args.is_empty(),
                    "preset {preset:?} member '{}' must have default ACP args",
                    member.name
                );
            }
        }

        // 1 installed CLI (agy only) -> QuickSolo has 1 member, BugfixReview creates 2 agy personas.
        let one = mock_detected(&[OfficialProvider::Agy]);
        let solo = build_preset_team(TeamPresetId::QuickSolo, &one, SafetyLevel::Standard);
        assert_eq!(solo.members.len(), 1);
        assert_eq!(solo.members[0].provider, Some(OfficialProvider::Agy));
        assert_eq!(solo.members[0].args, vec!["acp"]);
        assert_eq!(solo.mode, TeamMode::Lead);

        let bugfix = build_preset_team(TeamPresetId::BugfixReview, &one, SafetyLevel::Standard);
        bugfix.validate().expect("1-cli bugfix validates");
        assert_eq!(bugfix.members.len(), 2);
        assert!(bugfix
            .members
            .iter()
            .all(|m| m.provider == Some(OfficialProvider::Agy)));
        assert_ne!(bugfix.members[0].name, bugfix.members[1].name);

        // 2 installed CLIs (agy + opencode, matching this machine) -> uses both without codex/claude.
        let two = mock_detected(&[OfficialProvider::Agy, OfficialProvider::OpenCode]);
        let smart = build_preset_team(TeamPresetId::SmartAuto, &two, SafetyLevel::Standard);
        smart.validate().expect("2-cli smart validates");
        let names: Vec<&str> = smart.members.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["agy", "opencode"]);
        assert_eq!(smart.members[0].args, vec!["acp"]);
        assert_eq!(smart.members[1].args, vec!["acp"]);
        assert_eq!(preferred_assist_provider(&two), Some(OfficialProvider::Agy));

        // 4 installed CLIs -> includes all 4 distinct official providers.
        let four = mock_detected(&OfficialProvider::ALL);
        let squad = build_preset_team(TeamPresetId::WebDevSquad, &four, SafetyLevel::Strict);
        squad.validate().expect("4-cli squad validates");
        assert_eq!(squad.members.len(), 4);
        assert_eq!(squad.limits, SafetyLevel::Strict.recommended_limits());
        assert_eq!(
            squad
                .find_member("codex")
                .expect("codex present")
                .args,
            vec!["--acp"]
        );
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
        }
    }
}
