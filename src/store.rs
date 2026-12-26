//! The SQLite database in `.baton/state.db`.
//!
//! Several Baton processes may use it at once: WAL lets readers and a writer
//! work together, and writers wait for each other.

use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};

use crate::git::{Repo, WorkState};
use crate::summary::CheckStatus;

const SCHEMA_VERSION: i64 = 1;
const BUSY_TIMEOUT: Duration = Duration::from_secs(10);
/// How many results to keep per check, besides the last one that passed.
const RUNS_KEPT: i64 = 50;

const SCHEMA: &str = "
CREATE TABLE checks_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    command_hash TEXT NOT NULL,
    status TEXT NOT NULL,
    exit_code INTEGER,
    duration_ms INTEGER NOT NULL,
    fingerprint TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    state TEXT NOT NULL,
    note TEXT NOT NULL,
    detail TEXT NOT NULL,
    output TEXT NOT NULL,
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE INDEX checks_runs_by_name ON checks_runs (name, id);
CREATE TABLE records (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL,
    text TEXT NOT NULL,
    reason TEXT NOT NULL,
    files TEXT NOT NULL,
    source TEXT NOT NULL,
    head TEXT,
    supersedes INTEGER REFERENCES records (id),
    resolves INTEGER REFERENCES records (id),
    state TEXT,
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
);
";

pub struct Store {
    connection: Connection,
}

/// One finished check.
#[derive(Debug, Clone)]
pub struct Run {
    pub name: String,
    pub command_hash: String,
    pub status: CheckStatus,
    pub exit_code: Option<i32>,
    pub duration_ms: i64,
    pub fingerprint: String,
    /// Empty if it could not be computed.
    pub content_hash: String,
    pub state: WorkState,
    /// Baton's own remark, such as why a result is inconclusive.
    pub note: String,
    /// The most useful line or two of the output.
    pub detail: String,
    /// The end of the output, redacted.
    pub output: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Decision,
    Blocker,
    NextStep,
    Handoff,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Decision, Kind::Blocker, Kind::NextStep, Kind::Handoff];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Decision => "decision",
            Kind::Blocker => "blocker",
            Kind::NextStep => "next_step",
            Kind::Handoff => "handoff",
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == text)
            .with_context(|| {
                format!("unknown kind {text:?}; use decision, blocker, next_step or handoff")
            })
    }
}

#[derive(Debug, Clone)]
pub struct NewRecord {
    pub kind: Kind,
    pub text: String,
    pub reason: String,
    pub files: Vec<String>,
    pub source: String,
    pub head: Option<String>,
    pub supersedes: Option<i64>,
    pub resolves: Option<i64>,
    /// The working tree at a handoff.
    pub state: Option<WorkState>,
}

#[derive(Debug, Clone)]
pub struct Record {
    pub id: i64,
    pub kind: Kind,
    pub text: String,
    pub reason: String,
    pub files: Vec<String>,
    pub source: String,
    pub head: Option<String>,
    /// UTC, for example `2026-12-26 16:20`.
    pub created: String,
    pub superseded_by: Option<i64>,
    pub resolved_by: Option<i64>,
}

impl Record {
    pub fn is_open(&self) -> bool {
        self.superseded_by.is_none() && self.resolved_by.is_none()
    }
}

/// Creates `.baton/` if needed and checks that it is safe to use.
pub fn folder(repo: &Repo) -> Result<PathBuf> {
    let folder = check_folder(repo)?;
    if !folder.exists() {
        match fs::create_dir(&folder) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => {
                return Err(e).context("cannot create .baton/");
            }
            _ => {}
        }
    }
    // Keeps the folder out of commits even if it was not added to .gitignore.
    let ignore = folder.join(".gitignore");
    if !ignore.exists() {
        fs::write(&ignore, "*\n").context("cannot write .baton/.gitignore")?;
    }
    Ok(folder)
}

/// A cloned repo could ship its own `.baton/` with invented results, or make
/// it a link to somewhere else. Refuse both.
fn check_folder(repo: &Repo) -> Result<PathBuf> {
    let folder = repo.root().join(".baton");
    for path in [folder.clone(), folder.join("state.db")] {
        let is_link = fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_symlink());
        ensure!(!is_link, "{} is a symlink; remove it", path.display());
    }
    ensure!(
        !repo.tracks_baton_dir()?,
        ".baton/ is committed to this repo, so its contents cannot be trusted. \
         Run `git rm -r --cached .baton`, delete the folder and try again"
    );
    Ok(folder)
}

impl Store {
    /// Opens the database, creating it if needed.
    pub fn open(repo: &Repo) -> Result<Self> {
        let path = folder(repo)?.join("state.db");
        Self::connect(path, OpenFlags::SQLITE_OPEN_CREATE)
    }

    /// Opens the database only if it is already there.
    pub fn open_existing(repo: &Repo) -> Result<Option<Self>> {
        let path = check_folder(repo)?.join("state.db");
        if !path.exists() {
            return Ok(None);
        }
        Self::connect(path, OpenFlags::empty()).map(Some)
    }

    fn connect(path: PathBuf, extra: OpenFlags) -> Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX | extra;
        let connection = Connection::open_with_flags(&path, flags)
            .with_context(|| format!("cannot open {}", path.display()))?;
        let mut store = Self { connection };
        store.prepare().map_err(|error| {
            use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
            let code = error
                .downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error_code);
            let advice = match code {
                Some(DatabaseCorrupt | NotADatabase) => {
                    " is damaged. Move it away and Baton will start a new one"
                }
                _ => " cannot be used",
            };
            error.context(format!("{}{advice}", path.display()))
        })?;
        Ok(store)
    }

    fn prepare(&mut self) -> Result<()> {
        self.connection.busy_timeout(BUSY_TIMEOUT)?;
        self.connection.pragma_update(None, "foreign_keys", true)?;
        self.connection
            .pragma_update(None, "synchronous", "NORMAL")?;
        let journal: String = self
            .connection
            .pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if journal != "wal" {
            self.enable_wal()?;
        }
        if self.version()? < SCHEMA_VERSION {
            let transaction = self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Another process may have created the tables while this one waited.
            let version: i64 =
                transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
            if version == 0 {
                transaction.execute_batch(SCHEMA)?;
                transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            transaction.commit()?;
        }
        let version = self.version()?;
        ensure!(
            version == SCHEMA_VERSION,
            "it was written by a newer Baton (format {version}); update Baton"
        );
        Ok(())
    }

    /// SQLite does not wait for other connections when changing this mode.
    fn enable_wal(&self) -> Result<()> {
        let mut attempts = 0;
        loop {
            let result =
                self.connection
                    .pragma_update_and_check(None, "journal_mode", "wal", |row| {
                        row.get::<_, String>(0)
                    });
            match result {
                Ok(mode) if mode == "wal" => return Ok(()),
                Ok(mode) => bail!("SQLite uses journal mode {mode}, not WAL, on this disk"),
                Err(error) => {
                    let busy = error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy);
                    if !busy || attempts >= 100 {
                        return Err(error.into());
                    }
                }
            }
            attempts += 1;
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn version(&self) -> Result<i64> {
        Ok(self
            .connection
            .pragma_query_value(None, "user_version", |row| row.get(0))?)
    }

    /// Returns SQLite's own description of any damage.
    pub fn quick_check(&self) -> Result<String> {
        Ok(self
            .connection
            .pragma_query_value(None, "quick_check", |row| row.get(0))?)
    }

    pub fn add_run(&mut self, run: &Run) -> Result<()> {
        let state = serde_json::to_string(&run.state)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO checks_runs (name, command_hash, status, exit_code, duration_ms,
                 fingerprint, content_hash, state, note, detail, output)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                run.name,
                run.command_hash,
                run.status.as_str(),
                run.exit_code,
                run.duration_ms,
                run.fingerprint,
                run.content_hash,
                state,
                run.note,
                run.detail,
                run.output
            ],
        )?;
        transaction.execute(
            "DELETE FROM checks_runs WHERE name = ?1
                 AND id NOT IN (SELECT id FROM checks_runs WHERE name = ?1
                                ORDER BY id DESC LIMIT ?2)
                 AND id IS NOT (SELECT max(id) FROM checks_runs
                                WHERE name = ?1 AND status = 'passed')",
            params![run.name, RUNS_KEPT],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// The newest result for exactly this code and command, or else simply
    /// the newest one. After an edit is undone, the older result is right.
    pub fn best_run(
        &self,
        name: &str,
        command_hash: &str,
        fingerprint: &str,
    ) -> Result<Option<Run>> {
        self.one_run(
            "WHERE name = ?1
             ORDER BY (command_hash = ?2 AND fingerprint = ?3) DESC, id DESC",
            params![name, command_hash, fingerprint],
        )
    }

    pub fn last_pass(&self, name: &str, command_hash: &str) -> Result<Option<Run>> {
        self.one_run(
            "WHERE name = ?1 AND command_hash = ?2 AND status = 'passed' ORDER BY id DESC",
            params![name, command_hash],
        )
    }

    fn one_run(&self, clause: &str, values: &[&dyn rusqlite::ToSql]) -> Result<Option<Run>> {
        let sql = format!(
            "SELECT name, command_hash, status, exit_code, duration_ms, fingerprint,
                 content_hash, state, note, detail, output
             FROM checks_runs {clause} LIMIT 1"
        );
        let found = self
            .connection
            .query_row(&sql, values, |row| {
                let status: String = row.get(2)?;
                let state: String = row.get(7)?;
                let run = Run {
                    name: row.get(0)?,
                    command_hash: row.get(1)?,
                    status: CheckStatus::Inconclusive,
                    exit_code: row.get(3)?,
                    duration_ms: row.get(4)?,
                    fingerprint: row.get(5)?,
                    content_hash: row.get(6)?,
                    state: WorkState::default(),
                    note: row.get(8)?,
                    detail: row.get(9)?,
                    output: row.get(10)?,
                };
                Ok((run, status, state))
            })
            .optional()?;
        let Some((mut run, status, state)) = found else {
            return Ok(None);
        };
        run.status = CheckStatus::parse(&status)
            .with_context(|| format!("unknown check status {status:?} in the database"))?;
        run.state = serde_json::from_str(&state).context("damaged check result")?;
        Ok(Some(run))
    }

    /// Saves a record and returns its ID. The checks on `supersedes` and
    /// `resolves` happen in the same transaction as the insert, so two agents
    /// cannot both resolve one blocker.
    pub fn add_record(&mut self, new: &NewRecord) -> Result<i64> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(id) = new.supersedes {
            let old = find_open(&transaction, id, "supersedes")?;
            ensure!(
                old.kind == new.kind,
                "#{id} is a {}, so a {} cannot supersede it; use `resolves` to close it",
                old.kind.as_str(),
                new.kind.as_str()
            );
        }
        if let Some(id) = new.resolves {
            let old = find_open(&transaction, id, "resolves")?;
            ensure!(
                matches!(old.kind, Kind::Blocker | Kind::NextStep),
                "#{id} is a {}; only blockers and next steps can be resolved",
                old.kind.as_str()
            );
        }
        let state = new.state.as_ref().map(serde_json::to_string).transpose()?;
        transaction.execute(
            "INSERT INTO records (kind, text, reason, files, source, head, supersedes,
                 resolves, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                new.kind.as_str(),
                new.text,
                new.reason,
                serde_json::to_string(&new.files)?,
                new.source,
                new.head,
                new.supersedes,
                new.resolves,
                state
            ],
        )?;
        let id = transaction.last_insert_rowid();
        transaction.commit()?;
        Ok(id)
    }

    /// All records, newest first.
    pub fn records(&self) -> Result<Vec<Record>> {
        let mut statement = self
            .connection
            .prepare(&format!("{SELECT_RECORDS} ORDER BY r.id DESC"))?;
        let mut records = Vec::new();
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            records.push(record(row)?);
        }
        Ok(records)
    }

    /// The working tree at the most recent handoff, with that record's ID.
    pub fn last_handoff(&self) -> Result<Option<(i64, WorkState)>> {
        let found: Option<(i64, String)> = self
            .connection
            .query_row(
                "SELECT id, state FROM records
                 WHERE kind = 'handoff' AND state IS NOT NULL ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        found
            .map(|(id, state)| Ok((id, serde_json::from_str(&state).context("damaged handoff")?)))
            .transpose()
    }
}

const SELECT_RECORDS: &str = "
    SELECT r.id, r.kind, r.text, r.reason, r.files, r.source, r.head,
        strftime('%Y-%m-%d %H:%M', r.created_at, 'unixepoch'),
        (SELECT min(id) FROM records WHERE supersedes = r.id),
        (SELECT min(id) FROM records WHERE resolves = r.id)
    FROM records r";

fn record(row: &Row) -> Result<Record> {
    Ok(Record {
        id: row.get(0)?,
        kind: Kind::parse(&row.get::<_, String>(1)?)?,
        text: row.get(2)?,
        reason: row.get(3)?,
        files: serde_json::from_str(&row.get::<_, String>(4)?).context("damaged record")?,
        source: row.get(5)?,
        head: row.get(6)?,
        created: row.get(7)?,
        superseded_by: row.get(8)?,
        resolved_by: row.get(9)?,
    })
}

fn find_open(connection: &Connection, id: i64, field: &str) -> Result<Record> {
    let mut statement = connection.prepare(&format!("{SELECT_RECORDS} WHERE r.id = ?1"))?;
    let mut rows = statement.query([id])?;
    let Some(row) = rows.next()? else {
        bail!("{field}: there is no record #{id}; find the right ID with baton_recall");
    };
    let old = record(row)?;
    if let Some(by) = old.superseded_by {
        bail!("{field}: #{id} was already superseded by #{by}; refer to #{by} instead");
    }
    if let Some(by) = old.resolved_by {
        bail!("{field}: #{id} was already resolved by #{by}");
    }
    Ok(old)
}
