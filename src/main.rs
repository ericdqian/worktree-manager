use clap::Parser;
use std::{
    env, fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
};
use worktree_manager::{
    BACKGROUND_SETUP_WORKER_COMMAND, CONFIG_FILE_NAME, WorktreeBase, WorktreeOutcome,
    create_and_setup_worktree_from_base, create_and_setup_worktree_on_branch,
    current_worktree_base, find_branch_worktree, generate_random_name, list_worktree_bases,
    navigation::pick_worktree,
    picker::{
        accept_action, format_query_output, record_query_resolution, resolve_query, run_picker,
    },
    plan_worktree_branch, remove_current_worktree, resolve_worktree_name,
    run_background_setup_worker, start_background_setup,
};

const SHELL_INIT: &str = r#"wt() {
  local wt_path_file worktree_path wt_result
  wt_path_file="$(mktemp)" || return
  command worktree-manager --created-path-file "$wt_path_file" "$@"
  wt_result=$?
  if [ "$wt_result" -eq 0 ]; then
    worktree_path="$(cat "$wt_path_file")"
    wt_result=$?
    rm -f "$wt_path_file"
    [ "$wt_result" -eq 0 ] || return "$wt_result"
    cd -- "$worktree_path"
  else
    rm -f "$wt_path_file"
    return "$wt_result"
  fi
}

dwt() {
  local argument
  for argument in "$@"; do
    case "$argument" in
      -h|--help)
        command worktree-manager remove-current "$@"
        return $?
        ;;
    esac
  done

  command worktree-manager remove-current "$@" || return
  # Close the shell only after the worktree has been removed.
  exit 0
}

cwt() {
  local worktree_path
  worktree_path="$(command worktree-manager pick -- "$@")" || return
  [ -n "$worktree_path" ] || return 0
  cd -- "$worktree_path"
}"#;

#[derive(Parser)]
#[command(
    author,
    version,
    about = "Create and set up Git worktrees for AI agent work"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<CliCommand>,

    /// Name the new worktree's folder instead of generating one. Without --branch, the new
    /// branch gets the same name.
    #[arg(short, long, value_name = "NAME")]
    name: Option<String>,

    /// Check out this branch (slashes allowed) without prompting: reuse a worktree that already
    /// has it checked out, check out an existing local branch, or create it from --base.
    #[arg(short, long, value_name = "BRANCH")]
    branch: Option<String>,

    /// Start a new branch from this revision instead of prompting (default with --branch: origin/main).
    #[arg(long, value_name = "REF")]
    base: Option<String>,

    #[arg(long, hide = true, value_name = "PATH")]
    created_path_file: Option<std::path::PathBuf>,
}

#[derive(clap::Subcommand)]
enum CliCommand {
    /// Remove the current linked worktree and keep its branch.
    RemoveCurrent {
        /// Remove the worktree even if it has uncommitted changes.
        #[arg(long, alias = "f")]
        force: bool,
    },

    /// Print the zsh/bash integration script.
    ShellInit,

    /// Print the path of an existing worktree chosen by path, branch, PR or picker.
    ///
    /// Exact paths and branch names match directly. A PR number, #number or URL resolves to its
    /// head branch through `gh`. Anything else opens an fzf picker over the repository's
    /// worktrees, where pasted PRs are resolved live. Prints nothing when cancelled.
    Pick {
        #[arg(allow_hyphen_values = true)]
        query: Option<String>,
    },

    /// Live-lookup fzf picker over caller-provided rows (used by tmux navigation).
    #[command(subcommand)]
    Picker(PickerCommand),

    #[command(name = BACKGROUND_SETUP_WORKER_COMMAND, hide = true)]
    RunBackgroundSetup {
        #[arg(long)]
        repository_root: PathBuf,

        #[arg(long)]
        worktree_path: PathBuf,

        #[arg(long)]
        status_path: PathBuf,

        #[arg(long = "setup-command", required = true)]
        setup_commands: Vec<String>,
    },
}

#[derive(clap::Subcommand)]
enum PickerCommand {
    /// Run fzf over the snapshot next to --data; fzf's stdout and exit status pass through.
    Run {
        /// Rows JSON file; candidates.txt and options.json sit in the same directory.
        #[arg(long, value_name = "ROWS_JSON")]
        data: PathBuf,

        #[arg(long, default_value = "", allow_hyphen_values = true)]
        query: String,

        /// The fzf command line, for example `fzf --prompt='> '`.
        #[arg(last = true, required = true)]
        fzf_command: Vec<String>,
    },

    /// Print the rows matching a reload-mode query (called by fzf bindings).
    Query {
        #[arg(long, value_name = "ROWS_JSON")]
        data: PathBuf,

        #[arg(default_value = "", allow_hyphen_values = true)]
        query: String,
    },

    /// Print fzf's Enter action for the selected row (called by fzf bindings).
    Accept {
        #[arg(long, value_name = "ROWS_JSON")]
        data: PathBuf,

        #[arg(long, default_value = "", allow_hyphen_values = true)]
        selected: String,

        #[arg(default_value = "", allow_hyphen_values = true)]
        query: String,
    },
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode, String> {
    match cli.command {
        Some(CliCommand::RemoveCurrent { force }) => {
            let cwd =
                env::current_dir().map_err(|error| format!("failed to determine cwd: {error}"))?;
            remove_current_worktree(&cwd, force)?;
            return Ok(ExitCode::SUCCESS);
        }
        Some(CliCommand::ShellInit) => {
            println!("{SHELL_INIT}");
            return Ok(ExitCode::SUCCESS);
        }
        Some(CliCommand::Pick { query }) => {
            let cwd =
                env::current_dir().map_err(|error| format!("failed to determine cwd: {error}"))?;
            if let Some(worktree_path) = pick_worktree(&cwd, query.as_deref().unwrap_or_default())?
            {
                println!("{worktree_path}");
            }
            return Ok(ExitCode::SUCCESS);
        }
        Some(CliCommand::Picker(picker_command)) => return run_picker_command(picker_command),
        Some(CliCommand::RunBackgroundSetup {
            repository_root,
            worktree_path,
            status_path,
            setup_commands,
        }) => {
            run_background_setup_worker(
                &repository_root,
                &worktree_path,
                &status_path,
                &setup_commands,
            )?;
            return Ok(ExitCode::SUCCESS);
        }
        None => {}
    }

    let cwd = env::current_dir().map_err(|error| format!("failed to determine cwd: {error}"))?;
    let worktree_name = cli
        .name
        .as_deref()
        .map(resolve_worktree_name)
        .unwrap_or_else(generate_random_name);
    let requested_base = cli.base.map(WorktreeBase::Revision);
    let outcome = match cli.branch {
        Some(branch_name) => {
            if let Some(existing_worktree_path) = find_branch_worktree(&cwd, &branch_name)? {
                if let Some(created_path_file) = &cli.created_path_file {
                    write_created_path(created_path_file, &existing_worktree_path)?;
                }
                println!("using existing worktree for branch '{branch_name}'");
                println!("path: {}", existing_worktree_path.display());
                return Ok(ExitCode::SUCCESS);
            }

            let worktree_branch = plan_worktree_branch(
                &cwd,
                &branch_name,
                requested_base.unwrap_or(WorktreeBase::OriginMain),
            )?;
            create_and_setup_worktree_on_branch(&cwd, &worktree_name, &worktree_branch)?
        }
        None => {
            let selected_base = match requested_base {
                Some(requested_base) => requested_base,
                None => match prompt_worktree_base(&cwd)? {
                    Some(selected_base) => selected_base,
                    None => return Ok(ExitCode::SUCCESS),
                },
            };
            create_and_setup_worktree_from_base(&cwd, &worktree_name, &selected_base)?
        }
    };
    start_background_setup_and_report(&outcome, cli.created_path_file.as_deref())?;

    Ok(ExitCode::SUCCESS)
}

fn start_background_setup_and_report(
    outcome: &WorktreeOutcome,
    created_path_file: Option<&Path>,
) -> Result<(), String> {
    let background_setup = outcome
        .background_setup
        .as_ref()
        .map(|setup| {
            let worker_executable = env::current_exe()
                .map_err(|error| format!("failed to locate current executable: {error}"))?;
            let worker_pid = start_background_setup(&worker_executable, setup)?;

            Ok::<_, String>((setup, worker_pid))
        })
        .transpose()?;

    if outcome.config_missing {
        eprintln!("warning: {CONFIG_FILE_NAME} not found; skipping setup commands");
    }

    if let Some(created_path_file) = created_path_file {
        write_created_path(created_path_file, &outcome.path)?;
    }

    println!("created worktree '{}'", outcome.name);
    println!("branch: {}", outcome.branch);
    println!("path: {}", outcome.path.display());

    if outcome.setup_commands_run > 0 {
        println!("ran {} setup command(s)", outcome.setup_commands_run);
    }

    if let Some((setup, worker_pid)) = background_setup {
        println!(
            "started {} background setup command(s) (pid {worker_pid})",
            setup.commands.len()
        );
        println!("setup status: {}", setup.status_path.display());
        println!("setup log: {}", setup.log_path.display());
    }

    Ok(())
}

fn run_picker_command(picker_command: PickerCommand) -> Result<ExitCode, String> {
    match picker_command {
        PickerCommand::Run {
            data,
            query,
            fzf_command,
        } => {
            let fzf_result = run_picker(&data, &query, &fzf_command, Stdio::inherit())?;
            // Callers read fzf's own exit status, such as 1 for --expect keys with no match.
            Ok(ExitCode::from(
                fzf_result
                    .status
                    .code()
                    .and_then(|exit_code| u8::try_from(exit_code).ok())
                    .unwrap_or(2),
            ))
        }
        PickerCommand::Query { data, query } => {
            let query_resolution = resolve_query(&data, &query)?;
            record_query_resolution(&data, &query, &query_resolution)?;
            println!("{}", format_query_output(&query_resolution));
            Ok(ExitCode::SUCCESS)
        }
        PickerCommand::Accept {
            data,
            selected,
            query,
        } => {
            println!("{}", accept_action(&data, &query, &selected)?);
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn prompt_worktree_base(cwd: &Path) -> Result<Option<WorktreeBase>, String> {
    if !io::stdin().is_terminal() {
        return Ok(Some(WorktreeBase::OriginMain));
    }

    let bases = list_worktree_bases(cwd)?;
    let current_base = current_worktree_base(cwd)?;
    select_worktree_base_with_fzf(&bases, current_base.as_ref())
}

fn select_worktree_base_with_fzf(
    bases: &[WorktreeBase],
    default_base: Option<&WorktreeBase>,
) -> Result<Option<WorktreeBase>, String> {
    let mut fzf_command = Command::new("fzf");
    run_fzf_base_selector(bases, default_base, &mut fzf_command)
}

fn run_fzf_base_selector(
    bases: &[WorktreeBase],
    default_base: Option<&WorktreeBase>,
    fzf_command: &mut Command,
) -> Result<Option<WorktreeBase>, String> {
    if bases.is_empty() {
        return Err(
            "cannot select a base branch because the repository has no local branches".to_string(),
        );
    }

    fzf_command.args([
        "--height=40%",
        "--layout=reverse",
        "--border",
        "--no-multi",
        "--prompt=Base branch: ",
        "--bind=change:first",
    ]);

    if let Some(position) =
        default_base.and_then(|default_base| bases.iter().position(|base| base == default_base))
    {
        fzf_command.arg(format!("--bind=load:pos({})", position + 1));
    }

    let mut fzf = fzf_command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                "fzf is required for interactive branch selection; install fzf and try again"
                    .to_string()
            } else {
                format!("failed to start fzf for base branch selection: {error}")
            }
        })?;

    let write_result: Result<(), String> = (|| {
        let mut fzf_input = fzf
            .stdin
            .take()
            .ok_or_else(|| "failed to open fzf input".to_string())?;

        for base in bases {
            writeln!(fzf_input, "{base}")
                .map_err(|error| format!("failed to send branches to fzf: {error}"))?;
        }

        Ok(())
    })();

    let output = fzf
        .wait_with_output()
        .map_err(|error| format!("failed to wait for fzf base branch selection: {error}"))?;

    if output.status.code() == Some(130) {
        return Ok(None);
    }

    if !output.status.success() {
        return Err(format!(
            "fzf base branch selection failed with status {}",
            output.status
        ));
    }

    write_result?;

    let selected_branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    bases
        .iter()
        .find(|base| base.to_string() == selected_branch)
        .cloned()
        .map(Some)
        .ok_or_else(|| format!("fzf returned unknown base branch '{selected_branch}'"))
}

fn write_created_path(created_path_file: &Path, worktree_path: &Path) -> Result<(), String> {
    fs::write(
        created_path_file,
        worktree_path.as_os_str().as_encoded_bytes(),
    )
    .map_err(|error| {
        format!(
            "failed to write created worktree path to {}: {error}",
            created_path_file.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fzf_selects_a_local_branch() {
        let bases = vec![
            WorktreeBase::LocalBranch("main".to_string()),
            WorktreeBase::LocalBranch("feature-a".to_string()),
        ];
        let mut command = shell_test_command("sed -n '2p'");

        assert_eq!(
            run_fzf_base_selector(&bases, None, &mut command).unwrap(),
            Some(WorktreeBase::LocalBranch("feature-a".to_string()))
        );
    }

    #[test]
    fn fzf_defaults_to_the_current_local_branch() {
        let bases = vec![
            WorktreeBase::LocalBranch("newest".to_string()),
            WorktreeBase::LocalBranch("current".to_string()),
            WorktreeBase::LocalBranch("oldest".to_string()),
        ];
        let mut command = shell_test_command(
            r#"for argument do
                if [ "$argument" = "--bind=load:pos(2)" ]; then
                    sed -n '2p'
                    exit
                fi
            done
            exit 1"#,
        );

        assert_eq!(
            run_fzf_base_selector(&bases, Some(&bases[1]), &mut command).unwrap(),
            Some(WorktreeBase::LocalBranch("current".to_string()))
        );
    }

    #[test]
    fn fzf_moves_to_the_first_match_when_the_query_changes() {
        let bases = vec![
            WorktreeBase::LocalBranch("newest".to_string()),
            WorktreeBase::LocalBranch("current".to_string()),
        ];
        let mut command = shell_test_command(
            r#"for argument do
                if [ "$argument" = "--bind=change:first" ]; then
                    sed -n '1p'
                    exit
                fi
            done
            exit 1"#,
        );

        assert_eq!(
            run_fzf_base_selector(&bases, Some(&bases[1]), &mut command).unwrap(),
            Some(WorktreeBase::LocalBranch("newest".to_string()))
        );
    }

    #[test]
    fn cancelling_fzf_cancels_branch_selection() {
        let bases = vec![WorktreeBase::LocalBranch("main".to_string())];
        let mut command = shell_test_command("exit 130");

        assert_eq!(
            run_fzf_base_selector(&bases, None, &mut command).unwrap(),
            None
        );
    }

    #[test]
    fn fzf_cannot_select_an_unknown_branch() {
        let bases = vec![WorktreeBase::LocalBranch("main".to_string())];
        let mut command = shell_test_command("printf 'missing\\n'");

        assert_eq!(
            run_fzf_base_selector(&bases, None, &mut command).unwrap_err(),
            "fzf returned unknown base branch 'missing'"
        );
    }

    #[test]
    fn missing_fzf_reports_how_to_resolve_the_dependency() {
        let bases = vec![WorktreeBase::LocalBranch("main".to_string())];
        let mut command = Command::new("/path/that/does/not/exist/fzf");

        assert_eq!(
            run_fzf_base_selector(&bases, None, &mut command).unwrap_err(),
            "fzf is required for interactive branch selection; install fzf and try again"
        );
    }

    fn shell_test_command(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script, "fzf"]);
        command
    }
}
