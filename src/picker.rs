//! Live-lookup fzf picker shared by worktree navigation and any other caller (such as tmux).
//!
//! A caller describes its destinations in a snapshot directory: the rows file passed as
//! `--data`, `candidates.txt` and optionally `options.json`. Typing ordinary text uses fzf's own
//! fuzzy filtering. Typing or pasting a PR URL, a PR number (when enabled) or a recorded branch
//! switches fzf into reload mode, where `picker query` resolves the query to matching rows.
use crate::github::{
    canonical_pr_url, is_pr_query, parse_pr_url, pr_reference_url, repository_identity,
    resolve_and_cache_pr,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const CANDIDATES_FILE_NAME: &str = "candidates.txt";
const OPTIONS_FILE_NAME: &str = "options.json";
const STATUS_FILE_NAME: &str = "status.txt";
const EXTERNAL_QUERY_MARKER_NAME: &str = "external-query";
const DEFAULT_STATUS: &str = "No matching destinations. Edit your search or paste a GitHub PR URL.";
const STALE_SELECTION_ACTION: &str =
    "change-header(Search updating or no destination. Wait for results, then press Enter.)";

/// One destination the picker can select, keyed by its id in the rows file.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PickerRow {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exact_queries: Vec<String>,
    #[serde(default)]
    pub associations: Vec<BranchAssociation>,
}

/// A branch (and optionally its PR) that a destination is known to belong to.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BranchAssociation {
    #[serde(default)]
    pub repository: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
}

impl BranchAssociation {
    /// Explicit claims and links outrank destinations that merely match a branch name.
    fn is_recorded(&self) -> bool {
        self.source == "claim" || self.source == "link"
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PickerOptions {
    #[serde(default)]
    pub pr_numbers: bool,
    #[serde(default)]
    pub repository_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_arguments: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_destination: Option<String>,
}

/// Writes the caller-owned snapshot files that `run_picker` reads.
pub fn write_snapshot(
    rows_path: &Path,
    rows_by_id: &BTreeMap<String, PickerRow>,
    candidate_lines: &[String],
    picker_options: &PickerOptions,
) -> Result<(), String> {
    write_file(rows_path, &to_json(rows_by_id)?)?;
    write_file(
        &snapshot_file(rows_path, CANDIDATES_FILE_NAME),
        &candidate_lines.join("\n"),
    )?;
    write_file(
        &snapshot_file(rows_path, OPTIONS_FILE_NAME),
        &to_json(picker_options)?,
    )
}

/// Runs `fzf_command` over the snapshot with live-lookup bindings. Callers choose whether fzf's
/// stdout is captured or passed through; fzf's exit status is returned unchanged either way.
pub fn run_picker(
    rows_path: &Path,
    initial_query: &str,
    fzf_command: &[String],
    fzf_stdout: Stdio,
) -> Result<Output, String> {
    let rows_path = std::path::absolute(rows_path)
        .map_err(|error| format!("failed to resolve {}: {error}", rows_path.display()))?;
    let rows_by_id = read_rows(&rows_path)?;
    let picker_options = read_options(&rows_path)?;
    let candidates_text =
        fs::read_to_string(snapshot_file(&rows_path, CANDIDATES_FILE_NAME)).unwrap_or_default();

    // A new snapshot invalidates every earlier query's results and the reload-mode marker.
    reset_query_state(&rows_path, &rows_by_id)?;

    let (fzf_program, fzf_arguments) = fzf_command
        .split_first()
        .ok_or_else(|| "picker run needs an fzf command after --".to_string())?;
    let worktree_manager = env::current_exe()
        .map_err(|error| format!("failed to locate current executable: {error}"))?;
    let rows_path_text = rows_path.to_string_lossy().to_string();
    let worktree_manager_text = worktree_manager.to_string_lossy().to_string();
    let query_command = shell_join(&[
        &worktree_manager_text,
        "picker",
        "query",
        "--data",
        &rows_path_text,
        "--",
    ]) + " \"$FZF_QUERY\"";
    let accept_command = shell_join(&[
        &worktree_manager_text,
        "picker",
        "accept",
        "--data",
        &rows_path_text,
    ]) + " --selected {1} -- {q}";
    let recorded_branches = recorded_branches(&rows_by_id);
    let candidates_path = snapshot_file(&rows_path, CANDIDATES_FILE_NAME);
    let change_command = query_change_command(
        &query_command,
        &candidates_path,
        &recorded_branches,
        picker_options.pr_numbers,
        false,
    );
    let load_command = query_change_command(
        &query_command,
        &candidates_path,
        &recorded_branches,
        picker_options.pr_numbers,
        true,
    );

    let mut fzf_process = Command::new(fzf_program)
        .args(fzf_arguments)
        // The bindings below are POSIX sh snippets regardless of the caller's shell.
        .arg("--with-shell=/bin/sh -c")
        .arg(format!("--query={initial_query}"))
        .arg(format!("--bind=enter:transform({accept_command})"))
        .arg(format!("--bind=start:transform({change_command})"))
        .arg(format!("--bind=change:transform({change_command})"))
        .arg(format!("--bind=load:transform({load_command})"))
        .env("FZF_DEFAULT_OPTS", "")
        .env("FZF_DEFAULT_OPTS_FILE", "")
        .stdin(Stdio::piped())
        .stdout(fzf_stdout)
        .spawn()
        .map_err(|error| format!("failed to start {fzf_program}: {error}"))?;

    if let Some(mut fzf_input) = fzf_process.stdin.take() {
        // fzf may exit before reading every candidate (for example on Escape); that is not an error.
        fzf_input.write_all(candidates_text.as_bytes()).ok();
    }

    fzf_process
        .wait_with_output()
        .map_err(|error| format!("failed to wait for {fzf_program}: {error}"))
}

fn reset_query_state(
    rows_path: &Path,
    rows_by_id: &BTreeMap<String, PickerRow>,
) -> Result<(), String> {
    write_file(&snapshot_file(rows_path, STATUS_FILE_NAME), DEFAULT_STATUS)?;
    remove_if_present(&snapshot_file(rows_path, EXTERNAL_QUERY_MARKER_NAME))?;

    let snapshot_directory = rows_path.parent().unwrap_or(Path::new("."));
    let previous_entries = fs::read_dir(snapshot_directory)
        .map_err(|error| format!("failed to read {}: {error}", snapshot_directory.display()))?;
    for previous_entry in previous_entries.flatten() {
        let entry_name = previous_entry.file_name().to_string_lossy().to_string();
        if entry_name.starts_with("query-") && entry_name.ends_with(".json") {
            remove_if_present(&previous_entry.path())?;
        }
    }

    let all_row_ids: Vec<&String> = rows_by_id.keys().collect();
    write_file(&query_result_path(rows_path, ""), &to_json(&all_row_ids)?)
}

/// Branch names that switch the picker into reload mode because a destination claims them.
fn recorded_branches(rows_by_id: &BTreeMap<String, PickerRow>) -> Vec<String> {
    rows_by_id
        .values()
        .flat_map(|row| &row.associations)
        .filter(|association| association.is_recorded())
        .map(|association| association.branch.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Builds the sh snippet fzf runs on start, change and load. It prints the fzf action to take.
///
/// Shell builtins decide the mode so ordinary typing never starts another process. The marker
/// file records that the list currently shows reload results and must be restored afterwards.
pub fn query_change_command(
    query_command: &str,
    candidates_path: &Path,
    recorded_branches: &[String],
    accepts_pr_numbers: bool,
    on_load: bool,
) -> String {
    let reload_action = shell_quote(&format!("disable-search+reload({query_command})"));
    let restore_command = shell_join(&["cat", &candidates_path.to_string_lossy()]);
    let restore_action = shell_quote(&format!("enable-search+reload({restore_command})"));
    let marker_path = shell_quote(
        &candidates_path
            .with_file_name(EXTERNAL_QUERY_MARKER_NAME)
            .to_string_lossy(),
    );
    let status_path = shell_quote(
        &candidates_path
            .with_file_name(STATUS_FILE_NAME)
            .to_string_lossy(),
    );
    let branch_case = if recorded_branches.is_empty() {
        String::new()
    } else {
        let branch_patterns: Vec<String> = recorded_branches
            .iter()
            .map(|branch| shell_quote(branch))
            .collect();
        format!(
            r#"case "$normalized_query" in {}) external_query=yes ;; esac; "#,
            branch_patterns.join("|")
        )
    };
    let number_case = if accepts_pr_numbers {
        concat!(
            r#"pr_number="${normalized_query#\#}"; "#,
            r#"case "$pr_number" in ""|*[!0-9]*) ;; *) external_query=yes ;; esac; "#
        )
    } else {
        ""
    };
    let mode_actions = if on_load {
        format!(
            r#"if [ -z "$external_query" ] && [ -f {marker_path} ]; then rm -f {marker_path}; fi"#
        )
    } else {
        // Keep the marker until fzf loads the restored list; rapid typing can cancel a reload.
        format!(
            concat!(
                r#"if [ "$external_query" = yes ]; then : > {marker}; printf '%s\n' {reload}; "#,
                r#"elif [ -f {marker} ]; then printf '%s' '{status}' > {status_path}; "#,
                r#"printf '%s\n' {restore}; fi"#
            ),
            marker = marker_path,
            reload = reload_action,
            status = DEFAULT_STATUS,
            status_path = status_path,
            restore = restore_action,
        )
    };

    format!(
        concat!(
            r#"normalized_query="${{FZF_QUERY#"${{FZF_QUERY%%[![:space:]]*}}"}}"; "#,
            r#"normalized_query="${{normalized_query%"${{normalized_query##*[![:space:]]}}"}}"; "#,
            "external_query=; {branch_case}",
            r#"case "$normalized_query" in https://github.com/*/*/pull/*) "#,
            r#"pr_number="${{normalized_query##*/pull/}}"; pr_number="${{pr_number%%[/?#]*}}"; "#,
            r#"case "$pr_number" in ""|*[!0-9]*) ;; *) external_query=yes ;; esac ;; esac; "#,
            "{number_case}{mode_actions}"
        ),
        branch_case = branch_case,
        number_case = number_case,
        mode_actions = mode_actions,
    )
}

/// The rows a reload-mode query matched, and the message to show when none did.
#[derive(Debug, PartialEq, Eq)]
pub struct QueryResolution {
    pub result_lines: Vec<String>,
    pub status: String,
}

/// Resolves a query against the snapshot. PR queries may call GitHub; other queries use
/// `fzf --filter` so ranking matches what fzf shows for ordinary typing.
pub fn resolve_query(rows_path: &Path, query: &str) -> Result<QueryResolution, String> {
    let rows_by_id = read_rows(rows_path)?;
    let picker_options = read_options(rows_path)?;
    let candidate_lines: Vec<String> =
        fs::read_to_string(snapshot_file(rows_path, CANDIDATES_FILE_NAME))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();

    Ok(
        match matching_lines(&rows_by_id, &picker_options, &candidate_lines, query) {
            Ok(query_resolution) => query_resolution,
            Err(error) => QueryResolution {
                result_lines: Vec::new(),
                status: format!(
                    "PR lookup failed: {error}. Edit the URL to retry, or search a branch name."
                ),
            },
        },
    )
}

fn matching_lines(
    rows_by_id: &BTreeMap<String, PickerRow>,
    picker_options: &PickerOptions,
    candidate_lines: &[String],
    query: &str,
) -> Result<QueryResolution, String> {
    let normalized_query = query.trim();
    let exact_row_ids: BTreeSet<&String> = rows_by_id
        .iter()
        .filter(|(_, row)| {
            !normalized_query.is_empty()
                && row
                    .exact_queries
                    .iter()
                    .any(|exact_query| exact_query == normalized_query)
        })
        .map(|(row_id, _)| row_id)
        .collect();
    let pr_query =
        if exact_row_ids.is_empty() && is_pr_query(normalized_query, picker_options.pr_numbers) {
            pr_reference_url(normalized_query, &picker_options.repository_url)?
        } else {
            normalized_query.to_string()
        };

    match parse_pr_url(&pr_query) {
        Some(parsed_pr_url) if exact_row_ids.is_empty() => Ok(pr_matching_lines(
            rows_by_id,
            picker_options,
            candidate_lines,
            &pr_query,
            &parsed_pr_url.number,
        )?),
        _ => Ok(text_matching_lines(
            rows_by_id,
            picker_options,
            candidate_lines,
            &exact_row_ids,
            query,
        )),
    }
}

/// PR matches come from a recorded PR URL when one exists (no network), otherwise from the PR's
/// head branch. Rows with explicit claims win over rows that only share the branch name.
fn pr_matching_lines(
    rows_by_id: &BTreeMap<String, PickerRow>,
    picker_options: &PickerOptions,
    candidate_lines: &[String],
    pr_url: &str,
    pr_number: &str,
) -> Result<QueryResolution, String> {
    let canonical_url = canonical_pr_url(pr_url);
    let all_associations: Vec<(&String, &BranchAssociation)> = rows_by_id
        .iter()
        .flat_map(|(row_id, row)| {
            row.associations
                .iter()
                .map(move |association| (row_id, association))
        })
        .collect();
    let url_matched_branches: BTreeSet<(&str, &str)> = all_associations
        .iter()
        .filter(|(_, association)| canonical_pr_url(&association.url) == canonical_url)
        .map(|(_, association)| (association.repository.as_str(), association.branch.as_str()))
        .collect();

    let (matching_associations, status): (Vec<&(&String, &BranchAssociation)>, String) =
        if url_matched_branches.is_empty() {
            let pr_head = resolve_and_cache_pr(pr_url)?;
            let snapshot_repository = repository_identity(&picker_options.repository_url);
            let branch_matches = all_associations
                .iter()
                .filter(|(_, association)| {
                    (association.repository == pr_head.repository
                        || association.repository == snapshot_repository)
                        && association.branch == pr_head.branch
                })
                .collect();
            let missing_destination = picker_options
                .missing_destination
                .as_deref()
                .unwrap_or("No matching destination for branch {branch}.");

            (
                branch_matches,
                missing_destination.replace("{branch}", &pr_head.branch),
            )
        } else {
            let recorded_matches = all_associations
                .iter()
                .filter(|(_, association)| {
                    url_matched_branches
                        .contains(&(association.repository.as_str(), association.branch.as_str()))
                })
                .collect();

            (
                recorded_matches,
                "No matching destination for this PR.".to_string(),
            )
        };

    let claimed_row_ids: BTreeSet<&String> = matching_associations
        .iter()
        .filter(|(_, association)| association.is_recorded())
        .map(|(row_id, _)| *row_id)
        .collect();
    let matching_row_ids: BTreeSet<&String> = if claimed_row_ids.is_empty() {
        matching_associations
            .iter()
            .map(|(row_id, _)| *row_id)
            .collect()
    } else {
        claimed_row_ids
    };
    let pr_label = format!("\t\x1b[35mPR #{pr_number}\x1b[0m  ");
    let result_lines = candidate_lines
        .iter()
        .filter(|line| matching_row_ids.contains(&candidate_id(line).to_string()))
        .map(|line| line.replacen('\t', &pr_label, 1))
        .collect();

    Ok(QueryResolution {
        result_lines,
        status,
    })
}

/// Exact and claimed-branch queries narrow the candidates first; fzf then ranks the rest.
fn text_matching_lines(
    rows_by_id: &BTreeMap<String, PickerRow>,
    picker_options: &PickerOptions,
    candidate_lines: &[String],
    exact_row_ids: &BTreeSet<&String>,
    query: &str,
) -> QueryResolution {
    let normalized_query = query.trim();
    let claimed_row_ids: BTreeSet<&String> = if exact_row_ids.is_empty() {
        rows_by_id
            .iter()
            .filter(|(_, row)| {
                row.associations.iter().any(|association| {
                    association.is_recorded() && association.branch == normalized_query
                })
            })
            .map(|(row_id, _)| row_id)
            .collect()
    } else {
        exact_row_ids.clone()
    };
    let searched_lines: Vec<&String> = candidate_lines
        .iter()
        .filter(|line| {
            claimed_row_ids.is_empty() || claimed_row_ids.contains(&candidate_id(line).to_string())
        })
        .collect();
    let default_filter_arguments = [
        "--ansi",
        "--delimiter=\t",
        "--with-nth=2..",
        "--tiebreak=index",
    ]
    .map(str::to_string)
    .to_vec();
    let filter_arguments = picker_options
        .filter_arguments
        .as_ref()
        .unwrap_or(&default_filter_arguments);
    let searched_text = searched_lines
        .iter()
        .map(|line| line.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    // Reuse fzf's ranking while keeping the original ANSI rows for presentation.
    let filtered_text = fzf_filter(filter_arguments, query, &searched_text);
    let candidate_lines_by_id: HashMap<&str, &String> = searched_lines
        .iter()
        .map(|line| (candidate_id(line), *line))
        .collect();
    let result_lines = filtered_text
        .lines()
        .filter_map(|filtered_line| candidate_lines_by_id.get(candidate_id(filtered_line)))
        .map(|line| line.to_string())
        .collect();

    QueryResolution {
        result_lines,
        status: "No matching destination. Edit your search or paste a GitHub PR URL.".to_string(),
    }
}

/// Runs `fzf --filter`; a missing fzf or no matches both yield no lines.
fn fzf_filter(filter_arguments: &[String], query: &str, candidates_text: &str) -> String {
    let Ok(mut fzf_process) = Command::new("fzf")
        .args(filter_arguments)
        .arg("--filter")
        .arg(query)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return String::new();
    };

    if let Some(mut fzf_input) = fzf_process.stdin.take() {
        fzf_input.write_all(candidates_text.as_bytes()).ok();
    }

    fzf_process
        .wait_with_output()
        .map(|fzf_result| String::from_utf8_lossy(&fzf_result.stdout).to_string())
        .unwrap_or_default()
}

/// Records the status message and the matched ids so Enter and callers can validate selections.
pub fn record_query_resolution(
    rows_path: &Path,
    query: &str,
    query_resolution: &QueryResolution,
) -> Result<(), String> {
    write_file(
        &snapshot_file(rows_path, STATUS_FILE_NAME),
        &query_resolution.status,
    )?;

    let matched_row_ids: Vec<&str> = query_resolution
        .result_lines
        .iter()
        .map(|line| candidate_id(line))
        .collect();
    let result_path = query_result_path(rows_path, query);
    let temporary_result_path = result_path.with_extension(format!("{}.tmp", std::process::id()));
    write_file(&temporary_result_path, &to_json(&matched_row_ids)?)?;
    // An atomic rename keeps Enter validation from reading a half-written result.
    fs::rename(&temporary_result_path, &result_path)
        .map_err(|error| format!("failed to write {}: {error}", result_path.display()))
}

/// The lines fzf shows for a reload: matching rows, or one non-selectable status row.
pub fn format_query_output(query_resolution: &QueryResolution) -> String {
    if query_resolution.result_lines.is_empty() {
        format!("!\t{}", query_resolution.status.replace('\n', " "))
    } else {
        query_resolution.result_lines.join("\n")
    }
}

/// Chooses fzf's Enter action: accept only rows that belong to the current query's results.
pub fn accept_action(rows_path: &Path, query: &str, selected_id: &str) -> Result<String, String> {
    let rows_by_id = read_rows(rows_path)?;
    let picker_options = read_options(rows_path)?;
    let normalized_query = query.trim();
    let is_recorded_branch_query = rows_by_id
        .values()
        .flat_map(|row| &row.associations)
        .any(|association| association.is_recorded() && association.branch == normalized_query);
    // Ordinary text is filtered by fzf itself, so any snapshot row it shows is current.
    let is_live_search =
        !is_pr_query(query, picker_options.pr_numbers) && !is_recorded_branch_query;
    let result_path = query_result_path(rows_path, query);
    let is_current_result = fs::read_to_string(&result_path)
        .ok()
        .and_then(|result_text| serde_json::from_str::<Vec<String>>(&result_text).ok())
        .is_some_and(|matched_row_ids| matched_row_ids.iter().any(|row_id| row_id == selected_id));

    Ok(
        if (is_live_search && rows_by_id.contains_key(selected_id)) || is_current_result {
            "accept".to_string()
        } else {
            STALE_SELECTION_ACTION.to_string()
        },
    )
}

/// Where the matched ids for `query` are stored; callers may read it after fzf exits.
pub fn query_result_path(rows_path: &Path, query: &str) -> PathBuf {
    snapshot_file(
        rows_path,
        &format!("query-{}.json", crate::sha256_hex(query)),
    )
}

fn candidate_id(candidate_line: &str) -> &str {
    candidate_line.split('\t').next().unwrap_or_default()
}

fn snapshot_file(rows_path: &Path, file_name: &str) -> PathBuf {
    rows_path.with_file_name(file_name)
}

fn read_rows(rows_path: &Path) -> Result<BTreeMap<String, PickerRow>, String> {
    let rows_text = fs::read_to_string(rows_path)
        .map_err(|error| format!("failed to read {}: {error}", rows_path.display()))?;

    serde_json::from_str(&rows_text)
        .map_err(|error| format!("failed to parse {}: {error}", rows_path.display()))
}

fn read_options(rows_path: &Path) -> Result<PickerOptions, String> {
    let options_path = snapshot_file(rows_path, OPTIONS_FILE_NAME);
    match fs::read_to_string(&options_path) {
        Ok(options_text) => serde_json::from_str(&options_text)
            .map_err(|error| format!("failed to parse {}: {error}", options_path.display())),
        Err(_) => Ok(PickerOptions::default()),
    }
}

fn to_json(value: &impl Serialize) -> Result<String, String> {
    serde_json::to_string(value).map_err(|error| format!("failed to encode JSON: {error}"))
}

fn write_file(path: &Path, contents: &str) -> Result<(), String> {
    fs::write(path, contents)
        .map_err(|error| format!("failed to write {}: {error}", path.display()))
}

fn remove_if_present(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("failed to remove {}: {error}", path.display())),
    }
}

/// Quotes like Python's `shlex.quote`, so commands embedded in fzf bindings stay single words.
pub fn shell_quote(text: &str) -> String {
    if text.is_empty() {
        return "''".to_string();
    }

    let is_safe = text
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "@%+=:,./-_".contains(character));
    if is_safe {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r#"'"'"'"#))
    }
}

fn shell_join(words: &[&str]) -> String {
    words
        .iter()
        .map(|word| shell_quote(word))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn live_search_dispatch_only_reloads_for_prs_claims_and_mode_changes() {
        let snapshot_directory = tempdir().unwrap();
        let candidates_path = snapshot_directory.path().join(CANDIDATES_FILE_NAME);
        let recorded_branches = vec!["feature".to_string()];
        let change_command = query_change_command(
            "echo query",
            &candidates_path,
            &recorded_branches,
            false,
            false,
        );
        let load_command = query_change_command(
            "echo query",
            &candidates_path,
            &recorded_branches,
            false,
            true,
        );
        let action_for = |command: &str, query: &str| {
            let shell_result = Command::new("/bin/sh")
                .args(["-c", command])
                .env("FZF_QUERY", query)
                .output()
                .unwrap();
            assert!(shell_result.status.success());
            String::from_utf8(shell_result.stdout)
                .unwrap()
                .trim()
                .to_string()
        };

        for query in [
            "f",
            "fea",
            "window name",
            "https://github.com/owner/repo/pull/",
        ] {
            assert_eq!(action_for(&change_command, query), "", "{query}");
        }
        assert!(action_for(&change_command, "feature").starts_with("disable-search+reload("));
        assert!(action_for(&change_command, "features").starts_with("enable-search+reload(cat "));
        assert!(
            action_for(&change_command, "features again").starts_with("enable-search+reload(cat ")
        );
        action_for(&load_command, "features again");
        assert_eq!(action_for(&change_command, "features again"), "");
        assert!(
            action_for(&change_command, "https://github.com/owner/repo/pull/7")
                .starts_with("disable-search+reload(")
        );
        assert!(action_for(&change_command, "").starts_with("enable-search+reload(cat "));
        action_for(&load_command, "");
        assert_eq!(action_for(&change_command, ""), "");
    }

    #[test]
    fn pr_numbers_reload_only_when_enabled() {
        let snapshot_directory = tempdir().unwrap();
        let candidates_path = snapshot_directory.path().join(CANDIDATES_FILE_NAME);
        let action_for = |accepts_pr_numbers: bool, query: &str| {
            let change_command = query_change_command(
                "echo query",
                &candidates_path,
                &[],
                accepts_pr_numbers,
                false,
            );
            let shell_result = Command::new("/bin/sh")
                .args(["-c", &change_command])
                .env("FZF_QUERY", query)
                .output()
                .unwrap();
            String::from_utf8(shell_result.stdout)
                .unwrap()
                .trim()
                .to_string()
        };

        assert_eq!(action_for(false, "#84"), "");
        assert!(action_for(true, " #84 ").starts_with("disable-search+reload("));
        assert!(action_for(true, "84").starts_with("disable-search+reload("));
    }

    #[test]
    fn shell_quote_matches_python_shlex() {
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("/tmp/a-b_c.json"), "/tmp/a-b_c.json");
        assert_eq!(shell_quote("it's here"), r#"'it'"'"'s here'"#);
    }
}
