pub mod github;
pub mod navigation;
pub mod picker;

use rand::{Rng, distr::Alphanumeric};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fmt,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub const CONFIG_FILE_NAME: &str = "agent-worktree.config.json";
pub const SETUP_REPOSITORY_ROOT_ENV: &str = "WORKTREE_MANAGER_REPO_ROOT";
pub const BACKGROUND_SETUP_WORKER_COMMAND: &str = "__run-background-setup";
const WORKTREE_DIRECTORY_NAME: &str = ".worktrees";
const WORKTREE_IGNORE_PATTERN: &str = "/.worktrees/";
const BACKGROUND_SETUP_DIRECTORY: &str = "worktree-manager/setup";
const SETUP_LOCK_REASON: &str = "worktree-manager setup incomplete";

#[derive(Debug, PartialEq, Eq)]
pub struct WorktreeOutcome {
    pub name: String,
    pub branch: String,
    pub path: PathBuf,
    pub config_missing: bool,
    pub setup_commands_run: usize,
    pub background_setup: Option<BackgroundSetup>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct BackgroundSetup {
    pub repository_root: PathBuf,
    pub worktree_path: PathBuf,
    pub commands: Vec<String>,
    pub log_path: PathBuf,
    pub status_path: PathBuf,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeConfig {
    #[serde(default)]
    pub setup_commands: Vec<String>,
    #[serde(default)]
    pub background_setup_commands: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeBase {
    OriginMain,
    LocalBranch(String),
    /// Any revision named with `--base`, passed to Git as written.
    Revision(String),
}

impl WorktreeBase {
    fn reference(&self) -> String {
        match self {
            Self::OriginMain => "refs/remotes/origin/main".to_string(),
            Self::LocalBranch(branch_name) => format!("refs/heads/{branch_name}"),
            Self::Revision(revision) => revision.clone(),
        }
    }
}

/// The branch a new worktree checks out: a new branch started from a base, or one that exists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeBranch {
    New { name: String, base: WorktreeBase },
    Existing(String),
}

impl WorktreeBranch {
    fn name(&self) -> &str {
        match self {
            Self::New { name, .. } | Self::Existing(name) => name,
        }
    }
}

impl fmt::Display for WorktreeBase {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OriginMain => formatter.write_str("origin/main"),
            Self::LocalBranch(branch_name) => formatter.write_str(branch_name),
            Self::Revision(revision) => formatter.write_str(revision),
        }
    }
}

pub fn list_worktree_bases(cwd: &Path) -> Result<Vec<WorktreeBase>, String> {
    let git_context = discover_git_context(cwd)?;
    let local_branches = git_output(
        &git_context.repo_root,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname:short)",
            "refs/heads",
        ],
    )?;

    Ok(local_branches
        .lines()
        .map(|branch_name| WorktreeBase::LocalBranch(branch_name.to_string()))
        .collect())
}

pub fn current_worktree_base(cwd: &Path) -> Result<Option<WorktreeBase>, String> {
    let output = git_status(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;

    if output.status.success() {
        let branch_name = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Ok(Some(WorktreeBase::LocalBranch(branch_name)));
    }

    if output.status.code() == Some(1) {
        return Ok(None);
    }

    Err(format!(
        "failed to determine the checked-out branch: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

#[derive(Debug, PartialEq, Eq)]
struct GitContext {
    repo_root: PathBuf,
}

pub fn create_and_setup_worktree(
    cwd: &Path,
    worktree_name: &str,
) -> Result<WorktreeOutcome, String> {
    create_and_setup_worktree_from_base(cwd, worktree_name, &WorktreeBase::OriginMain)
}

/// Creates a worktree whose folder and new branch share `worktree_name`.
pub fn create_and_setup_worktree_from_base(
    cwd: &Path,
    worktree_name: &str,
    base: &WorktreeBase,
) -> Result<WorktreeOutcome, String> {
    create_and_setup_worktree_on_branch(
        cwd,
        worktree_name,
        &WorktreeBranch::New {
            name: worktree_name.to_string(),
            base: base.clone(),
        },
    )
}

/// Creates `.worktrees/<worktree_name>` on `worktree_branch` and runs the repository's setup.
pub fn create_and_setup_worktree_on_branch(
    cwd: &Path,
    worktree_name: &str,
    worktree_branch: &WorktreeBranch,
) -> Result<WorktreeOutcome, String> {
    validate_worktree_name(worktree_name)?;

    let git_context = discover_git_context(cwd)?;
    let calling_checkout = &git_context.repo_root;
    ensure_head_exists(calling_checkout)?;
    if let WorktreeBranch::New { name, base } = worktree_branch {
        ensure_base_exists(calling_checkout, base)?;
        ensure_branch_available(calling_checkout, name)?;
    }

    let primary_checkout = primary_checkout(calling_checkout)?;
    let worktree_path = derive_worktree_path(&primary_checkout, worktree_name);
    ensure_target_path_available(&worktree_path)?;

    let config = load_config(&primary_checkout)?;
    let setup_required = config.as_ref().is_some_and(|config| {
        !config.setup_commands.is_empty() || !config.background_setup_commands.is_empty()
    });

    // Keep generated worktrees out of status without changing tracked project files.
    ensure_worktree_directory_is_ignored(&primary_checkout)?;
    // Git registers the lock with the checkout, before another invocation can reuse it.
    create_worktree(
        calling_checkout,
        &worktree_path,
        worktree_branch,
        setup_required,
    )?;

    let setup_commands_run = match &config {
        Some(config) => {
            run_setup_commands(&primary_checkout, &worktree_path, &config.setup_commands)?
        }
        None => 0,
    };
    let background_setup = match &config {
        Some(config) => background_setup_for_commands(
            &primary_checkout,
            &worktree_path,
            worktree_name,
            &config.background_setup_commands,
        )?,
        None => None,
    };
    if setup_required && background_setup.is_none() {
        unlock_setup_worktree(&primary_checkout, &worktree_path)?;
    }

    Ok(WorktreeOutcome {
        name: worktree_name.to_string(),
        branch: worktree_branch.name().to_string(),
        path: worktree_path,
        config_missing: config.is_none(),
        setup_commands_run,
        background_setup,
    })
}

fn primary_checkout(calling_checkout: &Path) -> Result<PathBuf, String> {
    // Git lists the primary checkout (or bare repository) first.
    let primary_checkout = navigation::list_worktrees(calling_checkout)?
        .into_iter()
        .next()
        .ok_or_else(|| "Git did not report a primary checkout".to_string())?;
    if primary_checkout.bare {
        // A bare repository has no primary checkout to provide the setup files.
        return Ok(calling_checkout.to_path_buf());
    }

    Ok(PathBuf::from(primary_checkout.path))
}

/// Decides whether `--branch` checks out an existing local branch or starts one from `base`.
pub fn plan_worktree_branch(
    cwd: &Path,
    branch_name: &str,
    base: WorktreeBase,
) -> Result<WorktreeBranch, String> {
    let git_context = discover_git_context(cwd)?;
    // `--branch` would also expand shorthands such as `@{-1}`; only literal names are accepted.
    let normalized_branch_name = git_output(
        &git_context.repo_root,
        &["check-ref-format", "--branch", branch_name],
    )
    .map_err(|_| format!("'{branch_name}' is not a valid branch name"))?;
    if normalized_branch_name != branch_name {
        return Err(format!("'{branch_name}' is not a valid branch name"));
    }

    Ok(
        if local_branch_exists(&git_context.repo_root, branch_name)? {
            WorktreeBranch::Existing(branch_name.to_string())
        } else {
            WorktreeBranch::New {
                name: branch_name.to_string(),
                base,
            }
        },
    )
}

/// The worktree (linked or primary) that already has `branch_name` checked out, if any.
pub fn find_branch_worktree(cwd: &Path, branch_name: &str) -> Result<Option<PathBuf>, String> {
    let Some(worktree) = navigation::list_worktrees(cwd)?
        .into_iter()
        .find(|worktree| !worktree.branch.is_empty() && worktree.branch == branch_name)
    else {
        return Ok(None);
    };
    let worktree_path = PathBuf::from(worktree.path);
    if worktree.lock_reason.as_deref() == Some("initializing") {
        return Err(format!(
            "Git is still initializing the worktree at '{}'; retry when the checkout is complete",
            worktree_path.display()
        ));
    }
    if worktree.prunable || !worktree_path.is_dir() || !worktree_path.join(".git").exists() {
        return Err(format!(
            "Git lists an unavailable worktree for branch '{branch_name}' at '{}'. If it moved, run `git worktree repair <new-path>`. If it was deleted, review `git worktree list` and `git worktree prune --dry-run --expire now` before pruning",
            worktree_path.display()
        ));
    }
    if worktree.lock_reason.as_deref() == Some(SETUP_LOCK_REASON) {
        return Err(format!(
            "setup is incomplete or in progress for the worktree at '{}'. If setup failed, inspect the checkout and finish setup before running `git worktree unlock <path>`, or unlock and remove it before retrying",
            worktree_path.display()
        ));
    }

    Ok(Some(worktree_path))
}

fn unlock_setup_worktree(repository_root: &Path, worktree_path: &Path) -> Result<(), String> {
    let output = Command::new("git")
        .args(["worktree", "unlock", "--"])
        .arg(worktree_path)
        .current_dir(repository_root)
        .output()
        .map_err(|error| format!("failed to start git worktree unlock: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "failed to unlock worktree at '{}': {}",
            worktree_path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(())
}

fn background_setup_for_commands(
    repository_root: &Path,
    worktree_path: &Path,
    worktree_name: &str,
    commands: &[String],
) -> Result<Option<BackgroundSetup>, String> {
    if commands.is_empty() {
        return Ok(None);
    }

    let setup_directory = git_path(repository_root, BACKGROUND_SETUP_DIRECTORY)?;

    Ok(Some(BackgroundSetup {
        repository_root: repository_root.to_path_buf(),
        worktree_path: worktree_path.to_path_buf(),
        commands: commands.to_vec(),
        log_path: setup_directory.join(format!("{worktree_name}.log")),
        status_path: setup_directory.join(format!("{worktree_name}.status")),
    }))
}

pub fn start_background_setup(
    worker_executable: &Path,
    setup: &BackgroundSetup,
) -> Result<u32, String> {
    let setup_directory = setup
        .log_path
        .parent()
        .ok_or_else(|| "background setup log path has no parent directory".to_string())?;
    fs::create_dir_all(setup_directory).map_err(|error| {
        format!(
            "failed to create background setup directory {}: {error}",
            setup_directory.display()
        )
    })?;
    write_background_setup_status(&setup.status_path, "pending\n")?;

    let log_file = File::create(&setup.log_path).map_err(|error| {
        format!(
            "failed to create background setup log {}: {error}",
            setup.log_path.display()
        )
    })?;
    let stdout_log = log_file.try_clone().map_err(|error| {
        format!(
            "failed to open background setup log {} for stdout: {error}",
            setup.log_path.display()
        )
    })?;

    let mut command = Command::new(worker_executable);
    command
        .arg(BACKGROUND_SETUP_WORKER_COMMAND)
        .arg("--repository-root")
        .arg(&setup.repository_root)
        .arg("--worktree-path")
        .arg(&setup.worktree_path)
        .arg("--status-path")
        .arg(&setup.status_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_log))
        .stderr(Stdio::from(log_file));

    for setup_command in &setup.commands {
        command.arg(format!("--setup-command={setup_command}"));
    }

    configure_detached_process(&mut command);

    match command.spawn() {
        Ok(child) => {
            // A successful launch allows reuse while the optional commands run.
            unlock_setup_worktree(&setup.repository_root, &setup.worktree_path)?;
            Ok(child.id())
        }
        Err(error) => {
            let message = format!(
                "failed to start background setup worker {}: {error}",
                worker_executable.display()
            );
            write_background_setup_status(&setup.status_path, &format!("failed\n{message}\n"))?;
            Err(message)
        }
    }
}

#[cfg(unix)]
fn configure_detached_process(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    // The worker must outlive this CLI and must not receive terminal signals intended for it.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
}

#[cfg(windows)]
fn configure_detached_process(command: &mut Command) {
    use std::os::windows::process::CommandExt;

    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    command.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
}

pub fn run_background_setup_worker(
    repository_root: &Path,
    worktree_path: &Path,
    status_path: &Path,
    setup_commands: &[String],
) -> Result<usize, String> {
    write_background_setup_status(status_path, "running\n")?;

    match run_setup_commands(repository_root, worktree_path, setup_commands) {
        Ok(commands_run) => {
            write_background_setup_status(status_path, "succeeded\n")?;
            Ok(commands_run)
        }
        Err(error) => {
            write_background_setup_status(status_path, &format!("failed\n{error}\n"))?;
            Err(error)
        }
    }
}

fn write_background_setup_status(status_path: &Path, contents: &str) -> Result<(), String> {
    fs::write(status_path, contents).map_err(|error| {
        format!(
            "failed to update background setup status {}: {error}",
            status_path.display()
        )
    })
}

pub fn resolve_worktree_name(input: &str) -> String {
    let trimmed = input.trim();

    if trimmed.is_empty() {
        generate_random_name()
    } else {
        trimmed.to_string()
    }
}

pub fn generate_random_name() -> String {
    rand::rng()
        .sample_iter(&Alphanumeric)
        .take(10)
        .map(char::from)
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

pub fn validate_worktree_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("worktree name cannot be empty".to_string());
    }

    if name == "." || name == ".." || name == "@" {
        return Err(format!("'{name}' is not a valid worktree name"));
    }

    if name.starts_with('-')
        || !name.starts_with(|character: char| character.is_ascii_alphanumeric())
    {
        return Err("worktree name must start with an ASCII letter or number".to_string());
    }

    if !name.ends_with(|character: char| character.is_ascii_alphanumeric()) {
        return Err("worktree name must end with an ASCII letter or number".to_string());
    }

    if name.contains("..") || name.contains("@{") || name.ends_with(".lock") {
        return Err(format!("'{name}' is not a valid Git branch name"));
    }

    if !name
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.'))
    {
        return Err(
            "worktree name may only contain ASCII letters, numbers, '-', '_', and '.'".to_string(),
        );
    }

    Ok(())
}

pub fn derive_worktree_path(repo_root: &Path, worktree_name: &str) -> PathBuf {
    repo_root.join(WORKTREE_DIRECTORY_NAME).join(worktree_name)
}

pub fn load_config(repo_root: &Path) -> Result<Option<WorktreeConfig>, String> {
    let config_path = repo_root.join(CONFIG_FILE_NAME);
    let contents = match fs::read_to_string(&config_path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!("failed to read {}: {error}", config_path.display()));
        }
    };

    serde_json::from_str(&contents)
        .map(Some)
        .map_err(|error| format!("failed to parse {}: {error}", config_path.display()))
}

pub fn remove_current_worktree(cwd: &Path, force: bool) -> Result<(), String> {
    // The relative path up to the root avoids round-tripping the checkout's name through text.
    let worktree_location =
        git_output(cwd, &["rev-parse", "--is-inside-work-tree", "--show-cdup"])?;
    let worktree_path = match worktree_location.split_once('\n') {
        Some(("true", worktree_root_from_cwd)) => worktree_root_from_cwd,
        None if worktree_location == "true" => ".",
        _ => return Err("current directory is not inside a Git work tree".to_string()),
    };

    let mut remove_args = vec!["worktree", "remove"];
    if force {
        remove_args.push("--force");
    }
    remove_args.extend(["--", worktree_path]);

    // Git enforces linked-worktree and dirty-file checks for this directory removal.
    git_output(cwd, &remove_args).map(|_| ()).map_err(|error| {
        if force {
            error
        } else {
            format!(
                "{error}\nIf the worktree contains changes you want to discard, retry with --force."
            )
        }
    })
}

fn discover_git_context(cwd: &Path) -> Result<GitContext, String> {
    let repo_root = git_output(cwd, &["rev-parse", "--show-toplevel"])
        .map_err(|_| "current directory is not inside a Git work tree".to_string())?;

    let is_bare = git_output(cwd, &["rev-parse", "--is-bare-repository"])?;
    if is_bare == "true" {
        return Err("current directory is inside a bare Git repository".to_string());
    }

    let repo_root = PathBuf::from(repo_root);
    Ok(GitContext { repo_root })
}

fn ensure_head_exists(repo_root: &Path) -> Result<(), String> {
    git_status(repo_root, &["rev-parse", "--verify", "HEAD"])
        .map(|_| ())
        .map_err(|_| "repository has no commits yet; create an initial commit first".to_string())
}

fn ensure_base_exists(repo_root: &Path, base: &WorktreeBase) -> Result<(), String> {
    let commit = format!("{}^{{commit}}", base.reference());

    git_status(repo_root, &["rev-parse", "--verify", "--quiet", &commit]).and_then(|output| {
        output
            .status
            .success()
            .then_some(())
            .ok_or_else(|| format!("base branch '{base}' does not exist or has no commits"))
    })
}

fn ensure_branch_available(repo_root: &Path, branch_name: &str) -> Result<(), String> {
    if local_branch_exists(repo_root, branch_name)? {
        return Err(format!("branch '{branch_name}' already exists"));
    }

    Ok(())
}

fn local_branch_exists(repo_root: &Path, branch_name: &str) -> Result<bool, String> {
    let branch_ref = format!("refs/heads/{branch_name}");
    let output = Command::new("git")
        .args(["show-ref", "--verify", "--quiet"])
        .arg(&branch_ref)
        .current_dir(repo_root)
        .output()
        .map_err(|error| format!("failed to check branch '{branch_name}': {error}"))?;

    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!(
            "failed to check branch '{branch_name}': {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

fn ensure_target_path_available(worktree_path: &Path) -> Result<(), String> {
    if worktree_path.exists() {
        return Err(format!(
            "target path already exists: {}",
            worktree_path.display()
        ));
    }

    Ok(())
}

fn ensure_worktree_directory_is_ignored(repo_root: &Path) -> Result<(), String> {
    let exclude_path = git_path(repo_root, "info/exclude")?;
    let contents = match fs::read_to_string(&exclude_path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(format!(
                "failed to read Git exclude file {}: {error}",
                exclude_path.display()
            ));
        }
    };

    if contents
        .lines()
        .any(|line| line.trim() == WORKTREE_IGNORE_PATTERN)
    {
        return Ok(());
    }

    let separator = if contents.is_empty() || contents.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let updated_contents = format!("{contents}{separator}{WORKTREE_IGNORE_PATTERN}\n");

    fs::write(&exclude_path, updated_contents).map_err(|error| {
        format!(
            "failed to update Git exclude file {}: {error}",
            exclude_path.display()
        )
    })
}

fn create_worktree(
    calling_checkout: &Path,
    worktree_path: &Path,
    worktree_branch: &WorktreeBranch,
    setup_required: bool,
) -> Result<(), String> {
    let mut git_command = Command::new("git");
    git_command.args(["worktree", "add"]);
    if setup_required {
        git_command.args(["--lock", "--reason", SETUP_LOCK_REASON]);
    }
    match worktree_branch {
        WorktreeBranch::New { name, base } => {
            git_command
                .args(["-b", name])
                .arg(worktree_path)
                .arg(base.reference());
        }
        WorktreeBranch::Existing(name) => {
            git_command.arg(worktree_path).arg(name);
        }
    }
    let status = git_command
        .current_dir(calling_checkout)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|error| format!("failed to start git worktree add: {error}"))?;

    if status.success() {
        Ok(())
    } else {
        Err(format!("git worktree add failed with status {status}"))
    }
}

fn run_setup_commands(
    repo_root: &Path,
    worktree_path: &Path,
    setup_commands: &[String],
) -> Result<usize, String> {
    for setup_command in setup_commands {
        run_setup_command(repo_root, worktree_path, setup_command)?;
    }

    Ok(setup_commands.len())
}

fn run_setup_command(
    repo_root: &Path,
    worktree_path: &Path,
    setup_command: &str,
) -> Result<(), String> {
    let mut command = shell_command(setup_command);
    let status = command
        .current_dir(worktree_path)
        .env(SETUP_REPOSITORY_ROOT_ENV, repo_root)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|error| format!("failed to start setup command '{setup_command}': {error}"))?;

    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "setup command '{setup_command}' failed with status {status}"
        ))
    }
}

fn shell_command(setup_command: &str) -> Command {
    if cfg!(windows) {
        let mut command = Command::new("cmd");
        command.args(["/C", setup_command]);
        command
    } else {
        let mut command = Command::new("sh");
        command.args(["-c", setup_command]);
        command
    }
}

pub(crate) fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn git_output(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = git_status(cwd, args)?;

    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_string());
    }

    Err(format!(
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

fn git_path(repo_root: &Path, git_path: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(git_output(
        repo_root,
        &["rev-parse", "--git-path", git_path],
    )?);

    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(repo_root.join(path))
    }
}

fn git_status(cwd: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("failed to start git {}: {error}", args.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn resolve_worktree_name_trims_explicit_input() {
        assert_eq!(resolve_worktree_name("  feature-a  "), "feature-a");
    }

    #[test]
    fn random_name_has_path_safe_shape_without_fixed_agent_prefix() {
        let name = generate_random_name();

        assert_eq!(name.len(), 10);
        assert!(!name.starts_with("agent-"));
        assert!(
            name.chars()
                .all(|character| character.is_ascii_lowercase() || character.is_ascii_digit())
        );
    }

    #[test]
    fn validate_worktree_name_accepts_simple_slugs() {
        assert!(validate_worktree_name("feature-a_1").is_ok());
        assert!(validate_worktree_name("release.2026").is_ok());
    }

    #[test]
    fn validate_worktree_name_rejects_unsafe_names() {
        for name in [
            "",
            "-feature",
            "feature/",
            "feature..a",
            "feature.lock",
            "@",
        ] {
            assert!(validate_worktree_name(name).is_err(), "{name} should fail");
        }
    }

    #[test]
    fn derive_worktree_path_uses_hidden_worktree_directory() {
        let repo_root = Path::new("/tmp/example");

        assert_eq!(
            derive_worktree_path(repo_root, "feature-a"),
            PathBuf::from("/tmp/example/.worktrees/feature-a")
        );
    }

    #[test]
    fn load_config_returns_none_when_file_is_missing() {
        let temp_dir = tempdir().unwrap();

        assert_eq!(load_config(temp_dir.path()).unwrap(), None);
    }

    #[test]
    fn load_config_parses_setup_commands() {
        let temp_dir = tempdir().unwrap();
        fs::write(
            temp_dir.path().join(CONFIG_FILE_NAME),
            r#"{"setupCommands":["cargo fetch","cargo test"]}"#,
        )
        .unwrap();

        assert_eq!(
            load_config(temp_dir.path()).unwrap(),
            Some(WorktreeConfig {
                setup_commands: vec!["cargo fetch".to_string(), "cargo test".to_string()],
                background_setup_commands: Vec::new(),
            })
        );
    }

    #[test]
    fn load_config_parses_background_setup_commands_without_foreground_commands() {
        let temp_dir = tempdir().unwrap();
        fs::write(
            temp_dir.path().join(CONFIG_FILE_NAME),
            r#"{"backgroundSetupCommands":["npm install"]}"#,
        )
        .unwrap();

        assert_eq!(
            load_config(temp_dir.path()).unwrap(),
            Some(WorktreeConfig {
                setup_commands: Vec::new(),
                background_setup_commands: vec!["npm install".to_string()],
            })
        );
    }

    #[test]
    fn load_config_fails_for_invalid_json() {
        let temp_dir = tempdir().unwrap();
        fs::write(temp_dir.path().join(CONFIG_FILE_NAME), "{").unwrap();

        assert!(
            load_config(temp_dir.path())
                .unwrap_err()
                .contains("failed to parse")
        );
    }
}
