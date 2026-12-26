//! Which check commands the user has approved, stored outside the repo.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{Check, Config};
use crate::git::{Repo, hex};
use crate::text::escape;

#[derive(Debug, Clone)]
pub struct TrustStore {
    folder: PathBuf,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    /// Repo root to the hash of the approved check configuration.
    repos: BTreeMap<String, String>,
}

impl TrustStore {
    pub fn at(folder: PathBuf) -> Self {
        Self { folder }
    }

    /// `~/.local/share/baton`, or `%LOCALAPPDATA%\baton` on Windows.
    pub fn default_location() -> Result<Self> {
        let absolute = |name| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        let base = if cfg!(windows) {
            absolute("LOCALAPPDATA")
        } else {
            absolute("XDG_DATA_HOME")
                .or_else(|| Some(std::env::home_dir()?.join(".local").join("share")))
        };
        let base = base.context("cannot find your data folder; set HOME or LOCALAPPDATA")?;
        Ok(Self::at(base.join("baton")))
    }

    fn path(&self) -> PathBuf {
        self.folder.join("trust.json")
    }

    pub fn is_trusted(&self, repo: &Repo, config: &Config) -> Result<bool> {
        let approved = self.read()?.repos.remove(&repo_key(repo)?);
        Ok(approved.is_some_and(|hash| hash == checks_hash(&config.checks)))
    }

    /// Records approval of exactly the checks in `config`.
    pub fn grant(&self, repo: &Repo, config: &Config) -> Result<()> {
        fs::create_dir_all(&self.folder)
            .with_context(|| format!("cannot create {}", self.folder.display()))?;
        // Two `baton trust` runs in different repos must not lose an entry.
        let lock = File::create(self.folder.join("trust.lock"))?;
        lock.lock().context("cannot lock the trust file")?;
        let mut file = self.read()?;
        file.repos
            .insert(repo_key(repo)?, checks_hash(&config.checks));
        let temporary = self.folder.join("trust.json.new");
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temporary)
            .and_then(|mut out| {
                out.write_all(serde_json::to_string_pretty(&file)?.as_bytes())?;
                out.sync_all()
            })
            .and_then(|()| fs::rename(&temporary, self.path()))
            .with_context(|| format!("cannot write {}", self.path().display()))
    }

    fn read(&self) -> Result<TrustFile> {
        let path = self.path();
        match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).with_context(|| {
                format!(
                    "{} is damaged. Delete it and run `baton trust` again",
                    path.display()
                )
            }),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(TrustFile::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }
}

/// Shows every command and asks. Only the exact answer `yes` grants trust.
pub fn review(
    repo: &Repo,
    config: &Config,
    store: &TrustStore,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<()> {
    ensure!(
        !config.checks.is_empty(),
        "baton.toml has no checks, so there is nothing to trust"
    );
    if store.is_trusted(repo, config)? {
        writeln!(out, "These checks are already trusted.")?;
        return Ok(());
    }
    writeln!(
        out,
        "Baton will be allowed to run these commands in {}:\n",
        repo.root().display()
    )?;
    for (name, check) in &config.checks {
        writeln!(
            out,
            "  {name}: {}  (timeout {} s)",
            describe(&check.command),
            check.timeout_seconds
        )?;
    }
    writeln!(
        out,
        "\nThis covers the commands, not the code they run. A test command runs whatever\n\
         the repo's tests contain, so only continue if you trust this repo.\n\
         You will be asked again if the checks change."
    )?;
    write!(out, "Type `yes` to trust them: ")?;
    out.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    if answer.trim() != "yes" {
        bail!("not trusted; no check will run");
    }
    store.grant(repo, config)?;
    writeln!(out, "Trusted.")?;
    Ok(())
}

/// The argument list, with hidden or misleading characters made visible.
pub fn describe(command: &[String]) -> String {
    let args: Vec<String> = command
        .iter()
        .map(|arg| {
            let arg = arg.replace('\\', "\\\\").replace('"', "\\\"");
            format!("\"{}\"", escape(&arg))
        })
        .collect();
    format!("[{}]", args.join(", "))
}

fn repo_key(repo: &Repo) -> Result<String> {
    let root = canonical(repo.root())?;
    let text = root.to_str().context(
        "the path to this repo is not valid Unicode, so its trust cannot be stored. Move the repo",
    )?;
    Ok(text.to_string())
}

fn canonical(path: &Path) -> Result<PathBuf> {
    fs::canonicalize(path).with_context(|| format!("cannot resolve {}", path.display()))
}

fn checks_hash(checks: &BTreeMap<String, Check>) -> String {
    let mut hasher = Sha256::new();
    let mut field = |bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    for (name, check) in checks {
        field(name.as_bytes());
        field(&check.timeout_seconds.to_le_bytes());
        field(&(check.command.len() as u64).to_le_bytes());
        for arg in &check.command {
            field(arg.as_bytes());
        }
    }
    hex(&hasher.finalize())
}

/// Identifies the command of one check.
pub fn command_hash(check: &Check) -> String {
    let mut hasher = Sha256::new();
    for arg in &check.command {
        hasher.update((arg.len() as u64).to_le_bytes());
        hasher.update(arg.as_bytes());
    }
    hex(&hasher.finalize())
}
