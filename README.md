# worktree-manager

`worktree-manager` is a small CLI for creating, finding and removing Git
worktrees for AI agent work. Run it from inside a Git work tree, choose a base
branch, and it creates a sibling worktree with a random matching branch before
running optional setup commands. Pass `--name` when you want to choose that
name yourself, or `--branch` to create (or reuse) a worktree for a specific
branch without any prompt.

It also finds existing worktrees by path, branch or GitHub PR (`pick`, behind
the `cwt` shell function), and exposes the same live PR lookup as a generic fzf
picker other tools can drive (`picker run`).

## Installation

Install the `worktree-manager` command from this repository:

```sh
cargo install --path .
```

Cargo installs the compiled binary to `~/.cargo/bin/worktree-manager`. Ensure
that directory and an `fzf` installation are on your `PATH`, then run
`worktree-manager` from any Git work tree. PR lookups also need an
authenticated GitHub CLI (`gh`).

## Shell Integration

A standalone CLI cannot change its parent shell's current directory. To enter
each newly created worktree automatically, add this to your zsh or bash startup
file:

```sh
eval "$(command worktree-manager shell-init)"
```

After opening a new shell, `wt` creates the worktree and changes into it when
the command succeeds. The wrapper invokes `command worktree-manager`, so the
underlying binary remains unambiguous and can be run directly without the
directory change.

`dwt` removes the linked worktree the shell is in and exits the shell after
successful removal. It keeps the branch. Git refuses to remove a worktree with
uncommitted changes or untracked files unless you pass `dwt --force` (`dwt --f`
also works). Run `worktree-manager remove-current` to remove the worktree while
keeping the shell open.

`cwt [QUERY]` changes into an existing worktree chosen with
`worktree-manager pick`; see [Finding Worktrees](#finding-worktrees). It does
nothing when the picker is cancelled.

## Usage

```sh
worktree-manager
```

The CLI first opens `fzf` with every local branch, ordered by the most recent
tip-commit activity:

```text
╭──────────────────────────────╮
│ Base branch:                 │
│ > recent-local-branch        │
│   another-local-branch       │
│   main                       │
╰──────────────────────────────╯
```

Type to filter the branches, move through matches with the arrow keys or
`Ctrl+N`/`Ctrl+P`, and press Enter to confirm the highlighted branch. Press
Escape or `Ctrl+C` to cancel without creating a worktree. The branch checked
out in the work tree where the command is running is highlighted by default
while the list remains ordered by recent activity. Once you start or change a
search, the highlighted cursor moves to the top match.

The branch list uses the repository's existing local refs and does not include
or fetch remote branches. When stdin is not a terminal, the CLI skips the
selector and uses `origin/main`.

The CLI then generates a random 10-character slug for the worktree name; it
does not prompt for one. Generated names do not use a fixed prefix.

To explicitly choose a name, pass `--name` (or `-n`) when invoking the command:

```sh
worktree-manager --name fix-login
```

This creates:

```text
.worktrees/fix-login
```

Worktrees are created inside the repository's `.worktrees/` directory. The CLI
adds `/.worktrees/` to the repository's local `.git/info/exclude`, so generated
worktrees do not appear as untracked files without changing the repository's
tracked `.gitignore`.

### Non-interactive creation for agents

Pass `--branch` (or `-b`) to work on a named branch without the base-branch
selector. The branch name may contain slashes and is independent of the folder
name, which stays a random slug unless `--name` is also given:

```sh
worktree-manager --branch eq/feat/new-picker --base origin/main
```

- If a worktree (linked or the primary checkout) already has the branch checked
  out and is available, the CLI prints `path: <that worktree>` and reuses it.
  A missing checkout or incomplete setup produces an error with recovery steps.
- If the branch exists locally, the new worktree checks it out; `--base` is
  ignored.
- Otherwise the branch is created from `--base`, which defaults to
  `origin/main` and accepts a Git revision such as `HEAD` from the calling
  checkout.

`--base` without `--branch` also skips the selector and creates a branch named
after the worktree from that revision. New worktrees and their setup config are
located relative to the primary checkout. Repositories cloned as bare have no
primary checkout, so creation from a linked checkout uses that checkout instead.
Every successful run prints a `path: <worktree>` line, and `wt` changes into it.

## Finding Worktrees

```sh
worktree-manager pick [QUERY]
```

`pick` prints the path of an existing worktree in the current repository:

1. An exact worktree path (absolute, relative or `~`-prefixed) or branch name
   (`feature` or `refs/heads/feature`) matches directly.
2. A PR number (`42`, `#42`) or GitHub PR URL is resolved to its head branch
   with `gh`, always fetching the PR's latest head. If no local worktree has that
   branch checked out, `pick` fails with `no local worktree for PR … (branch …)`.
   URLs must belong to the current repository's `origin`.
3. Anything else opens `fzf` over the repository's worktrees with the query
   pre-filled. Typing filters paths and branches as usual. Pasting a PR number
   or URL switches the list to that PR's worktree (tagged `PR #N`), and clearing
   the query restores ordinary filtering.

`pick` never creates worktrees. It prints nothing and exits successfully when
the picker is cancelled.

### PR cache

Interactive PR searches share a five-minute cache of PR → head branch lookups
at `${XDG_CACHE_HOME:-~/.cache}/agent-notify/prs/<sha256 of the canonical PR
URL>.json`. Other navigation tools read and write the same entries. Failed
lookups are not cached, and explicit `pick` arguments bypass the cache.

## Shared Live-Lookup Picker

`worktree-manager picker run` gives any tool the same live PR lookup over its
own rows. For example, tmux navigation uses it to pick windows.

```sh
worktree-manager picker run --data <dir>/rows.json [--query QUERY] -- fzf [FZF ARGS...]
```

The caller writes three files into a private directory:

- `rows.json` (any name, passed as `--data`): a JSON object from row id to
  `{"exact_queries"?: [string], "associations": [{"repository", "branch",
  "url"?, "source"?}]}`. Other keys are ignored. `repository` is a
  `github.com/owner/repo` identity. `source` `claim` or `link` marks a recorded
  association, which wins over rows that only share a branch name.
- `candidates.txt`: one line per row, `<id>\t<display columns>`. This is what
  fzf shows.
- `options.json` (optional): `{"pr_numbers"?: bool, "repository_url"?: string,
  "filter_arguments"?: [string], "missing_destination"?: string}`.
  `pr_numbers` treats `42`/`#42` as PRs of `repository_url`.
  `filter_arguments` replaces the default
  `--ansi --delimiter=\t --with-nth=2.. --tiebreak=index` used to rank text
  queries. `missing_destination` is the message for a PR whose branch has no
  row, with `{branch}` substituted.

`picker run` resets its own state (below), then runs the given fzf command with
`candidates.txt` on stdin, `FZF_DEFAULT_OPTS` cleared, `--query`, a POSIX
`--with-shell`, and `start`/`change`/`load`/`enter` bindings. fzf's stdout and
exit status pass straight through, so callers can use `--print-query`,
`--expect` and `--preview` as usual.

In reload mode (a PR URL, a PR number when enabled, or a recorded branch), the
bindings call `worktree-manager picker query`, which prints matching rows or a
single `!\t<status>` row. Enter calls `worktree-manager picker accept`, which
refuses rows that do not belong to the current query's finished results.

`picker run` owns these files in the same directory, which callers may read:

- `status.txt`: the latest status message, for previewing `!` rows.
- `query-<sha256 hex of the raw query>.json`: the JSON list of row ids that
  query matched, for example to act on the selection after fzf exits.

It also uses an `external-query` marker file. Every `picker run` deletes the
marker and earlier `query-*.json` files, so a rewritten snapshot never accepts
a selection validated against the previous one.

## Setup Config

Place `agent-worktree.config.json` at the repository root:

```json
{
  "setupCommands": [
    "cp \"$WORKTREE_MANAGER_REPO_ROOT/.env\" ./.env"
  ],
  "backgroundSetupCommands": ["cargo fetch"]
}
```

`setupCommands` run sequentially in the new worktree through the platform shell.
Command output streams directly to the terminal. If a command fails, the CLI
returns a nonzero exit code and leaves the worktree in place for inspection.
Git keeps the worktree locked during setup and after a foreground failure, so
`--branch` can report incomplete setup on a retry. After a failure, finish setup
manually and run `git worktree unlock <path>` to allow reuse. To start over,
unlock the worktree, then remove it with Git before rerunning the command.

`backgroundSetupCommands` also run sequentially, but in a detached worker after
all foreground setup commands succeed. This is useful for slow dependency
operations such as `cargo fetch`, `npm install`, or `pnpm install`. The CLI
unlocks the worktree and returns as soon as the worker starts, allowing the `wt`
shell integration to enter the new worktree while dependencies install.

Background command output is written to a log under the repository's Git
metadata instead of being mixed into the terminal. The CLI prints the log and
status paths when it starts the worker. The status file contains `pending`,
`running`, `succeeded`, or `failed`; on failure, it also includes the error.
Because failures can happen after the CLI returns, they do not change the
worktree creation command's exit code.

Each setup command receives `WORKTREE_MANAGER_REPO_ROOT`, the absolute path of
the primary repository checkout from which the worktree was created. Use it to
copy untracked local files without hardcoding a checkout path:

```json
{
  "setupCommands": [
    "cp \"$WORKTREE_MANAGER_REPO_ROOT/.env\" ./.env"
  ]
}
```

The config file is optional. If it is missing, the CLI prints a warning and skips
setup commands. If it exists but cannot be parsed, the CLI fails before creating
the worktree.

## Failure Behavior

The CLI fails before creating a worktree when:

- the current directory is not inside a Git work tree
- the repository has no commits
- `fzf` is unavailable for interactive branch selection
- the repository has no local branches to select
- the selected base branch does not exist or has no commits
- `--branch` is not a valid branch name
- the requested branch already exists (without `--branch`)
- the target sibling path already exists
- `agent-worktree.config.json` exists but is invalid

Worktrees are created with:

```sh
git worktree add -b <branch> .worktrees/<worktree-name> <base-ref>
# or, for an existing local branch passed to --branch:
git worktree add .worktrees/<worktree-name> <branch>
```
