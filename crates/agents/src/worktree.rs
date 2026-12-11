//! Optional Git worktree isolation per AI agent.
//!
//! When opted in (`TeamConfig::worktree_per_agent` or `TeamMember::use_worktree`), each
//! agent gets its own isolated working tree under `.agents/worktrees/<team>/<agent>` on
//! branch `vimrs-agent/<team>/<agent>` so concurrent agents never stomp on the user's
//! active working copy or each other's edits.
//!
//! Invokes `git` directly via `std::process::Command` (never via a shell) with strict
//! slug sanitization and zero `unwrap`/`expect` in library code.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::AgentsError;

/// Relative directory under a Git repository root where per-agent worktrees are created.
pub const WORKTREES_RELATIVE_DIR: &str = ".agents/worktrees";

/// Isolated Git worktree assigned to a single AI team member.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentWorktree {
    /// Agent handle owning this worktree.
    pub agent_name: String,
    /// Absolute or repo-relative filesystem path of the worktree checkout.
    pub path: PathBuf,
    /// Git branch checked out in this worktree (`vimrs-agent/<team>/<agent>`).
    pub branch: String,
    /// `true` if newly created during this call; `false` if an existing worktree was reused.
    pub created_fresh: bool,
}

/// Manager for optional per-agent Git worktrees.
#[derive(Clone, Debug, Default)]
pub struct WorktreeManager;

impl WorktreeManager {
    /// Resolves the top-level Git repository root containing `workspace_path`, or `None`
    /// if `workspace_path` is not inside a Git repository or `git` is unavailable.
    #[must_use]
    pub fn find_repo_root(workspace_path: &Path) -> Option<PathBuf> {
        let output = Command::new("git")
            .arg("-C")
            .arg(workspace_path)
            .args(["rev-parse", "--show-toplevel"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let raw = String::from_utf8_lossy(&output.stdout);
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed))
        }
    }

    /// Returns `true` if `workspace_path` is inside a valid Git repository.
    #[must_use]
    pub fn is_git_repo(workspace_path: &Path) -> bool {
        Self::find_repo_root(workspace_path).is_some()
    }

    /// Computes the isolated worktree path and branch name for `(team_name, agent_name)`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Config`] if `team_name` or `agent_name` contains unsafe characters.
    pub fn worktree_location(
        repo_root: &Path,
        team_name: &str,
        agent_name: &str,
    ) -> Result<(PathBuf, String), AgentsError> {
        let team_slug = sanitize_git_slug(team_name, "team_name")?;
        let agent_slug = sanitize_git_slug(agent_name, "agent_name")?;
        let path = repo_root
            .join(WORKTREES_RELATIVE_DIR)
            .join(&team_slug)
            .join(&agent_slug);
        let branch = format!("vimrs-agent/{team_slug}/{agent_slug}");
        Ok((path, branch))
    }

    /// Ensures an isolated Git worktree exists for `agent_name` inside `workspace_path`'s repo.
    ///
    /// - Reuses an already-attached worktree at `.agents/worktrees/<team>/<agent>` if present.
    /// - Otherwise creates a new worktree on branch `vimrs-agent/<team>/<agent>` from `HEAD`
    ///   (or attaches the existing branch if the branch already exists without a checkout).
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if `workspace_path` is not a Git repository, has no commits,
    /// or `git worktree add` fails.
    pub fn ensure_worktree(
        workspace_path: &Path,
        team_name: &str,
        agent_name: &str,
    ) -> Result<AgentWorktree, AgentsError> {
        let repo_root = Self::find_repo_root(workspace_path).ok_or_else(|| {
            AgentsError::Config(format!(
                "'{}' is not inside a Git repository; cannot create agent worktree",
                workspace_path.display()
            ))
        })?;
        let (path, branch) = Self::worktree_location(&repo_root, team_name, agent_name)?;

        // Reuse existing valid worktree checkout if already present.
        if path.join(".git").exists() {
            return Ok(AgentWorktree {
                agent_name: agent_name.to_string(),
                path,
                branch,
                created_fresh: false,
            });
        }

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let branch_exists = git_branch_exists(&repo_root, &branch);
        let output = if branch_exists {
            Command::new("git")
                .arg("-C")
                .arg(&repo_root)
                .args(["worktree", "add"])
                .arg(&path)
                .arg(&branch)
                .output()?
        } else {
            Command::new("git")
                .arg("-C")
                .arg(&repo_root)
                .args(["worktree", "add", "-b"])
                .arg(&branch)
                .arg(&path)
                .arg("HEAD")
                .output()?
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(AgentsError::Config(format!(
                "git worktree add failed for agent '{agent_name}': {}",
                stderr.trim()
            )));
        }

        Ok(AgentWorktree {
            agent_name: agent_name.to_string(),
            path,
            branch,
            created_fresh: true,
        })
    }

    /// Removes an agent's Git worktree cleanly and prunes stale worktree references.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if `git worktree remove` fails.
    pub fn remove_worktree(
        workspace_path: &Path,
        worktree: &AgentWorktree,
        force: bool,
    ) -> Result<(), AgentsError> {
        let repo_root = Self::find_repo_root(workspace_path).ok_or_else(|| {
            AgentsError::Config("not inside a Git repository".to_string())
        })?;

        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&repo_root).args(["worktree", "remove"]);
        if force {
            cmd.arg("--force");
        }
        cmd.arg(&worktree.path);
        let output = cmd.output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(AgentsError::Config(format!(
                "git worktree remove failed for '{}': {}",
                worktree.agent_name,
                stderr.trim()
            )));
        }

        let _ = Command::new("git")
            .arg("-C")
            .arg(&repo_root)
            .args(["worktree", "prune"])
            .output();
        Ok(())
    }

    /// Returns a compact `git status --short` summary for changes inside `worktree_path`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if invoking `git status` fails.
    pub fn status_summary(worktree_path: &Path) -> Result<String, AgentsError> {
        let output = Command::new("git")
            .arg("-C")
            .arg(worktree_path)
            .args(["status", "--short"])
            .output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(AgentsError::Config(format!(
                "git status failed: {}",
                stderr.trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }
}

fn git_branch_exists(repo_root: &Path, branch: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["show-ref", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}"))
        .status()
        .is_ok_and(|s| s.success())
}

fn sanitize_git_slug(raw: &str, label: &str) -> Result<String, AgentsError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AgentsError::Config(format!("{label} must not be empty")));
    }
    if trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.starts_with('-')
    {
        return Err(AgentsError::Config(format!(
            "unsafe {label} '{raw}' for git worktree"
        )));
    }
    let clean: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    if clean.trim_matches('-').is_empty() {
        return Err(AgentsError::Config(format!(
            "{label} '{raw}' produces an empty git worktree slug"
        )));
    }
    Ok(clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_temp_git_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init"]);
        run(&["config", "user.email", "test@vimrs.local"]);
        run(&["config", "user.name", "Vimrs Test"]);
        std::fs::write(dir.path().join("README.md"), "# demo\n").expect("write readme");
        run(&["add", "README.md"]);
        run(&["commit", "-m", "init"]);
        dir
    }

    #[test]
    fn creates_reuses_inspects_and_removes_isolated_agent_worktrees() {
        let repo = init_temp_git_repo();
        assert!(WorktreeManager::is_git_repo(repo.path()));

        // Create two independent agent worktrees.
        let wt_codex = WorktreeManager::ensure_worktree(repo.path(), "web-squad", "codex")
            .expect("create codex worktree");
        assert!(wt_codex.created_fresh);
        assert!(wt_codex.path.join("README.md").exists());
        assert_eq!(wt_codex.branch, "vimrs-agent/web-squad/codex");

        let wt_agy = WorktreeManager::ensure_worktree(repo.path(), "web-squad", "agy")
            .expect("create agy worktree");
        assert!(wt_agy.created_fresh);
        assert_ne!(wt_codex.path, wt_agy.path);

        // Editing inside codex's worktree does NOT dirty the main repo or agy's worktree!
        std::fs::write(wt_codex.path.join("feature.txt"), "codex edit\n").expect("write feature");
        let codex_status = WorktreeManager::status_summary(&wt_codex.path).expect("codex status");
        let agy_status = WorktreeManager::status_summary(&wt_agy.path).expect("agy status");
        let main_status = WorktreeManager::status_summary(repo.path()).expect("main status");
        assert!(codex_status.contains("feature.txt"));
        assert!(agy_status.is_empty());
        assert!(!main_status.contains("feature.txt"));

        // Second ensure_worktree reuses existing checkout cleanly.
        let reused = WorktreeManager::ensure_worktree(repo.path(), "web-squad", "codex")
            .expect("reuse worktree");
        assert!(!reused.created_fresh);
        assert_eq!(reused.path, wt_codex.path);

        // Remove both worktrees cleanly.
        WorktreeManager::remove_worktree(repo.path(), &wt_codex, true).expect("remove codex wt");
        WorktreeManager::remove_worktree(repo.path(), &wt_agy, false).expect("remove agy wt");
        assert!(!wt_codex.path.exists());
        assert!(!wt_agy.path.exists());

        // Path traversal / flag injection rejected.
        assert!(WorktreeManager::ensure_worktree(repo.path(), "../evil", "codex").is_err());
        assert!(WorktreeManager::ensure_worktree(repo.path(), "web-squad", "--force").is_err());
    }
}
