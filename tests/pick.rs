//! `worktree-manager pick`: exact and PR lookups that resolve without opening fzf.
mod support;

use predicates::prelude::*;
use support::{GitHubStub, repo_with_feature_worktree};
use tempfile::tempdir;

#[test]
fn exact_paths_and_branches_print_the_worktree_without_a_picker() {
    let github = GitHubStub::new();
    let temp_dir = tempdir().unwrap();
    let (repo, feature_path) = repo_with_feature_worktree(&temp_dir);
    let feature_path_text = feature_path.to_string_lossy().to_string();

    for query in [
        feature_path_text.as_str(),
        "eq/feat/picked",
        "refs/heads/eq/feat/picked",
        "../feature checkout",
    ] {
        github
            .command(&repo)
            .args(["pick", "--", query])
            .assert()
            .success()
            .stdout(format!("{feature_path_text}\n"));
    }
    assert!(github.calls().is_empty());
}

#[test]
fn pr_arguments_resolve_their_head_branch_without_the_cache() {
    let github = GitHubStub::new();
    let temp_dir = tempdir().unwrap();
    let (repo, feature_path) = repo_with_feature_worktree(&temp_dir);

    for pr_reference in ["84", "#84", "https://github.com/owner/repo/pull/84/files"] {
        github
            .command(&repo)
            .env("GH_BRANCH", "eq/feat/picked")
            .args(["pick", "--", pr_reference])
            .assert()
            .success()
            .stdout(format!("{}\n", feature_path.display()));
    }

    let api_calls: Vec<String> = github
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("api "))
        .collect();
    assert_eq!(api_calls, vec!["api repos/owner/repo/pulls/84"; 3]);
    assert!(github.cached_entries().is_empty());
}

#[test]
fn pr_without_a_local_worktree_reports_its_branch() {
    let github = GitHubStub::new();
    let temp_dir = tempdir().unwrap();
    let (repo, _) = repo_with_feature_worktree(&temp_dir);

    github
        .command(&repo)
        .args(["pick", "--", "#999"])
        .assert()
        .failure()
        .stdout("")
        .stderr(predicate::str::contains(
            "no local worktree for PR #999 (branch missing)",
        ));
}

#[test]
fn pr_urls_from_other_repositories_are_rejected() {
    let github = GitHubStub::new();
    let temp_dir = tempdir().unwrap();
    let (repo, _) = repo_with_feature_worktree(&temp_dir);

    github
        .command(&repo)
        .args(["pick", "--", "https://github.com/other/repo/pull/84"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "PR URL does not belong to https://github.com/owner/repo",
        ));
}

#[test]
fn pick_fails_outside_a_git_work_tree() {
    let github = GitHubStub::new();
    let outside_directory = tempdir().unwrap();

    github
        .command(outside_directory.path())
        .args(["pick", "--", "main"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "current directory is not inside a Git work tree",
        ));
}
