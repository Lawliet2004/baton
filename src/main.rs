#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, ensure};
use baton::config::Config;
use baton::store::Kind;
use baton::summary::CheckStatus;
use baton::trust::TrustStore;
use baton::{doctor, git::Repo, init, memory, server, status, trust, verify};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "baton",
    version,
    about = "Shared, verified project state for coding agents"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Propose a baton.toml for this repo and write it once you confirm
    Init,
    /// Review the check commands and allow Baton to run them
    Trust,
    /// Show the goal, branch, checks, changes, blockers and next step
    Status,
    /// Run checks and record the results; all of them if no name is given
    Verify { names: Vec<String> },
    /// Save a decision, blocker, next_step or handoff
    Record {
        #[arg(value_parser = parse_kind)]
        kind: Kind,
        text: String,
        /// Why; required for a decision
        #[arg(long)]
        reason: Option<String>,
        /// A related file; repeat for more
        #[arg(long = "file")]
        files: Vec<String>,
        /// ID of the record that this one replaces
        #[arg(long)]
        supersedes: Option<i64>,
        /// ID of the blocker or next step that is now done
        #[arg(long)]
        resolves: Option<i64>,
    },
    /// Search saved records; without words, list them all
    Recall {
        query: Vec<String>,
        #[arg(long, value_parser = parse_kind)]
        kind: Option<Kind>,
    },
    /// Run the MCP server on stdin and stdout, for coding agents
    Serve {
        /// The repo to serve. Default: CLAUDE_PROJECT_DIR if set, or else the
        /// current folder
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Check Git, the configuration, trust, the database and the commands
    Doctor,
}

fn parse_kind(text: &str) -> Result<Kind, String> {
    Kind::parse(text).map_err(|error| error.to_string())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli.command) {
        Ok(code) => code,
        Err(error) => {
            // Nothing useful is left to do if stderr itself is gone.
            let _ = writeln!(io::stderr(), "error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command) -> Result<ExitCode> {
    let cwd = std::env::current_dir().context("cannot read the current directory")?;
    let store = TrustStore::default_location()?;
    if let Command::Serve { repo } = command {
        let folder = repo
            .or_else(|| std::env::var_os("CLAUDE_PROJECT_DIR").map(PathBuf::from))
            .unwrap_or(cwd);
        let repo = Repo::discover(&folder)
            .context("cannot serve; set the project folder with `baton serve --repo <folder>`")?;
        server::serve(repo, store)?;
        return Ok(ExitCode::SUCCESS);
    }
    let repo = Repo::discover(&cwd)?;
    match command {
        Command::Init => init::run(&repo, &mut io::stdin().lock(), &mut io::stdout().lock())?,
        Command::Trust => {
            // An agent that runs shell commands should not approve its own checks.
            ensure!(
                io::stdin().is_terminal() && io::stdout().is_terminal(),
                "`baton trust` must be run by a person in an interactive terminal"
            );
            let config = Config::load(repo.root())?
                .context("there is no baton.toml; run `baton init` first")?;
            let (mut input, mut out) = (io::stdin().lock(), io::stdout().lock());
            trust::review(&repo, &config, &store, &mut input, &mut out)?;
        }
        Command::Status => print(&status::collect(&repo, &store)?.render())?,
        Command::Verify { names } => {
            let cancel = Arc::new(AtomicBool::new(false));
            let signal = Arc::clone(&cancel);
            ctrlc::set_handler(move || signal.store(true, Ordering::Relaxed))
                .context("cannot handle Ctrl-C")?;
            let options = verify::Options {
                trust: &store,
                cancel: &cancel,
                touched: None,
            };
            let runs = verify::run(&repo, &names, &options)?;
            print(&verify::report(&repo, &runs)?)?;
            if runs.iter().any(|run| run.status != CheckStatus::Passed) {
                return Ok(ExitCode::FAILURE);
            }
        }
        Command::Record {
            kind,
            text,
            reason,
            files,
            supersedes,
            resolves,
        } => {
            let id = memory::record(
                &repo,
                memory::Input {
                    kind,
                    text,
                    reason,
                    files,
                    supersedes,
                    resolves,
                    // A person or an agent with a shell; Baton cannot tell.
                    source: "command line".to_string(),
                },
            )?;
            print(&format!("Saved {} #{id}\n", kind.as_str()))?;
        }
        Command::Recall { query, kind } => print(&memory::recall(&repo, &query.join(" "), kind)?)?,
        Command::Doctor => doctor::run(&repo, &store, &mut io::stdout().lock())?,
        Command::Serve { .. } => {}
    }
    Ok(ExitCode::SUCCESS)
}

fn print(text: &str) -> Result<()> {
    match io::stdout().lock().write_all(text.as_bytes()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other.context("cannot write to stdout"),
    }
}
