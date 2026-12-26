//! The MCP server: five tools over stdin and stdout.
//!
//! Stdout belongs to the protocol. Everything else goes to stderr.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::schemars::JsonSchema;
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use serde::Deserialize;

use crate::git::Repo;
use crate::store::Kind;
use crate::trust::TrustStore;
use crate::watcher::Watcher;
use crate::{changes, memory, status, verify};

const INSTRUCTIONS: &str = "Baton keeps verified state of this repo across agents and sessions. \
Call baton_status first in every session. Call baton_verify before saying that tests, build or \
lint pass. Record decisions with reasons, and record a handoff before stopping.";

#[derive(Clone)]
struct Server(Arc<Shared>);

struct Shared {
    repo: Repo,
    trust: TrustStore,
    /// Missing if watching could not start; answers do not depend on it.
    watcher: Option<Watcher>,
    /// Set when the server is ending, to stop a check that is still running.
    ending: Arc<AtomicBool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ChangesInput {
    /// A commit, tag or branch, or `last_handoff`. Default: uncommitted changes.
    since: Option<String>,
    /// File or folder relative to the repo root. Adds the diff to the answer.
    path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct VerifyInput {
    /// Names of checks from baton.toml, such as `test`. Default: all of them.
    checks: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum KindInput {
    Decision,
    Blocker,
    NextStep,
    Handoff,
}

impl From<KindInput> for Kind {
    fn from(kind: KindInput) -> Self {
        match kind {
            KindInput::Decision => Kind::Decision,
            KindInput::Blocker => Kind::Blocker,
            KindInput::NextStep => Kind::NextStep,
            KindInput::Handoff => Kind::Handoff,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RecordInput {
    kind: KindInput,
    /// One or two sentences.
    text: String,
    /// Why. Required for a decision.
    reason: Option<String>,
    /// Related files, relative to the repo root.
    files: Option<Vec<String>>,
    /// ID of an older record of the same kind that this one replaces.
    supersedes: Option<i64>,
    /// ID of a blocker or next step that is now done.
    resolves: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RecallInput {
    /// Words to look for, or an ID such as `#12`. Empty lists everything.
    query: String,
    kind: Option<KindInput>,
}

#[tool_router]
impl Server {
    #[tool(
        description = "Get the goal, branch, real check results, changed files, open blockers, \
        decisions and next step. Call this first in every session, and whenever you are asked to \
        continue earlier work.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn baton_status(&self) -> CallToolResult {
        self.blocking(|shared| Ok(status::collect(&shared.repo, &shared.trust)?.render()))
            .await
    }

    #[tool(
        description = "List changed files with line counts. Call this to see what an earlier \
        session or another agent changed. Give `path` to get the diff of one file or folder.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn baton_changes(&self, Parameters(input): Parameters<ChangesInput>) -> CallToolResult {
        self.blocking(move |shared| {
            changes::changes(&shared.repo, input.since.as_deref(), input.path.as_deref())
        })
        .await
    }

    #[tool(
        description = "Run the project's real checks and record the result for the current code. \
        Call this before telling the user that tests, build or lint pass. It can take minutes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn baton_verify(
        &self,
        Parameters(input): Parameters<VerifyInput>,
        context: RequestContext<RoleServer>,
    ) -> CallToolResult {
        // Dropped with this call, which also happens if the client goes away.
        let guard = CancelOnDrop(Arc::new(AtomicBool::new(false)));
        let cancel = Arc::clone(&guard.0);
        let work = self.blocking(move |shared| {
            if shared.ending.load(Ordering::Relaxed) {
                return Err(anyhow!("the server is shutting down"));
            }
            let touched = |start| match &shared.watcher {
                Some(watcher) => watcher.touched_since(start),
                None => Vec::new(),
            };
            let options = verify::Options {
                trust: &shared.trust,
                cancel: &cancel,
                touched: Some(&touched),
            };
            let runs = verify::run(&shared.repo, &input.checks.unwrap_or_default(), &options)?;
            verify::report(&shared.repo, &runs)
        });
        tokio::pin!(work);
        tokio::select! {
            result = &mut work => return result,
            () = context.ct.cancelled() => guard.0.store(true, Ordering::Relaxed),
        }
        work.await
    }

    #[tool(
        description = "Save something the next session must know: a decision (with its reason), a \
        blocker, the next step, or a handoff note. Call this when you make a design choice, get \
        stuck, or are about to stop. Close finished items with `resolves`.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn baton_record(
        &self,
        Parameters(input): Parameters<RecordInput>,
        context: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let source = match context.client_info() {
            Some(client) => format!("{} {}", client.name, client.version),
            None => "unknown agent".to_string(),
        };
        self.blocking(move |shared| {
            let kind = Kind::from(input.kind);
            let id = memory::record(
                &shared.repo,
                memory::Input {
                    kind,
                    text: input.text,
                    reason: input.reason,
                    files: input.files.unwrap_or_default(),
                    supersedes: input.supersedes,
                    resolves: input.resolves,
                    source,
                },
            )?;
            Ok(format!("Saved {} #{id}\n", kind.as_str()))
        })
        .await
    }

    #[tool(
        description = "Search saved decisions, blockers, next steps and handoffs. Call this \
        before changing or undoing an earlier design choice, to see why it was made.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn baton_recall(&self, Parameters(input): Parameters<RecallInput>) -> CallToolResult {
        self.blocking(move |shared| {
            memory::recall(&shared.repo, &input.query, input.kind.map(Kind::from))
        })
        .await
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Server {
    /// Runs blocking work off the async threads and turns errors into
    /// messages the agent can act on.
    async fn blocking<F>(&self, work: F) -> CallToolResult
    where
        F: FnOnce(&Shared) -> Result<String> + Send + 'static,
    {
        let shared = Arc::clone(&self.0);
        let result = tokio::task::spawn_blocking(move || work(&shared))
            .await
            .unwrap_or_else(|error| Err(anyhow!("internal error in Baton: {error}")));
        match result {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err(error) => {
                CallToolResult::error(vec![ContentBlock::text(format!("Error: {error:#}"))])
            }
        }
    }
}

#[tool_handler]
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("baton", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

/// Serves until the client disconnects or the process is told to stop.
pub fn serve(repo: Repo, trust: TrustStore) -> Result<()> {
    let watcher = Watcher::start(&repo)
        .inspect_err(|error| eprintln!("baton: not watching files: {error:#}"))
        .ok();
    let ending = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&ending);
    ctrlc::set_handler(move || signal.store(true, Ordering::Relaxed))
        .context("cannot handle termination signals")?;
    let server = Server(Arc::new(Shared {
        repo,
        trust,
        watcher,
        ending: Arc::clone(&ending),
    }));
    let runtime = tokio::runtime::Runtime::new().context("cannot start the async runtime")?;
    let result = runtime.block_on(async {
        let service = server
            .serve(rmcp::transport::stdio())
            .await
            .context("the MCP connection could not be set up")?;
        let stopped = async {
            while !ending.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        tokio::select! {
            end = service.waiting() => end.map(|_| ()).context("the server task failed"),
            () = stopped => Ok(()),
        }
    });
    ending.store(true, Ordering::Relaxed);
    // Dropping the calls cancels a running check; give it time to stop. A
    // pending read on stdin never finishes, so do not wait for it for ever.
    runtime.shutdown_timeout(Duration::from_secs(3));
    result
}
