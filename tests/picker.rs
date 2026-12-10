//! `worktree-manager picker run|query|accept` against caller-written snapshots.
mod support;

use predicates::prelude::*;
use serde_json::{Value, json};
use std::{fs, path::Path};
use support::GitHubStub;
use tempfile::{TempDir, tempdir};
use worktree_manager::picker::query_result_path;

const STALE_SELECTION_ACTION: &str =
    "change-header(Search updating or no destination. Wait for results, then press Enter.)";

#[test]
fn pr_query_resolves_results_before_enter_and_restores_text_search() {
    let github = GitHubStub::new();
    let snapshot = snapshot_directory(
        json!({"%1": {"pane": "%1", "associations": [
            {"repository": "github.com/owner/repo", "branch": "feature"}]}}),
        "%1\tAuthor pane\n%2\tOther pane",
        None,
    );

    github
        .command(snapshot.path())
        .args(["picker", "query", "--data", "panes.json", "--"])
        .arg("https://github.com/owner/repo/pull/7")
        .assert()
        .success()
        .stdout(predicate::str::contains("%1\t"))
        .stdout(predicate::str::contains("Author pane"))
        .stdout(predicate::str::contains("PR #7"))
        .stdout(predicate::str::contains("Other pane").not());

    github
        .command(snapshot.path())
        .args([
            "picker",
            "query",
            "--data",
            "panes.json",
            "--",
            "Other pane",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("%2\tOther pane"));
}

#[test]
fn recorded_pr_url_search_is_local() {
    let github = GitHubStub::new();
    let snapshot = snapshot_directory(
        json!({
            "%2": {"associations": [{"repository": "github.com/owner/repo", "branch": "feature",
                "source": "claim", "url": "https://github.com/Owner/Repo/pull/7"}]},
            "%3": {"associations": [{"repository": "github.com/owner/repo", "branch": "feature",
                "source": "claim"}]},
        }),
        "%2\tClaimed feature\n%3\tAnother claim",
        None,
    );

    github
        .command(snapshot.path())
        .env("GH_FAIL", "Unexpected GitHub lookup")
        .args(["picker", "query", "--data", "panes.json", "--"])
        .arg("https://github.com/OWNER/repo/pull/7/files#review")
        .assert()
        .success()
        .stdout(predicate::str::contains("%2\t"))
        .stdout(predicate::str::contains("PR #7"))
        .stdout(predicate::str::contains("%3\t"));

    assert!(github.calls().is_empty());
}

#[test]
fn pr_query_reports_missing_history_and_api_errors_in_picker() {
    let github = GitHubStub::new();
    let snapshot = snapshot_directory(json!({}), "", None);

    github
        .command(snapshot.path())
        .env("GH_BRANCH", "absent")
        .args(["picker", "query", "--data", "panes.json", "--"])
        .arg("https://github.com/owner/repo/pull/7")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "No matching destination for branch absent",
        ));

    github
        .command(snapshot.path())
        .env("GH_FAIL", "not found [404]")
        .args(["picker", "query", "--data", "panes.json", "--"])
        .arg("https://github.com/owner/repo/pull/8")
        .assert()
        .success()
        .stdout(predicate::str::starts_with(
            "!\tPR lookup failed: not found [404]",
        ));
}

#[test]
fn url_query_matches_the_head_branch_and_reuses_the_cache_across_url_variants() {
    let github = GitHubStub::new();
    let snapshot = snapshot_directory(
        json!({
            "/feature": {"associations": [{"repository": "github.com/owner/repo", "branch": "feature"}]},
            "/other": {"associations": [{"repository": "github.com/owner/repo", "branch": "feature-other"}]},
        }),
        "/feature\tfeature\n/other\tfeature-other",
        Some(json!({"repository_url": "https://github.com/owner/repo"})),
    );

    for pr_query in [
        "https://github.com/owner/repo/pull/84/files",
        "https://github.com/Owner/Repo/pull/84",
    ] {
        github
            .command(snapshot.path())
            // The head lives in a fork; the snapshot's own repository still matches.
            .env("GH_HEAD_REPO", "fork/repo")
            .args(["picker", "query", "--data", "panes.json", "--", pr_query])
            .assert()
            .success()
            .stdout(predicate::str::contains("/feature\t"))
            .stdout(predicate::str::contains("/other\t").not());
    }

    assert_eq!(github.calls(), vec!["api repos/owner/repo/pulls/84"]);
    assert_eq!(github.cached_entries().len(), 1);
}

#[test]
fn exact_numeric_branch_does_not_look_up_a_pr() {
    let github = GitHubStub::new();
    let snapshot = snapshot_directory(
        json!({"/numeric": {"exact_queries": ["84"], "associations": []},
               "/other": {"associations": []}}),
        "/numeric\t84\n/other\tfeature",
        Some(json!({"pr_numbers": true})),
    );

    github
        .command(snapshot.path())
        .args(["picker", "query", "--data", "panes.json", "--", "84"])
        .assert()
        .success()
        .stdout("/numeric\t84\n");

    assert!(github.calls().is_empty());
}

#[test]
fn missing_destination_is_visible_and_cannot_be_accepted() {
    let github = GitHubStub::new();
    let snapshot = snapshot_directory(
        json!({"/other": {"associations": []}}),
        "/other\tother",
        Some(
            json!({"pr_numbers": true, "repository_url": "https://github.com/owner/repo",
                    "missing_destination": "No local worktree for branch {branch}."}),
        ),
    );
    let rows_path = snapshot.path().join("panes.json");

    github
        .command(snapshot.path())
        .env("GH_BRANCH", "missing")
        .args(["picker", "query", "--data", "panes.json", "--", "#84"])
        .assert()
        .success()
        .stdout("!\tNo local worktree for branch missing.\n");

    assert_eq!(read_json(&query_result_path(&rows_path, "#84")), json!([]));
    assert_eq!(
        fs::read_to_string(snapshot.path().join("status.txt")).unwrap(),
        "No local worktree for branch missing."
    );
    accept_action(&github, &snapshot, "#84", "!").stdout(format!("{STALE_SELECTION_ACTION}\n"));
}

#[test]
fn failed_pr_lookups_remain_retryable() {
    let github = GitHubStub::new();
    let snapshot = snapshot_directory(json!({}), "", None);

    for _ in 0..2 {
        github
            .command(snapshot.path())
            .env("GH_FAIL", "not found")
            .args(["picker", "query", "--data", "panes.json", "--"])
            .arg("https://github.com/owner/repo/pull/7")
            .assert()
            .success()
            .stdout(predicate::str::contains("PR lookup failed: not found"));
    }

    assert_eq!(github.calls().len(), 2);
    assert!(github.cached_entries().is_empty());
}

#[test]
fn live_search_accepts_snapshot_rows_without_query_results() {
    let github = GitHubStub::new();
    let snapshot = snapshot_directory(json!({"%1": {"associations": []}}), "%1\tpane", None);

    accept_action(&github, &snapshot, "feature", "%1").stdout("accept\n");
    accept_action(&github, &snapshot, "feature", "!").stdout(format!("{STALE_SELECTION_ACTION}\n"));
}

#[test]
fn enter_rejects_stale_rows_while_query_results_are_updating() {
    let github = GitHubStub::new();
    let snapshot = snapshot_directory(
        json!({"%1": {"associations": []}, "%2": {"associations": []}}),
        "%1\tfirst\n%2\tsecond",
        None,
    );
    let pr_query = "https://github.com/owner/repo/pull/7";

    accept_action(&github, &snapshot, pr_query, "%1").stdout(format!("{STALE_SELECTION_ACTION}\n"));

    fs::write(
        query_result_path(&snapshot.path().join("panes.json"), pr_query),
        r#"["%2"]"#,
    )
    .unwrap();
    accept_action(&github, &snapshot, pr_query, "%1").stdout(format!("{STALE_SELECTION_ACTION}\n"));
    accept_action(&github, &snapshot, pr_query, "%2").stdout("accept\n");
}

#[test]
fn picker_run_discards_previous_query_state_and_passes_fzf_through() {
    let github = GitHubStub::new();
    let snapshot = snapshot_directory(
        json!({"%1": {"associations": [{"repository": "github.com/owner/repo",
            "branch": "eq/feat/claimed", "source": "claim"}]}}),
        "%1\tExample",
        Some(json!({"pr_numbers": true})),
    );
    let rows_path = snapshot.path().join("panes.json");
    fs::write(query_result_path(&rows_path, "feature"), r#"["%2"]"#).unwrap();
    fs::write(snapshot.path().join("external-query"), "").unwrap();
    let arguments_path = snapshot.path().join("fzf-arguments");
    let fake_fzf = format!(
        r#"printf '%s\n' "opts=$FZF_DEFAULT_OPTS" "$@" > {}; cat; exit 3"#,
        arguments_path.display()
    );

    github
        .command(snapshot.path())
        .env("FZF_DEFAULT_OPTS", "--height=1")
        .args([
            "picker",
            "run",
            "--data",
            "panes.json",
            "--query",
            "start",
            "--",
        ])
        .args(["sh", "-c", &fake_fzf, "fzf", "--prompt=window > "])
        .assert()
        .code(3)
        .stdout("%1\tExample");

    assert!(!query_result_path(&rows_path, "feature").exists());
    assert!(!snapshot.path().join("external-query").exists());
    assert_eq!(read_json(&query_result_path(&rows_path, "")), json!(["%1"]));
    assert!(snapshot.path().join("status.txt").exists());

    let fzf_arguments = fs::read_to_string(arguments_path).unwrap();
    let fzf_argument_lines: Vec<&str> = fzf_arguments.lines().collect();
    assert_eq!(fzf_argument_lines[0], "opts=");
    assert!(fzf_argument_lines.contains(&"--prompt=window > "));
    assert!(fzf_argument_lines.contains(&"--query=start"));
    assert!(fzf_argument_lines.contains(&"--with-shell=/bin/sh -c"));
    let enter_binding = fzf_argument_lines
        .iter()
        .find(|line| line.starts_with("--bind=enter:transform("))
        .unwrap();
    assert!(enter_binding.contains("picker accept --data"));
    assert!(enter_binding.ends_with("--selected {1} -- {q})"));
    let change_binding = fzf_argument_lines
        .iter()
        .find(|line| line.starts_with("--bind=change:transform("))
        .unwrap();
    assert!(change_binding.contains("picker query --data"));
    assert!(change_binding.contains("eq/feat/claimed"));
    assert!(change_binding.contains(r#"pr_number="${normalized_query#\#}""#));
}

fn snapshot_directory(rows: Value, candidates: &str, options: Option<Value>) -> TempDir {
    let snapshot = tempdir().unwrap();
    fs::write(snapshot.path().join("panes.json"), rows.to_string()).unwrap();
    fs::write(snapshot.path().join("candidates.txt"), candidates).unwrap();
    if let Some(options) = options {
        fs::write(snapshot.path().join("options.json"), options.to_string()).unwrap();
    }
    snapshot
}

fn accept_action(
    github: &GitHubStub,
    snapshot: &TempDir,
    query: &str,
    selected_id: &str,
) -> assert_cmd::assert::Assert {
    github
        .command(snapshot.path())
        .args(["picker", "accept", "--data", "panes.json", "--selected"])
        .arg(selected_id)
        .arg("--")
        .arg(query)
        .assert()
        .success()
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}
