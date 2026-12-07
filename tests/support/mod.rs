//! A fake `gh` on PATH plus an isolated PR cache, shared by the navigation tests.
#![allow(dead_code)]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::TempDir;

/// The stub answers `gh repo view` with `GH_REPO_URL` and `gh api .../pulls/N` with a PR whose
/// head is `GH_HEAD_REPO`/`GH_BRANCH` (PR 999's head is always `missing`). `GH_FAIL` makes API
/// calls fail with that message. Every call is appended to the calls log.
const GH_STUB: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$GH_CALLS"
if [ "$1" = repo ]; then
  printf '%s\n' "${GH_REPO_URL:-https://github.com/owner/repo}"
  exit 0
fi
if [ -n "$GH_FAIL" ]; then
  printf '%s\n' "$GH_FAIL" >&2
  exit 1
fi
case "$2" in
  */999) head_branch=missing ;;
  *) head_branch="${GH_BRANCH:-feature}" ;;
esac
printf '{"head":{"repo":{"full_name":"%s"},"ref":"%s"}}\n' "${GH_HEAD_REPO:-owner/repo}" "$head_branch"
"#;

pub struct GitHubStub {
    pub root: TempDir,
}

impl GitHubStub {
    pub fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let binary_directory = root.path().join("bin");
        fs::create_dir(&binary_directory).unwrap();
        let gh_path = binary_directory.join("gh");
        fs::write(&gh_path, GH_STUB).unwrap();
        fs::set_permissions(&gh_path, fs::Permissions::from_mode(0o755)).unwrap();

        Self { root }
    }

    pub fn binary_directory(&self) -> PathBuf {
        self.root.path().join("bin")
    }

    pub fn cache_directory(&self) -> PathBuf {
        self.root.path().join("cache")
    }

    pub fn calls_path(&self) -> PathBuf {
        self.root.path().join("gh-calls")
    }

    /// PATH with the stub first, so both this binary and fzf child processes find it.
    pub fn path_variable(&self) -> String {
        format!(
            "{}:{}",
            self.binary_directory().display(),
            std::env::var("PATH").unwrap_or_default()
        )
    }

    pub fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.calls_path())
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    pub fn cached_entries(&self) -> Vec<PathBuf> {
        fs::read_dir(self.cache_directory().join("agent-notify/prs"))
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default()
    }

    /// A worktree-manager command that sees only the stub `gh` and the isolated cache.
    pub fn command(&self, cwd: &Path) -> assert_cmd::Command {
        let mut command = assert_cmd::Command::cargo_bin("worktree-manager").unwrap();
        command
            .current_dir(cwd)
            .env("PATH", self.path_variable())
            .env("XDG_CACHE_HOME", self.cache_directory())
            .env("GH_CALLS", self.calls_path())
            .env_remove("GH_FAIL")
            .env_remove("GH_BRANCH")
            .env_remove("GH_HEAD_REPO")
            .env_remove("GH_REPO_URL");
        command
    }
}

/// A primary checkout on `main` and a linked worktree, with a space in its path, on
/// `eq/feat/picked`. Paths are canonical so they match what Git reports.
pub fn repo_with_feature_worktree(temp_dir: &TempDir) -> (PathBuf, PathBuf) {
    let root = fs::canonicalize(temp_dir.path()).unwrap();
    let repo = root.join("repo");
    let feature_path = root.join("feature checkout");
    fs::create_dir(&repo).unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["config", "user.email", "agent@example.com"]);
    run_git(&repo, &["config", "user.name", "Agent"]);
    run_git(&repo, &["commit", "--allow-empty", "-m", "Initial commit"]);
    run_git(
        &repo,
        &["remote", "add", "origin", "git@github.com:owner/repo.git"],
    );
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "eq/feat/picked",
            feature_path.to_str().unwrap(),
        ],
    );

    (repo, feature_path)
}

pub fn run_git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
}
