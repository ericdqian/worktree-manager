//! Find an existing worktree by path, branch or PR, falling back to the live-lookup picker.
use crate::github::{gh_output, is_pr_query, pr_reference_url, repository_identity, resolve_pr};
use crate::picker::{BranchAssociation, PickerOptions, PickerRow, run_picker, write_snapshot};
use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// A checkout listed by `git worktree list`; `branch` is empty for a detached HEAD.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeEntry {
    pub path: String,
    pub branch: String,
    pub bare: bool,
    pub prunable: bool,
    pub lock_reason: Option<String>,
}

/// Returns the selected worktree path, or `None` when the picker was cancelled.
pub fn pick_worktree(cwd: &Path, query: &str) -> Result<Option<String>, String> {
    let worktrees = list_worktrees(cwd)?;

    if let Some(exact_worktree) = exact_worktree_match(&worktrees, query, cwd) {
        return Ok(Some(exact_worktree.path.clone()));
    }

    if is_pr_query(query, true) {
        let head_branch = resolve_worktree_pr_branch(cwd, query)?;
        return worktrees
            .iter()
            .find(|worktree| worktree.branch == head_branch)
            .map(|worktree| Some(worktree.path.clone()))
            .ok_or_else(|| format!("no local worktree for PR {query} (branch {head_branch})"));
    }

    pick_worktree_interactively(cwd, &worktrees, query)
}

pub fn list_worktrees(cwd: &Path) -> Result<Vec<WorktreeEntry>, String> {
    let git_result = Command::new("git")
        .args(["worktree", "list", "--porcelain", "-z"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("failed to start git worktree list: {error}"))?;

    if !git_result.status.success() {
        return Err("current directory is not inside a Git work tree".to_string());
    }

    Ok(parse_worktree_list(&String::from_utf8_lossy(
        &git_result.stdout,
    )))
}

/// Parses `git worktree list --porcelain -z`, whose NUL separators keep paths with spaces intact.
pub fn parse_worktree_list(porcelain_output: &str) -> Vec<WorktreeEntry> {
    porcelain_output
        .split("\0\0")
        .filter_map(|worktree_record| {
            let worktree_fields: BTreeMap<&str, &str> = worktree_record
                .split_terminator('\0')
                .map(|field| field.split_once(' ').unwrap_or((field, "")))
                .collect();
            let worktree_path = worktree_fields.get("worktree")?;
            let branch_reference = worktree_fields.get("branch").copied().unwrap_or_default();

            Some(WorktreeEntry {
                path: worktree_path.to_string(),
                branch: branch_reference
                    .strip_prefix("refs/heads/")
                    .unwrap_or(branch_reference)
                    .to_string(),
                bare: worktree_fields.contains_key("bare"),
                prunable: worktree_fields.contains_key("prunable"),
                lock_reason: worktree_fields
                    .get("locked")
                    .map(|reason| reason.to_string()),
            })
        })
        .collect()
}

/// Matches a worktree path (absolute, relative or `~`-prefixed) or a branch name exactly.
fn exact_worktree_match<'a>(
    worktrees: &'a [WorktreeEntry],
    query: &str,
    cwd: &Path,
) -> Option<&'a WorktreeEntry> {
    if query.is_empty() {
        return None;
    }

    let resolved_query_path = resolve_query_path(query, cwd);
    worktrees.iter().find(|worktree| {
        query == worktree.path
            || (!worktree.branch.is_empty()
                && (query == worktree.branch || query == format!("refs/heads/{}", worktree.branch)))
            || resolved_query_path.as_deref() == Some(worktree.path.as_str())
    })
}

fn resolve_query_path(query: &str, cwd: &Path) -> Option<String> {
    let home_directory = env::var_os("HOME").map(PathBuf::from);
    let expanded_path = match (query.strip_prefix('~'), home_directory) {
        (Some(""), Some(home_directory)) => home_directory,
        (Some(home_relative), Some(home_directory)) if home_relative.starts_with('/') => {
            home_directory.join(&home_relative[1..])
        }
        _ => PathBuf::from(query),
    };
    let absolute_path = cwd.join(expanded_path);
    let resolved_path = absolute_path
        .canonicalize()
        .or_else(|_| std::path::absolute(&absolute_path))
        .ok()?;

    Some(resolved_path.to_string_lossy().to_string())
}

/// Looks up a PR's head branch without the cache, so an explicit argument always sees its latest head.
fn resolve_worktree_pr_branch(cwd: &Path, reference: &str) -> Result<String, String> {
    let repository_url = gh_output(
        &["repo", "view", "--json", "url", "--jq", ".url"],
        Some(cwd),
    )?;
    let pr_head = resolve_pr(&pr_reference_url(reference.trim(), &repository_url)?)?;

    if pr_head.branch.is_empty() {
        return Err(format!("Could not resolve PR {reference} to a branch."));
    }

    Ok(pr_head.branch)
}

fn pick_worktree_interactively(
    cwd: &Path,
    worktrees: &[WorktreeEntry],
    query: &str,
) -> Result<Option<String>, String> {
    let origin_url = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|git_result| git_result.status.success())
        .map(|git_result| {
            String::from_utf8_lossy(&git_result.stdout)
                .trim()
                .to_string()
        })
        .unwrap_or_default();
    let repository = repository_identity(&origin_url);
    let rows_by_path = worktrees
        .iter()
        .map(|worktree| {
            let branch_associations = if worktree.branch.is_empty() {
                Vec::new()
            } else {
                vec![BranchAssociation {
                    repository: repository.clone(),
                    branch: worktree.branch.clone(),
                    url: String::new(),
                    source: "claim".to_string(),
                }]
            };
            let worktree_row = PickerRow {
                exact_queries: vec![worktree.path.clone(), worktree.branch.clone()],
                associations: branch_associations,
            };

            (worktree.path.clone(), worktree_row)
        })
        .collect();
    let candidate_lines: Vec<String> = worktrees
        .iter()
        .map(|worktree| format!("{}\t{}", worktree.path, worktree.branch))
        .collect();
    let picker_options = PickerOptions {
        pr_numbers: true,
        repository_url: format!("https://{repository}"),
        filter_arguments: Some(vec![
            "--delimiter=\t".to_string(),
            "--with-nth=1,2".to_string(),
        ]),
        missing_destination: Some("No local worktree for branch {branch}.".to_string()),
    };
    let snapshot_directory = tempfile::Builder::new()
        .prefix("worktree-picker-")
        .tempdir()
        .map_err(|error| format!("failed to create picker directory: {error}"))?;
    let rows_path = snapshot_directory.path().join("worktrees.json");
    write_snapshot(&rows_path, &rows_by_path, &candidate_lines, &picker_options)?;

    let fzf_command = [
        "fzf",
        "--ansi",
        "--delimiter=\t",
        "--with-nth=1,2",
        "--height=40%",
        "--reverse",
        "--prompt=worktree > ",
        "--header=Search paths / branches or paste a PR number / URL",
    ]
    .map(str::to_string);
    let fzf_result = run_picker(&rows_path, query, &fzf_command, Stdio::piped())?;

    if !fzf_result.status.success() {
        return Ok(None);
    }

    let selected_line = String::from_utf8_lossy(&fzf_result.stdout);
    let selected_path = selected_line
        .split('\t')
        .next()
        .unwrap_or_default()
        .trim_end_matches('\n');

    Ok((!selected_path.is_empty()).then(|| selected_path.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_records_preserve_spaces_and_detached_worktrees() {
        let worktrees = parse_worktree_list(concat!(
            "worktree /feature checkout\0HEAD abc123\0branch refs/heads/feature\0\0",
            "worktree /detached checkout\0HEAD def456\0detached\0\0"
        ));

        assert_eq!(
            worktrees,
            vec![
                WorktreeEntry {
                    path: "/feature checkout".to_string(),
                    branch: "feature".to_string(),
                    bare: false,
                    prunable: false,
                    lock_reason: None,
                },
                WorktreeEntry {
                    path: "/detached checkout".to_string(),
                    branch: String::new(),
                    bare: false,
                    prunable: false,
                    lock_reason: None,
                },
            ]
        );
    }

    #[test]
    fn exact_matches_accept_paths_branches_and_full_refs() {
        let worktrees = parse_worktree_list(concat!(
            "worktree /repo\0branch refs/heads/main\0\0",
            "worktree /repo/.worktrees/a\0branch refs/heads/eq/feat/a\0\0",
            "worktree /detached\0detached\0\0"
        ));
        let cwd = Path::new("/");

        for query in ["/repo/.worktrees/a", "eq/feat/a", "refs/heads/eq/feat/a"] {
            assert_eq!(
                exact_worktree_match(&worktrees, query, cwd).map(|worktree| worktree.path.as_str()),
                Some("/repo/.worktrees/a"),
                "{query}"
            );
        }
        assert_eq!(exact_worktree_match(&worktrees, "", cwd), None);
        assert_eq!(exact_worktree_match(&worktrees, "refs/heads/", cwd), None);
        assert_eq!(exact_worktree_match(&worktrees, "feat", cwd), None);
    }
}
