//! Resolve GitHub pull requests to their head branches and normalize repository identities.
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::LazyLock,
    time::{SystemTime, UNIX_EPOCH},
};

const PR_CACHE_TTL_SECONDS: f64 = 300.0;
const PR_CACHE_DIRECTORY: &str = "agent-notify/prs";

static PR_URL_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^https://github\.com/([^/]+)/([^/]+)/pull/([0-9]+)(?:[/?#].*)?$").unwrap()
});
static PR_NUMBER_PATTERN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#?[0-9]+$").unwrap());
static REMOTE_SCHEME_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\w+://(?:[^/@]+@)?").unwrap());

/// The parts of a GitHub pull request URL, as written in the URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequestUrl {
    pub owner: String,
    pub repository_name: String,
    pub number: String,
}

/// The repository and branch a pull request merges from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequestHead {
    pub repository: String,
    pub branch: String,
}

pub fn parse_pr_url(text: &str) -> Option<PullRequestUrl> {
    PR_URL_PATTERN
        .captures(text)
        .map(|pr_url_parts| PullRequestUrl {
            owner: pr_url_parts[1].to_string(),
            repository_name: pr_url_parts[2].to_string(),
            number: pr_url_parts[3].to_string(),
        })
}

/// Lowercases owner and repository and drops suffixes such as `/files`, so URL variants compare equal.
pub fn canonical_pr_url(text: &str) -> String {
    let Some(pr_url) = parse_pr_url(text.trim()) else {
        return String::new();
    };
    let number_without_padding = pr_url.number.trim_start_matches('0');

    format!(
        "https://github.com/{}/{}/pull/{}",
        pr_url.owner.to_lowercase(),
        pr_url.repository_name.to_lowercase(),
        if number_without_padding.is_empty() {
            "0"
        } else {
            number_without_padding
        }
    )
}

pub fn is_pr_number(text: &str) -> bool {
    PR_NUMBER_PATTERN.is_match(text)
}

pub fn is_pr_query(query: &str, accepts_pr_numbers: bool) -> bool {
    let normalized_query = query.trim();

    parse_pr_url(normalized_query).is_some()
        || (accepts_pr_numbers && is_pr_number(normalized_query))
}

/// Reduces SSH, HTTPS and scp-style remotes to `host/owner/repository` in lowercase.
pub fn repository_identity(remote_url: &str) -> String {
    let without_scheme = REMOTE_SCHEME_PATTERN.replace(remote_url.trim(), "");
    let without_ssh_user = without_scheme
        .strip_prefix("git@")
        .unwrap_or(&without_scheme);
    let slash_separated = without_ssh_user.replacen(':', "/", 1);

    slash_separated
        .strip_suffix(".git")
        .unwrap_or(&slash_separated)
        .trim_end_matches('/')
        .to_lowercase()
}

/// Expands a bare PR number against `repository_url`, or validates that a PR URL belongs to it.
pub fn pr_reference_url(reference: &str, repository_url: &str) -> Result<String, String> {
    if is_pr_number(reference) {
        return Ok(format!(
            "{repository_url}/pull/{}",
            reference.trim_start_matches('#')
        ));
    }

    let pr_url = canonical_pr_url(reference);
    if pr_url.is_empty() {
        return Err("Expected a GitHub PR number or URL.".to_string());
    }

    let pr_repository_url = pr_url.split("/pull/").next().unwrap_or_default();
    if !repository_url.is_empty()
        && repository_identity(pr_repository_url) != repository_identity(repository_url)
    {
        return Err(format!("PR URL does not belong to {repository_url}"));
    }

    Ok(pr_url)
}

/// Asks GitHub for the PR's head, including heads in forks. Never cached.
pub fn resolve_pr(pr_url: &str) -> Result<PullRequestHead, String> {
    let parsed_pr_url =
        parse_pr_url(pr_url).ok_or_else(|| "Expected a GitHub PR URL.".to_string())?;
    let api_path = format!(
        "repos/{}/{}/pulls/{}",
        parsed_pr_url.owner, parsed_pr_url.repository_name, parsed_pr_url.number
    );
    let response_text = gh_output(&["api", &api_path], None)?;
    let pull_request: ApiPullRequest = serde_json::from_str(&response_text)
        .map_err(|error| format!("could not parse GitHub PR response: {error}"))?;
    let head_repository = pull_request.head.repo.ok_or_else(|| {
        "The PR’s source repository has been deleted; link its branch explicitly.".to_string()
    })?;

    Ok(PullRequestHead {
        repository: format!("github.com/{}", head_repository.full_name.to_lowercase()),
        branch: pull_request.head.reference,
    })
}

#[derive(Deserialize)]
struct ApiPullRequest {
    head: ApiPullRequestHead,
}

#[derive(Deserialize)]
struct ApiPullRequestHead {
    repo: Option<ApiRepository>,
    #[serde(rename = "ref")]
    reference: String,
}

#[derive(Deserialize)]
struct ApiRepository {
    full_name: String,
}

/// Like `resolve_pr`, but reuses lookups from the last five minutes for interactive search.
pub fn resolve_and_cache_pr(pr_url: &str) -> Result<PullRequestHead, String> {
    let cache_path = pr_cache_path(&canonical_pr_url(pr_url));
    let now_seconds = unix_time_seconds();

    if let Some(cached_head) = read_cached_pr_head(&cache_path, now_seconds) {
        return Ok(cached_head);
    }

    let resolved_head = resolve_pr(pr_url)?;
    // Only successful lookups are cached, and a read-only cache must not prevent PR search.
    // Ownership claims still validate against GitHub through `resolve_pr`.
    store_cached_pr_head(&cache_path, &resolved_head, now_seconds).ok();

    Ok(resolved_head)
}

/// The cache is shared with other navigation tools, so its location and format stay fixed.
pub fn pr_cache_path(canonical_url: &str) -> PathBuf {
    let cache_root = env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".cache")
        });

    cache_root
        .join(PR_CACHE_DIRECTORY)
        .join(format!("{}.json", crate::sha256_hex(canonical_url)))
}

#[derive(Serialize, Deserialize)]
struct CachedPullRequestHead {
    repository: String,
    branch: String,
    resolved_at: f64,
}

/// Missing, expired and malformed entries all read as absent so lookups fall back to GitHub.
pub fn read_cached_pr_head(cache_path: &Path, now_seconds: f64) -> Option<PullRequestHead> {
    let cached_head: CachedPullRequestHead =
        serde_json::from_str(&fs::read_to_string(cache_path).ok()?).ok()?;
    let age_seconds = now_seconds - cached_head.resolved_at;

    ((0.0..PR_CACHE_TTL_SECONDS).contains(&age_seconds)
        && !cached_head.repository.is_empty()
        && !cached_head.branch.is_empty())
    .then_some(PullRequestHead {
        repository: cached_head.repository,
        branch: cached_head.branch,
    })
}

/// Writes the cache entry atomically so concurrent pickers never read a partial file.
pub fn store_cached_pr_head(
    cache_path: &Path,
    resolved_head: &PullRequestHead,
    now_seconds: f64,
) -> Result<(), String> {
    let cache_directory = cache_path
        .parent()
        .ok_or_else(|| "PR cache path has no parent directory".to_string())?;
    let temporary_cache_path = cache_path.with_extension(format!("{}.tmp", std::process::id()));
    let cache_contents = serde_json::to_string(&CachedPullRequestHead {
        repository: resolved_head.repository.clone(),
        branch: resolved_head.branch.clone(),
        resolved_at: now_seconds,
    })
    .map_err(|error| error.to_string())?;

    let write_result = fs::create_dir_all(cache_directory)
        .and_then(|()| fs::write(&temporary_cache_path, cache_contents))
        .and_then(|()| fs::rename(&temporary_cache_path, cache_path));
    if write_result.is_err() {
        fs::remove_file(&temporary_cache_path).ok();
    }

    write_result.map_err(|error| error.to_string())
}

fn unix_time_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or_default()
}

/// Runs `gh` without a terminal on stdin so it never consumes keys meant for the picker.
/// Repository-relative commands such as `gh repo view` need `working_directory`.
pub fn gh_output(arguments: &[&str], working_directory: Option<&Path>) -> Result<String, String> {
    let mut gh_command = Command::new("gh");
    gh_command.args(arguments).stdin(Stdio::null());
    if let Some(working_directory) = working_directory {
        gh_command.current_dir(working_directory);
    }
    let gh_result = gh_command
        .output()
        .map_err(|error| format!("failed to start gh: {error}"))?;

    if gh_result.status.success() {
        return Ok(String::from_utf8_lossy(&gh_result.stdout)
            .trim()
            .to_string());
    }

    let gh_error = String::from_utf8_lossy(&gh_result.stderr)
        .trim()
        .to_string();
    Err(if gh_error.is_empty() {
        "gh failed".to_string()
    } else {
        gh_error
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn remote_identity_matches_ssh_and_https() {
        for remote_url in [
            "git@github.com:Owner/Repo.git",
            "https://github.com/Owner/Repo.git",
            "ssh://git@github.com/Owner/Repo.git",
        ] {
            assert_eq!(repository_identity(remote_url), "github.com/owner/repo");
        }
    }

    #[test]
    fn canonical_pr_url_ignores_case_suffixes_and_padding() {
        assert_eq!(
            canonical_pr_url(" https://github.com/Owner/Repo/pull/007/files?x=1#discussion "),
            "https://github.com/owner/repo/pull/7"
        );
        assert_eq!(canonical_pr_url("https://github.com/owner/repo/pull/"), "");
    }

    #[test]
    fn pr_numbers_expand_against_the_repository() {
        for reference in ["84", "#84"] {
            assert_eq!(
                pr_reference_url(reference, "https://github.com/owner/repo").unwrap(),
                "https://github.com/owner/repo/pull/84"
            );
        }
    }

    #[test]
    fn pr_urls_from_other_repositories_are_rejected() {
        assert_eq!(
            pr_reference_url(
                "https://github.com/other/repo/pull/1",
                "https://github.com/owner/repo"
            )
            .unwrap_err(),
            "PR URL does not belong to https://github.com/owner/repo"
        );
        assert!(pr_reference_url("feature", "https://github.com/owner/repo").is_err());
    }

    #[test]
    fn pr_queries_only_accept_numbers_when_enabled() {
        assert!(is_pr_query(" https://github.com/owner/repo/pull/7 ", false));
        assert!(!is_pr_query("#7", false));
        assert!(is_pr_query("#7", true));
        assert!(!is_pr_query("7a", true));
    }

    #[test]
    fn cached_heads_expire_after_five_minutes() {
        let cache_directory = tempdir().unwrap();
        let cache_path = cache_directory.path().join("prs/entry.json");
        let feature_head = PullRequestHead {
            repository: "github.com/owner/repo".to_string(),
            branch: "feature".to_string(),
        };

        store_cached_pr_head(&cache_path, &feature_head, 1000.0).unwrap();

        assert_eq!(
            read_cached_pr_head(&cache_path, 1299.0),
            Some(feature_head.clone())
        );
        assert_eq!(read_cached_pr_head(&cache_path, 1301.0), None);
        assert_eq!(read_cached_pr_head(&cache_path, 999.0), None);
    }

    #[test]
    fn corrupt_or_incomplete_cache_entries_read_as_absent() {
        let cache_directory = tempdir().unwrap();
        let cache_path = cache_directory.path().join("entry.json");

        fs::write(&cache_path, "broken JSON").unwrap();
        assert_eq!(read_cached_pr_head(&cache_path, 0.0), None);

        fs::write(
            &cache_path,
            r#"{"repository":"github.com/owner/repo","branch":"","resolved_at":0}"#,
        )
        .unwrap();
        assert_eq!(read_cached_pr_head(&cache_path, 1.0), None);
    }

    #[test]
    fn cache_path_is_shared_with_existing_navigation_tools() {
        let cache_path = pr_cache_path("https://github.com/owner/repo/pull/7");

        assert!(cache_path.ends_with(format!(
            "agent-notify/prs/{}.json",
            crate::sha256_hex("https://github.com/owner/repo/pull/7")
        )));
    }
}
