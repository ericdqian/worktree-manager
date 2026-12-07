//! Drives `cwt` and its real fzf picker inside an isolated tmux server: pasted PR URLs and
//! numbers, the shared PR cache, paths with spaces, the Enter guard for missing results,
//! recovery to fuzzy search, and cancellation. Skips when tmux, fzf or zsh is unavailable.
mod support;

use std::{
    os::unix::fs::symlink,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};
use support::{GitHubStub, repo_with_feature_worktree};
use tempfile::tempdir;

#[test]
fn cwt_resolves_pasted_prs_in_the_live_picker() {
    if ["tmux", "fzf", "zsh"].iter().any(|program| {
        Command::new("which")
            .arg(program)
            .output()
            .map_or(true, |which| !which.status.success())
    }) {
        eprintln!("skipping: tmux, fzf and zsh are required");
        return;
    }

    let github = GitHubStub::new();
    let temp_dir = tempdir().unwrap();
    let (repo, feature_path) = repo_with_feature_worktree(&temp_dir);
    symlink(
        env!("CARGO_BIN_EXE_worktree-manager"),
        github.binary_directory().join("worktree-manager"),
    )
    .unwrap();
    let socket_path = temp_dir.path().join("tmux.sock");
    let tmux_server = TmuxServer::start(&github, &socket_path);

    tmux_server.type_line(&format!(
        "cd '{}'; eval \"$(worktree-manager shell-init)\"; clear",
        repo.display()
    ));

    for pr_query in [
        "https://github.com/owner/repo/pull/84",
        "#84",
        "84",
        "https://github.com/owner/repo/pull/84/files?x=1#discussion",
    ] {
        tmux_server.type_line(r#"cwt; print -r -- "SELECTED:$PWD""#);
        tmux_server.wait_for("worktree >");
        tmux_server.type_text(pr_query);
        tmux_server.wait_for("1/1");
        tmux_server.press("Enter");
        tmux_server.wait_for(&format!("SELECTED:{}", feature_path.display()));
        tmux_server.type_line(&format!("cd '{}'; clear", repo.display()));
    }
    // Every pasted variant after the first is answered from the shared five-minute cache. Keys
    // arrive one at a time, so fzf may also look up the in-between query `#8`.
    let github_calls = github.calls();
    assert_eq!(
        github_calls
            .iter()
            .filter(|call| *call == "api repos/owner/repo/pulls/84")
            .count(),
        1,
        "{github_calls:?}"
    );
    assert!(
        github_calls
            .iter()
            .all(|call| call == "api repos/owner/repo/pulls/84"
                || call == "api repos/owner/repo/pulls/8"),
        "{github_calls:?}"
    );

    tmux_server.type_line(r#"cwt; print -r -- "RECOVERED:$PWD""#);
    tmux_server.wait_for("worktree >");
    tmux_server.type_text("https://github.com/owner/repo/pull/999");
    tmux_server.wait_for("No local worktree");
    tmux_server.press("Enter");
    tmux_server.wait_for("Search updating or no destination");
    tmux_server.press("C-u");
    tmux_server.type_text("main");
    tmux_server.wait_for(&repo.display().to_string());
    tmux_server.press("Enter");
    tmux_server.wait_for(&format!("RECOVERED:{}", repo.display()));

    tmux_server.type_line(r#"cwt; print -r -- "CANCELLED:$PWD""#);
    tmux_server.wait_for("worktree >");
    tmux_server.press("Escape");
    tmux_server.wait_for(&format!("CANCELLED:{}", repo.display()));
}

/// A private tmux server whose shell sees only the stub `gh` and an isolated PR cache.
struct TmuxServer<'a> {
    github: &'a GitHubStub,
    socket_path: &'a Path,
}

impl<'a> TmuxServer<'a> {
    fn start(github: &'a GitHubStub, socket_path: &'a Path) -> Self {
        let tmux_server = Self {
            github,
            socket_path,
        };
        tmux_server.tmux(&[
            "new-session",
            "-d",
            "-s",
            "cwt-test",
            "-x",
            "200",
            "-y",
            "45",
            "zsh -f",
        ]);
        tmux_server
    }

    fn type_line(&self, text: &str) {
        self.type_text(text);
        self.press("Enter");
    }

    fn type_text(&self, text: &str) {
        self.tmux(&["send-keys", "-t", "cwt-test", "-l", text]);
    }

    fn press(&self, key: &str) {
        self.tmux(&["send-keys", "-t", "cwt-test", key]);
    }

    fn wait_for(&self, expected_text: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let screen = self.tmux(&["capture-pane", "-p", "-t", "cwt-test"]);
            if screen.contains(expected_text) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {expected_text:?}; screen:\n{screen}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn tmux(&self, arguments: &[&str]) -> String {
        let tmux_result = Command::new("tmux")
            .args(["-f", "/dev/null", "-S"])
            .arg(self.socket_path)
            .args(arguments)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("FZF_DEFAULT_OPTS")
            .env_remove("FZF_DEFAULT_COMMAND")
            .env("PATH", self.github.path_variable())
            .env("XDG_CACHE_HOME", self.github.cache_directory())
            .env("GH_CALLS", self.github.calls_path())
            .env("GH_BRANCH", "eq/feat/picked")
            .output()
            .unwrap();
        assert!(
            tmux_result.status.success(),
            "tmux {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&tmux_result.stderr)
        );
        String::from_utf8_lossy(&tmux_result.stdout).to_string()
    }
}

impl Drop for TmuxServer<'_> {
    fn drop(&mut self) {
        Command::new("tmux")
            .args(["-S"])
            .arg(self.socket_path)
            .arg("kill-server")
            .output()
            .ok();
    }
}
