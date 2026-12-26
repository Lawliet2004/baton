# Baton

[![CI](https://github.com/Lawliet2004/baton/actions/workflows/ci.yml/badge.svg)](https://github.com/Lawliet2004/baton/actions/workflows/ci.yml)

Baton keeps a short, accurate picture of a Git repository's state, so that you
can move between coding agents without explaining everything again. It answers
three questions: what changed, what is broken, and what was decided and why.

## Use it when

- You switch agents in the middle of a task.
- You start a new session with an empty context window.
- An agent says "done, tests pass" and you want that checked.
- You come back to a project after days or weeks.
- An agent wants to undo an earlier decision and should see the reason first.
- A test that used to pass now fails, and you want to know what changed since.
- Two agents have the same repo open.

## Do not use it for

- One-file scripts, or a task you finish in one session. It is not worth the overhead.
- Folders that are not Git repositories.
- Judging code quality or proving correctness. Passing checks only mean that
  those checks passed.
- Replacing Git history, CI, an issue tracker or full documentation.
- Storing chat transcripts.
- Syncing state between machines or teammates.

## Quick start

Download Baton for x86-64 Linux or Windows from the
[releases page](https://github.com/Lawliet2004/baton/releases), unpack it and
put `baton` in a folder on your PATH. It needs Git. To check a download, compare
it with `SHA256SUMS`, or confirm that this repo built it. That needs a recent
GitHub CLI; version 2.46 is too old:

```
gh attestation verify <file> --repo Lawliet2004/baton
```

Or build it yourself, with Rust 1.91 or later and a C compiler:

```
cargo install --locked --git https://github.com/Lawliet2004/baton
```

Then, in your project:

```
cd your-repo
baton init      # propose baton.toml, and write it only if you say yes
baton trust     # review the check commands and approve them
baton verify    # run them and record the results
baton status
```

```
GOAL      Offline voice ledger
BRANCH    main @ 4772463, 1 file uncommitted
CHECKS    test  FAILED (observed, current code): handles_decimal | last passed at 4772463; changed since: src/lib.rs
          lint  passed (observed, STALE: 1 file changed since)
CHANGED   src/lib.rs +1 -1
BLOCKERS  #2 Decimal amounts parsed as integers (claimed)
DECIDED   #1 SQLite over Postgres: must work offline (claimed)
NEXT      #3 Fix decimal parsing, then add undo (claimed)
HANDOFF   #4 Parser broken by the i64 change (claimed)
```

`observed` means that Baton measured it. `claimed` means that an agent or a
person said so, and nobody checked.

| Command | What it does |
|---|---|
| `baton init` | Proposes `baton.toml` and a `.gitignore` line, and asks before writing each |
| `baton trust` | Shows the exact check commands and asks you to approve them |
| `baton status` | Shows the summary above |
| `baton verify [names]` | Runs checks and records the results. Fails unless all of them pass |
| `baton record <kind> <text>` | Saves a `decision`, `blocker`, `next_step` or `handoff` |
| `baton recall [words]` | Searches saved records |
| `baton serve [--repo <folder>]` | Runs the MCP server for an agent |
| `baton doctor` | Checks Git, configuration, trust, the database and the commands |

## Connect your agents

Agents get five tools: `baton_status`, `baton_changes`, `baton_verify`,
`baton_record` and `baton_recall`.

**An MCP server cannot force an agent to call it.** Paste
[docs/agents-block.md](docs/agents-block.md) into your `AGENTS.md` or
`CLAUDE.md` to make it likely.

The server must know which repo to serve. It uses `--repo`, or else
`CLAUDE_PROJECT_DIR`, or else the folder it was started in. Only Claude Code
documents a way to find the project (that variable). If another agent reports
that Baton is not inside a Git repository, or shows the wrong repo, add
`"--repo", "/absolute/path"` to the arguments.

**Claude Code** (accepted by version 2.1.358)

```
claude mcp add --scope user baton -- baton serve
```

**Codex** (accepted by version 0.180.0), in `~/.codex/config.toml`:

```toml
[mcp_servers.baton]
command = "baton"
args = ["serve"]
tool_timeout_sec = 900
```

Keep the timeout longer than your slowest checks together. Codex stops waiting
after 60 seconds by default.

**Antigravity** (accepted by version 1.6.3), in `~/.gemini/config/mcp_config.json`,
or `.agents/mcp_config.json` in one repo:

```json
{
  "mcpServers": {
    "baton": { "command": "baton", "args": ["serve"], "timeoutSeconds": 900 }
  }
}
```

**Cline**, in `~/.cline/data/settings/cline_mcp_settings.json`, or in the
extension under MCP Servers > Configure > Configure MCP Servers:

```json
{
  "mcpServers": {
    "baton": { "command": "baton", "args": ["serve", "--repo", "/absolute/path/to/repo"] }
  }
}
```

This follows Cline's documentation, but was not tried in Cline. Its
documentation mentions a request timeout without naming the setting, so raise
it in Cline's own interface if long checks are cut off.

## Checks

- `passed`, `failed`, `timed_out` and `could_not_run` mean what they say.
- `inconclusive` means that the code changed during the run, or that the
  command succeeded but clearly ran zero tests. A check that writes files which
  Git does not ignore is always inconclusive; ignore those files.
- After an edit, a result is shown as `STALE`. After a commit that changes no
  files, it is shown as `same files, new commit`.
- One verification runs at a time per repo. A timeout or Ctrl-C stops the
  command and its child processes. A process that fully detached itself first
  (a daemon) can survive on Linux.

## Security

- **Trust covers the commands, not the code they run.** `cargo test` runs
  whatever the repo's tests contain. Only trust a repo whose code you would run.
- Agents choose checks by name. No tool accepts a command, and commands do not
  go through a shell. The exception is Windows, where `npm`, `pnpm`, `yarn` and
  `flutter` are `.cmd` or `.bat` scripts that Windows itself runs with `cmd.exe`.
  Rust's standard library escapes their arguments and refuses unsafe ones.
- Approval is stored outside the repo, in `~/.local/share/baton/trust.json`
  (`%LOCALAPPDATA%\baton` on Windows), for one repo path and one exact set of
  checks. Any change to them needs a new approval.
- `baton trust` only works in an interactive terminal and is not available over
  MCP. That stops accidents, but an agent with full access to your shell could
  still get around it.
- Redaction is best effort. Diffs leave out files such as `.env` and keys, and
  common token formats are removed from diffs, check output and records. An
  unusual secret can still get through.
- Baton refuses to use a `.baton/` folder that is committed to a repo, because
  its results could be invented.

Baton makes no network calls, though your checks may. It never edits source
files, commits, stages, stashes or changes branches.

## How changes are detected

Baton hashes the HEAD commit, the staged state, and the content of every
modified or untracked file that Git does not ignore. `.baton/` is excluded.
Known limits:

- Files marked `skip-worktree` or `assume-unchanged` are hidden by Git, so
  edits to them are not seen.
- A separate Git repo nested inside yours (not a submodule) is not inspected.
  `status` warns about it.
- An edit that is undone before a check ends is only noticed by the MCP
  server's file watcher, which adds a note to the result.
- Ignored files, installed tools and environment variables can affect a test
  result, but they are not part of the hash.
- Large untracked files are read in full each time. Ignore them if `status` is slow.

Baton runs the `git` program rather than using a library. That gives exactly
the same answers as your own Git for ignore rules, line endings, submodules,
worktrees and new repository formats, and it adds no native dependency. The
cost is a few short processes per call and needing Git installed. It has been
tested with Git 2.53 only.

## Platforms

Tested on Linux and Windows on every change. macOS is not tested; there, only
the process group of a timed-out check is stopped.

On Windows, a check ends when every process it started has ended. If a tool
leaves a background process running, the check may reach its timeout.

## License

Licensed under either [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at
your option.
