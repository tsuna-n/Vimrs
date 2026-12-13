//! Enterprise secret protection: sensitive file filtering ([`SecurityPolicy`]) and
//! regex-based outgoing LLM payload secret redaction ([`SecretRedactor`]).

use std::borrow::Cow;
use std::fmt;
use std::path::{Component, Path};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Project/user security guardrails persisted under `[security]` in `config.toml` or `.vimrs/config.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    /// Block AI tools (`read_file`, `grep_search`, `@file`, Code Assist, Copilot) from reading
    /// sensitive files (`.env*`, `*.pem`, `*.key`, `*secret*`, `*credential*`, `.git/config`,
    /// SSH keys) unless explicitly listed in `whitelist`.
    pub block_sensitive_files: bool,
    /// Scrub API keys, tokens, credentials, and private key blocks from outgoing LLM prompts.
    pub redact_outgoing_secrets: bool,
    /// Require explicit human-in-the-loop UI approval before executing any shell command.
    pub require_shell_confirmation: bool,
    /// Explicitly whitelisted workspace-relative file paths or glob patterns (e.g.
    /// `"docs/secret-example.md"`, `"fixtures/*.env.example"`).
    pub whitelist: Vec<String>,
    /// Additional enterprise glob patterns blocked alongside built-in sensitive rules.
    #[serde(alias = "blocked_globs")]
    pub extra_blocked_patterns: Vec<String>,
}

impl SecurityConfig {
    /// Merges a project-level `[security]` overlay onto this user-level [`SecurityConfig`]
    /// without allowing the project to weaken any security guardrail:
    /// - Boolean guardrails (`block_sensitive_files`, `redact_outgoing_secrets`,
    ///   `require_shell_confirmation`) can only stay `true` or become `true` (`user || project`).
    /// - `extra_blocked_patterns` are unioned (deduplicated) so a project can only add blocks.
    /// - `whitelist` remains strictly authoritative from the user config so an untrusted
    ///   repository cannot silently whitelist `.env`, `**`, or SSH keys.
    #[must_use]
    pub fn merge_project_non_weakening(&self, project: &Self) -> Self {
        let mut extra_blocked_patterns = self.extra_blocked_patterns.clone();
        for pat in &project.extra_blocked_patterns {
            if !extra_blocked_patterns
                .iter()
                .any(|existing| existing == pat)
            {
                extra_blocked_patterns.push(pat.clone());
            }
        }
        Self {
            block_sensitive_files: self.block_sensitive_files || project.block_sensitive_files,
            redact_outgoing_secrets: self.redact_outgoing_secrets
                || project.redact_outgoing_secrets,
            require_shell_confirmation: self.require_shell_confirmation
                || project.require_shell_confirmation,
            whitelist: self.whitelist.clone(),
            extra_blocked_patterns,
        }
    }
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            block_sensitive_files: true,
            redact_outgoing_secrets: true,
            require_shell_confirmation: true,
            whitelist: Vec::new(),
            extra_blocked_patterns: Vec::new(),
        }
    }
}

/// Explanation of which security rule blocked access to a sensitive file path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SensitivePathReason {
    /// Dotenv environment file (`.env`, `.env.*`, `.envrc`).
    DotEnv,
    /// Cryptographic key/certificate material (`*.pem`, `*.key`, `*.p12`, `*.pfx`, `*.jks`, `*.kdbx`, `*.ppk`).
    PrivateKeyExtension,
    /// File or directory name containing `secret`.
    SecretFileName,
    /// File or directory name containing `credential`.
    CredentialFileName,
    /// Git configuration or credential store (`.git/config`, `.git/credentials`).
    GitConfig,
    /// SSH directory or private key (`id_rsa`, `id_ed25519`, `id_ecdsa`, `id_dsa`, `.ssh/*`).
    SshKey,
    /// Cloud or package manager credential configuration (`.netrc`, `.npmrc`, `.pypirc`, `.kube/config`, `.docker/config.json`).
    AuthConfig,
    /// Blocked by an explicit `security.extra_blocked_patterns` glob rule.
    CustomPattern(String),
}

impl fmt::Display for SensitivePathReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DotEnv => f.write_str("blocked sensitive environment file (.env*)"),
            Self::PrivateKeyExtension => {
                f.write_str("blocked private key or certificate file (*.pem/*.key/*.p12/*.pfx)")
            }
            Self::SecretFileName => f.write_str("blocked sensitive secret file (*secret*)"),
            Self::CredentialFileName => {
                f.write_str("blocked sensitive credential file (*credential*)")
            }
            Self::GitConfig => f.write_str("blocked sensitive git config (.git/config)"),
            Self::SshKey => f.write_str("blocked SSH key or .ssh configuration"),
            Self::AuthConfig => f.write_str("blocked sensitive auth/registry config file"),
            Self::CustomPattern(pat) => {
                write!(f, "blocked by custom security policy pattern '{pat}'")
            }
        }
    }
}

/// Evaluates workspace file access against built-in and project-configured sensitive file rules.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SecurityPolicy {
    config: SecurityConfig,
}

impl SecurityPolicy {
    /// Creates a [`SecurityPolicy`] from [`SecurityConfig`].
    #[must_use]
    pub const fn from_config(config: SecurityConfig) -> Self {
        Self { config }
    }

    /// Returns the underlying [`SecurityConfig`].
    #[must_use]
    pub const fn config(&self) -> &SecurityConfig {
        &self.config
    }

    /// Returns `true` if outgoing LLM payloads should be scrubbed with [`SecretRedactor`].
    #[must_use]
    pub const fn redact_outgoing_secrets(&self) -> bool {
        self.config.redact_outgoing_secrets
    }

    /// Returns `true` if `run_command` requires explicit human confirmation in the UI.
    #[must_use]
    pub const fn require_shell_confirmation(&self) -> bool {
        self.config.require_shell_confirmation
    }

    /// Validates whether AI tools (`read_file`, `grep_search`, `@file`, Code Assist, Copilot) are
    /// permitted to read `path`.
    ///
    /// Resolves symlinks on disk when present so symlinks pointing at `.env`, `.git/config`, or
    /// `~/.ssh/id_rsa` cannot bypass the filter.
    ///
    /// # Errors
    ///
    /// Returns [`SensitivePathReason`] when the path (or its canonical symlink target) matches a
    /// sensitive file rule and is not explicitly whitelisted in `security.whitelist`.
    pub fn check_path(
        &self,
        workspace_root: Option<&Path>,
        path: &Path,
    ) -> Result<(), SensitivePathReason> {
        if !self.config.block_sensitive_files {
            return Ok(());
        }

        let effective_path: Cow<'_, Path> = match workspace_root {
            Some(root) if path.is_relative() => Cow::Owned(root.join(path)),
            _ => Cow::Borrowed(path),
        };

        let rel_logical = normalize_relative_for_policy(workspace_root, &effective_path);
        let logical_whitelisted = self.is_whitelisted(&rel_logical);

        // Also inspect canonical symlink target if the file exists on disk.
        let canonical = std::fs::canonicalize(&effective_path).ok();
        let canonical_root = workspace_root.and_then(|root| std::fs::canonicalize(root).ok());
        if let Some(canon_path) = canonical.as_deref() {
            let rel_canon = normalize_relative_for_policy(
                canonical_root.as_deref().or(workspace_root),
                canon_path,
            );
            let canon_whitelisted = self.is_whitelisted(&rel_canon);
            if let Some(reason) = self.match_sensitive_path(canon_path, &rel_canon) {
                if !(logical_whitelisted && canon_whitelisted) {
                    return Err(reason);
                }
            }
        }

        if let Some(reason) = self.match_sensitive_path(&effective_path, &rel_logical) {
            if !logical_whitelisted {
                return Err(reason);
            }
        }

        Ok(())
    }

    /// Validates whether AI tools may access `path` within `workspace_root`, resolving relative
    /// paths against `workspace_root` before symlink and sensitive-file checks.
    ///
    /// # Errors
    ///
    /// Returns a human-readable explanation of the matching sensitive file rule.
    pub fn check_path_in_workspace(
        &self,
        path: &Path,
        workspace_root: &Path,
    ) -> Result<(), String> {
        let candidate: Cow<'_, Path> = if path.is_relative() {
            Cow::Owned(workspace_root.join(path))
        } else {
            Cow::Borrowed(path)
        };
        self.check_path(Some(workspace_root), &candidate)
            .map_err(|reason| reason.to_string())
    }

    /// Convenience boolean helper returning `true` when `path` is blocked for AI reads.
    #[must_use]
    pub fn is_blocked(&self, workspace_root: Option<&Path>, path: &Path) -> bool {
        self.check_path(workspace_root, path).is_err()
    }

    fn is_whitelisted(&self, normalized_rel: &str) -> bool {
        if normalized_rel.is_empty() || normalized_rel.starts_with('/') {
            return false;
        }
        let rel_lower = normalized_rel.to_ascii_lowercase();
        self.config.whitelist.iter().any(|pattern| {
            let pat = pattern
                .trim()
                .replace('\\', "/")
                .trim_start_matches("./")
                .to_ascii_lowercase();
            !pat.is_empty() && glob_match(&pat, &rel_lower)
        })
    }

    fn match_sensitive_path(
        &self,
        raw_path: &Path,
        normalized_rel: &str,
    ) -> Option<SensitivePathReason> {
        let norm_full = normalize_slashes(raw_path).to_ascii_lowercase();
        let rel_lower = normalized_rel.to_ascii_lowercase();

        let segments: Vec<String> = raw_path
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
                _ => None,
            })
            .collect();
        let file_name = segments.last().map(String::as_str).unwrap_or("");

        // 1. `.env`, `.env.*`, `.envrc`
        if file_name == ".env"
            || file_name.starts_with(".env.")
            || file_name == ".envrc"
            || file_name.ends_with(".env")
        {
            return Some(SensitivePathReason::DotEnv);
        }

        // 2. Key/certificate file extensions (`*.pem`, `*.key`, `*.p12`, `*.pfx`, `*.jks`, `*.kdbx`, `*.ppk`, `*.pkcs8`)
        if matches_any_suffix(
            file_name,
            &[
                ".pem", ".key", ".p12", ".pfx", ".jks", ".kdbx", ".ppk", ".pkcs8",
            ],
        ) {
            return Some(SensitivePathReason::PrivateKeyExtension);
        }

        // 3. `.git/config` and `.git/credentials`
        for pair in segments.windows(2) {
            if pair[0] == ".git" && (pair[1] == "config" || pair[1] == "credentials") {
                return Some(SensitivePathReason::GitConfig);
            }
            if pair[0] == ".docker" && pair[1] == "config.json" {
                return Some(SensitivePathReason::AuthConfig);
            }
            if pair[0] == ".kube" && pair[1] == "config" {
                return Some(SensitivePathReason::AuthConfig);
            }
            if pair[0] == ".aws" && (pair[1] == "credentials" || pair[1] == "config") {
                return Some(SensitivePathReason::CredentialFileName);
            }
        }

        // 4. SSH directories & private keys (`.ssh/*`, `id_rsa*`, `id_ed25519*`, `id_ecdsa*`, `id_dsa*`, `authorized_keys`)
        if segments.iter().any(|s| s == ".ssh")
            || file_name == "authorized_keys"
            || file_name == "known_hosts"
            || file_name == "id_rsa"
            || file_name == "id_ed25519"
            || file_name == "id_ecdsa"
            || file_name == "id_dsa"
            || file_name == "id_xmss"
            || file_name.starts_with("id_rsa.")
            || file_name.starts_with("id_ed25519.")
            || file_name.starts_with("id_ecdsa.")
            || file_name.starts_with("id_dsa.")
        {
            return Some(SensitivePathReason::SshKey);
        }

        // 5. `*secret*` and `*credential*` anywhere in path segments
        if segments.iter().any(|s| s.contains("secret")) {
            return Some(SensitivePathReason::SecretFileName);
        }
        if segments.iter().any(|s| s.contains("credential")) {
            return Some(SensitivePathReason::CredentialFileName);
        }

        // 6. Standard auth/package config files
        if matches!(
            file_name,
            ".netrc" | "_netrc" | ".npmrc" | ".pypirc" | "kubeconfig" | ".htpasswd"
        ) {
            return Some(SensitivePathReason::AuthConfig);
        }

        // 7. Extra enterprise deny patterns
        for raw_pat in &self.config.extra_blocked_patterns {
            let pat = raw_pat
                .trim()
                .replace('\\', "/")
                .trim_start_matches("./")
                .to_ascii_lowercase();
            if pat.is_empty() {
                continue;
            }
            if glob_match(&pat, file_name)
                || glob_match(&pat, &rel_lower)
                || glob_match(&pat, &norm_full)
            {
                return Some(SensitivePathReason::CustomPattern(raw_pat.clone()));
            }
        }

        None
    }
}

fn matches_any_suffix(name: &str, suffixes: &[&str]) -> bool {
    suffixes.iter().any(|suffix| name.ends_with(suffix))
}

fn normalize_slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn normalize_relative_for_policy(workspace_root: Option<&Path>, path: &Path) -> String {
    let candidate = if let Some(root) = workspace_root {
        if let Ok(rel) = path.strip_prefix(root) {
            rel
        } else {
            path
        }
    } else {
        path
    };

    let mut parts = Vec::new();
    let mut is_abs = false;
    for comp in candidate.components() {
        match comp {
            Component::RootDir => is_abs = true,
            Component::Prefix(p) => {
                is_abs = true;
                parts.push(p.as_os_str().to_string_lossy().into_owned());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = parts.pop();
            }
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
        }
    }
    if is_abs {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    }
}

/// Simple wildcard matcher supporting `*` (any chars except `/`), `**` (any chars including `/`),
/// and `?` (single char).
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_match_dp(&p, &t)
}

fn glob_match_dp(p: &[char], t: &[char]) -> bool {
    let m = p.len();
    let n = t.len();
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;

    for i in 1..=m {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }

    for i in 1..=m {
        let is_double_star = i >= 2 && p[i - 1] == '*' && p[i - 2] == '*';
        for j in 1..=n {
            if p[i - 1] == '*' {
                // Single `*` matches anything except `/`; `**` matches across `/`.
                let can_consume = is_double_star || t[j - 1] != '/';
                dp[i][j] = dp[i - 1][j] || (can_consume && dp[i][j - 1]);
            } else if p[i - 1] == '?' {
                dp[i][j] = t[j - 1] != '/' && dp[i - 1][j - 1];
            } else {
                dp[i][j] = p[i - 1] == t[j - 1] && dp[i - 1][j - 1];
            }
        }
    }

    dp[m][n]
}

/// Summary returned by [`SecretRedactor::redact_with_report`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedactionReport {
    /// Scrubbed payload safe to send to an LLM endpoint or subprocess.
    pub text: String,
    /// Total number of secret occurrences replaced.
    pub redactions_count: usize,
    /// Distinct secret rule tags matched (e.g. `"API_KEY"`, `"PRIVATE_KEY"`).
    pub matched_rules: Vec<&'static str>,
}

struct RedactionRule {
    tag: &'static str,
    regex: Regex,
    replacement: &'static str,
    preserve_groups: bool,
}

static REDACTION_RULES: OnceLock<Vec<RedactionRule>> = OnceLock::new();

fn compiled_redaction_rules() -> &'static [RedactionRule] {
    REDACTION_RULES.get_or_init(|| {
        let specs: &[(&str, &str, &str, bool)] = &[
            (
                "PRIVATE_KEY",
                r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----.*?-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----",
                "[REDACTED:PRIVATE_KEY]",
                false,
            ),
            (
                "API_KEY",
                r"\b(?:sk-(?:ant-|proj-|live-|test-|or-)?[A-Za-z0-9_\-]{16,}|sk_(?:live|test)_[A-Za-z0-9_\-]{12,})\b",
                "[REDACTED:API_KEY]",
                false,
            ),
            (
                "GITHUB_TOKEN",
                r"\b(?:(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b",
                "[REDACTED:GITHUB_TOKEN]",
                false,
            ),
            (
                "AWS_KEY",
                r"\b(?:AKIA|ASIA|AIDA|AROA)[0-9A-Z]{16}\b",
                "[REDACTED:AWS_KEY]",
                false,
            ),
            (
                "GOOGLE_TOKEN",
                r"\b(?:AIza[0-9A-Za-z_\-]{30,}|ya29\.[0-9A-Za-z_\-]{20,})\b",
                "[REDACTED:GOOGLE_TOKEN]",
                false,
            ),
            (
                "SERVICE_TOKEN",
                r"\b(?:xox[baprs]-[0-9A-Za-z\-]{10,}|glpat-[0-9A-Za-z_\-]{16,}|npm_[A-Za-z0-9]{20,}|pypi-[A-Za-z0-9_\-]{20,})\b",
                "[REDACTED:SERVICE_TOKEN]",
                false,
            ),
            (
                "JWT",
                r"\beyJ[A-Za-z0-9_\-]{10,}\.eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\b",
                "[REDACTED:JWT]",
                false,
            ),
            (
                "AUTH_HEADER",
                r"(?i)((?:authorization\s*[:=]\s*)?(?:bearer|basic)\s+)([A-Za-z0-9._\-+/=]{8,})",
                "${1}[REDACTED:AUTH_HEADER]",
                true,
            ),
            (
                "URL_SECRET",
                r"([a-z][a-z0-9+\-.]*://[^:/\s@]+:)([^@\s/]{4,})(@)",
                "${1}[REDACTED:URL_SECRET]${3}",
                true,
            ),
            (
                "SECRET_ASSIGNMENT",
                r#"(?i)\b([a-z0-9_]*(?:api_?key|secret|password|passwd|private_?key|access_?token|auth_?token|client_?secret|session_?token)[a-z0-9_]*)\s*([:=])\s*(['"]?)([^\s'",;}{)\]]{8,})(['"]?)"#,
                "${1}${2}${3}[REDACTED:SECRET]${5}",
                true,
            ),
            (
                "TOKEN_ASSIGNMENT",
                r#"(?i)\b((?:[a-z0-9_]+_)?token)\s*([:=])\s*(['"]?)([^\s'",;}{)\]]{6,})(['"]?)"#,
                "${1}${2}${3}[REDACTED:TOKEN]${5}",
                true,
            ),
        ];

        specs
            .iter()
            .filter_map(|&(tag, pat, replacement, preserve_groups)| {
                Regex::new(pat).ok().map(|regex| RedactionRule {
                    tag,
                    regex,
                    replacement,
                    preserve_groups,
                })
            })
            .collect()
    })
}

/// Regex-based secret redactor applied to outgoing LLM payloads and tool outputs.
#[derive(Clone, Copy, Debug, Default)]
pub struct SecretRedactor;

impl SecretRedactor {
    /// Masks secrets in `input` and returns a [`RedactionReport`] preserving original formatting.
    #[must_use]
    pub fn redact_with_report(input: &str) -> RedactionReport {
        if input.is_empty() {
            return RedactionReport {
                text: String::new(),
                redactions_count: 0,
                matched_rules: Vec::new(),
            };
        }

        let mut current = input.to_owned();
        let mut total_count = 0usize;
        let mut matched_rules: Vec<&'static str> = Vec::new();

        for rule in compiled_redaction_rules() {
            let mut rule_hits = 0usize;
            let next = rule
                .regex
                .replace_all(&current, |caps: &regex::Captures<'_>| {
                    let full = caps.get(0).map_or("", |m| m.as_str());
                    if full.contains("[REDACTED") {
                        return full.to_owned();
                    }
                    rule_hits += 1;
                    if rule.preserve_groups {
                        let mut expanded = String::new();
                        caps.expand(rule.replacement, &mut expanded);
                        expanded
                    } else {
                        rule.replacement.to_owned()
                    }
                });

            if rule_hits > 0 {
                total_count = total_count.saturating_add(rule_hits);
                matched_rules.push(rule.tag);
                current = next.into_owned();
            }
        }

        RedactionReport {
            text: current,
            redactions_count: total_count,
            matched_rules,
        }
    }

    /// Scrubs secrets from `input`, returning the redacted text directly.
    #[must_use]
    pub fn redact(input: &str) -> String {
        Self::redact_with_report(input).text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn security_policy_blocks_all_default_sensitive_files() {
        let policy = SecurityPolicy::default();
        let root = Path::new("/workspace/repo");

        let blocked = [
            "/workspace/repo/.env",
            "/workspace/repo/.env.local",
            "/workspace/repo/.env.production",
            "/workspace/repo/certs/server.pem",
            "/workspace/repo/certs/tls.key",
            "/workspace/repo/config/app_secret.yaml",
            "/workspace/repo/secrets/db.toml",
            "/workspace/repo/aws/credentials.json",
            "/workspace/repo/.git/config",
            "/workspace/repo/.ssh/id_ed25519",
            "/home/user/.ssh/id_rsa",
            "/workspace/repo/keys/id_ecdsa",
            "/workspace/repo/.npmrc",
        ];

        for path in blocked {
            assert!(
                policy.check_path(Some(root), Path::new(path)).is_err(),
                "expected sensitive path to be blocked: {path}"
            );
        }

        let allowed = [
            "/workspace/repo/src/main.rs",
            "/workspace/repo/Cargo.toml",
            "/workspace/repo/README.md",
            "/workspace/repo/src/auth_handler.rs",
        ];
        for path in allowed {
            assert!(
                policy.check_path(Some(root), Path::new(path)).is_ok(),
                "expected ordinary source path to be allowed: {path}"
            );
        }
    }

    #[test]
    fn security_policy_honors_explicit_project_whitelist_and_custom_blocks() {
        let cfg = SecurityConfig {
            whitelist: vec![
                "docs/secret-guide.md".to_owned(),
                "fixtures/*.env.example".to_owned(),
            ],
            extra_blocked_patterns: vec!["*.corp-vault".to_owned()],
            ..SecurityConfig::default()
        };
        let policy = SecurityPolicy::from_config(cfg);
        let root = Path::new("/repo");

        assert!(policy
            .check_path(Some(root), Path::new("/repo/docs/secret-guide.md"))
            .is_ok());
        assert!(policy
            .check_path(Some(root), Path::new("/repo/fixtures/dev.env.example"))
            .is_ok());
        // Still blocks real .env and other secret files not in whitelist
        assert!(policy
            .check_path(Some(root), Path::new("/repo/.env"))
            .is_err());
        assert!(policy
            .check_path(Some(root), Path::new("/repo/prod_secret.yaml"))
            .is_err());
        // Blocks custom enterprise pattern
        assert!(matches!(
            policy.check_path(Some(root), Path::new("/repo/prod.corp-vault")),
            Err(SensitivePathReason::CustomPattern(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn security_policy_blocks_symlink_pointing_to_sensitive_file() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let env_file = dir.path().join(".env");
        std::fs::write(&env_file, "API_KEY=supersecret12345\n").expect("write .env");
        let decoy = dir.path().join("notes.txt");
        symlink(&env_file, &decoy).expect("create symlink");

        let policy = SecurityPolicy::default();
        assert!(
            policy.check_path(Some(dir.path()), &decoy).is_err(),
            "symlink to .env must be blocked"
        );
    }

    #[test]
    fn secret_redactor_masks_api_keys_private_keys_jwts_and_urls() {
        let payload = concat!(
            "OPENAI_API_KEY=sk-proj-abc1234567890XYZ987654\n",
            "GITHUB=ghp_1234567890abcdef1234567890abcdef\n",
            "AWS=AKIAIOSFODNN7EXAMPLE\n",
            "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature123456\n",
            "DB=postgres://admin:SuperSecretPass99@db.corp.internal:5432/prod\n",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAtoken\n-----END RSA PRIVATE KEY-----\n",
            "safe_code = 42;\n"
        );

        let report = SecretRedactor::redact_with_report(payload);
        assert!(report.redactions_count >= 6);
        assert!(!report.text.contains("sk-proj-abc1234567890XYZ987654"));
        assert!(!report.text.contains("ghp_1234567890abcdef1234567890abcdef"));
        assert!(!report.text.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!report.text.contains("SuperSecretPass99"));
        assert!(!report.text.contains("MIIEpAIBAAKCAQEAtoken"));
        assert!(report.text.contains("[REDACTED:PRIVATE_KEY]"));
        assert!(report.text.contains("[REDACTED:API_KEY]"));
        assert!(report.text.contains("[REDACTED:GITHUB_TOKEN]"));
        assert!(report.text.contains("[REDACTED:AWS_KEY]"));
        assert!(report.text.contains("[REDACTED:URL_SECRET]"));
        assert!(report.text.contains("safe_code = 42;"));
    }

    #[cfg(unix)]
    #[test]
    fn check_path_in_workspace_resolves_relative_symlinks_against_workspace_root() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let env_file = dir.path().join(".env");
        std::fs::write(&env_file, "SECRET=topsecret12345\n").expect("write .env");
        let decoy = dir.path().join("readme_link.txt");
        symlink(&env_file, &decoy).expect("create symlink");
        std::fs::write(dir.path().join("safe.rs"), "fn ok() {}\n").expect("write safe.rs");

        let policy = SecurityPolicy::default();
        // Relative symlink path must resolve against workspace_root, not process CWD.
        assert!(
            policy
                .check_path_in_workspace(Path::new("readme_link.txt"), dir.path())
                .is_err(),
            "relative symlink pointing to .env must be blocked"
        );
        assert!(
            policy
                .check_path(Some(dir.path()), Path::new("readme_link.txt"))
                .is_err(),
            "check_path must also resolve relative symlink against workspace_root"
        );
        assert!(policy
            .check_path_in_workspace(Path::new("safe.rs"), dir.path())
            .is_ok());
    }

    #[test]
    fn secret_redactor_masks_stripe_keys_pgp_blocks_and_bare_token_assignments() {
        let live_fixture = format!("{}_{}_{}", "sk", "live", "synthetic0000000000000001");
        let test_fixture = format!("{}_{}_{}", "sk", "test", "synthetic0000000000000002");
        let payload = format!(
            concat!(
                "stripe_live = {live}\n",
                "stripe_test = {test}\n",
                "-----BEGIN PGP PRIVATE KEY BLOCK-----\n",
                "Version: GnuPG v2\n",
                "lQOYBGPgpSecretPayloadData==\n",
                "-----END PGP PRIVATE KEY BLOCK-----\n",
                "token=opaque_raw_token_98765\n",
                "token=\"quoted_secret_token_42\"\n",
                "max_tokens = 12345678;\n",
                "token_count = 87654321;\n",
                "token=null\n",
            ),
            live = live_fixture,
            test = test_fixture,
        );

        let report = SecretRedactor::redact_with_report(&payload);
        assert!(report.redactions_count >= 5);
        assert!(!report.text.contains(&live_fixture));
        assert!(!report.text.contains(&test_fixture));
        assert!(!report.text.contains("lQOYBGPgpSecretPayloadData"));
        assert!(!report.text.contains("opaque_raw_token_98765"));
        assert!(!report.text.contains("quoted_secret_token_42"));
        assert!(report.text.contains("[REDACTED:API_KEY]"));
        assert!(report.text.contains("[REDACTED:PRIVATE_KEY]"));
        assert!(report.text.contains("[REDACTED:TOKEN]"));
        // Benign non-secret code stays untouched.
        assert!(report.text.contains("max_tokens = 12345678;"));
        assert!(report.text.contains("token_count = 87654321;"));
        assert!(report.text.contains("token=null"));
    }
}
