//! `baton init`: detect the project, propose checks, write after confirmation.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, ErrorKind, Write};
use std::path::Path;

use anyhow::{Context, Result};

use crate::config::{Config, DEFAULT_MAX_CHARS, FILE_NAME};
use crate::git::Repo;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub name: String,
    pub command: Vec<String>,
    pub timeout_seconds: u64,
}

pub fn run(repo: &Repo, input: &mut impl BufRead, out: &mut impl Write) -> Result<()> {
    let root = repo.root();
    if fs::symlink_metadata(root.join(FILE_NAME)).is_ok() {
        writeln!(out, "baton.toml already exists, leaving it as it is.")?;
    } else {
        propose_config(root, input, out)?;
    }
    if repo.ignores_baton_dir()? {
        writeln!(out, ".baton/ is already ignored by Git.")?;
    } else if confirm("Add .baton/ to .gitignore?", input, out)? {
        ignore_baton_dir(root)?;
        writeln!(out, "Added .baton/ to .gitignore.")?;
    } else {
        writeln!(out, "Left .gitignore unchanged.")?;
    }
    Ok(())
}

fn propose_config(root: &Path, input: &mut impl BufRead, out: &mut impl Write) -> Result<()> {
    let (kinds, checks) = detect(root)?;
    if kinds.is_empty() {
        writeln!(out, "No Rust, Node, Python or Flutter project found here.")?;
    } else {
        writeln!(out, "Detected: {}", kinds.join(", "))?;
    }
    if checks.is_empty() {
        writeln!(
            out,
            "No checks to propose. You can add [checks.<name>] sections later."
        )?;
    }
    let goal = ask("Goal in one line (Enter to skip): ", input, out)?;
    let text = render_config(&goal, &checks);
    // Never propose a file that `status` would then refuse to load.
    Config::parse(&text).context("cannot build a valid baton.toml from these answers")?;
    writeln!(out, "\nProposed baton.toml:\n\n{text}")?;
    if !confirm("Write baton.toml?", input, out)? {
        writeln!(out, "Did not write baton.toml.")?;
        return Ok(());
    }
    // `create_new` never overwrites a file or follows a symlink.
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join(FILE_NAME))
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .context("cannot write baton.toml")?;
    writeln!(out, "Wrote baton.toml.")?;
    Ok(())
}

fn ask(question: &str, input: &mut impl BufRead, out: &mut impl Write) -> Result<String> {
    write!(out, "{question}")?;
    out.flush()?;
    let mut line = String::new();
    if input.read_line(&mut line).context("cannot read input")? == 0 {
        writeln!(out)?;
    }
    Ok(line.trim().to_string())
}

/// Anything but an explicit yes, including end of input, means no.
fn confirm(question: &str, input: &mut impl BufRead, out: &mut impl Write) -> Result<bool> {
    let answer = ask(&format!("{question} [y/N] "), input, out)?;
    Ok(matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes"))
}

fn ignore_baton_dir(root: &Path) -> Result<()> {
    let path = root.join(".gitignore");
    let is_link = fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_symlink());
    anyhow::ensure!(
        !is_link,
        ".gitignore is a symlink, so Baton will not edit it. Add `.baton/` to it yourself"
    );
    let existing = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e).context("cannot read .gitignore"),
    };
    let newline = if existing.windows(2).any(|w| w == b"\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut addition = String::new();
    if existing.last().is_some_and(|b| *b != b'\n') {
        addition.push_str(newline);
    }
    addition.push_str(".baton/");
    addition.push_str(newline);
    OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)
        .and_then(|mut file| file.write_all(addition.as_bytes()))
        .context("cannot write .gitignore")
}

fn render_config(goal: &str, checks: &[Proposal]) -> String {
    let quote = |s: &str| toml::Value::String(s.to_string()).to_string();
    let mut text = format!("[project]\ngoal = {}\n", quote(goal));
    for check in checks {
        let command: Vec<String> = check.command.iter().map(|arg| quote(arg)).collect();
        text.push_str(&format!(
            "\n[checks.{}]\ncommand = [{}]\ntimeout_seconds = {}\n",
            check.name,
            command.join(", "),
            check.timeout_seconds
        ));
    }
    text.push_str(&format!("\n[summary]\nmax_chars = {DEFAULT_MAX_CHARS}\n"));
    text
}

/// Looks at files in the repo root only. A check is proposed only when
/// something in the repo shows that its tool is in use.
pub fn detect(root: &Path) -> Result<(Vec<&'static str>, Vec<Proposal>)> {
    let mut found = Vec::new();
    if root.join("Cargo.toml").is_file() {
        found.push(("rust", rust_checks()));
    }
    if root.join("package.json").is_file() {
        found.push(("node", node_checks(root)?));
    }
    if [
        "pyproject.toml",
        "setup.py",
        "setup.cfg",
        "requirements.txt",
    ]
    .iter()
    .any(|f| root.join(f).is_file())
    {
        found.push(("python", python_checks(root)));
    }
    let uses_flutter = |line: &str| line.trim() == "sdk: flutter" || line.trim() == "flutter:";
    if read(root, "pubspec.yaml").lines().any(uses_flutter) {
        found.push(("flutter", flutter_checks()));
    }

    let kinds: Vec<&'static str> = found.iter().map(|(kind, _)| *kind).collect();
    let mut checks = Vec::new();
    for (kind, proposals) in found {
        for mut check in proposals {
            // Two project types would otherwise both define "test".
            if kinds.len() > 1 {
                check.name = format!("{kind}-{}", check.name);
            }
            checks.push(check);
        }
    }
    Ok((kinds, checks))
}

fn read(root: &Path, name: &str) -> String {
    fs::read_to_string(root.join(name)).unwrap_or_default()
}

fn proposal(name: &str, command: &[&str], timeout_seconds: u64) -> Proposal {
    Proposal {
        name: name.to_string(),
        command: command.iter().map(|s| (*s).to_string()).collect(),
        timeout_seconds,
    }
}

fn rust_checks() -> Vec<Proposal> {
    vec![
        proposal("test", &["cargo", "test"], 300),
        proposal("lint", &["cargo", "clippy", "--", "-D", "warnings"], 120),
    ]
}

fn flutter_checks() -> Vec<Proposal> {
    vec![
        proposal("test", &["flutter", "test"], 300),
        proposal("lint", &["flutter", "analyze"], 120),
    ]
}

fn node_checks(root: &Path) -> Result<Vec<Proposal>> {
    // package.json is JSON, and the scripts table is all that is needed.
    let text = fs::read_to_string(root.join("package.json")).context("cannot read package.json")?;
    let scripts = package_scripts(&text)?;
    let manager = [
        ("pnpm-lock.yaml", "pnpm"),
        ("yarn.lock", "yarn"),
        ("bun.lock", "bun"),
        ("bun.lockb", "bun"),
    ]
    .iter()
    .find(|(lock, _)| root.join(lock).is_file())
    .map_or("npm", |(_, manager)| manager);
    Ok([("test", 300), ("lint", 120), ("build", 300)]
        .into_iter()
        .filter(|(name, _)| {
            scripts
                .iter()
                // `npm init` writes a test script that always fails.
                .any(|(key, value)| key == name && !value.contains("no test specified"))
        })
        .map(|(name, timeout)| proposal(name, &[manager, "run", name], timeout))
        .collect())
}

fn package_scripts(text: &str) -> Result<Vec<(String, String)>> {
    let value: serde_json::Value =
        serde_json::from_str(text).context("package.json is not valid JSON")?;
    let scripts = value.get("scripts").and_then(|s| s.as_object());
    Ok(scripts
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string())))
        .collect())
}

fn python_checks(root: &Path) -> Vec<Proposal> {
    let manifests = [
        "pyproject.toml",
        "setup.cfg",
        "setup.py",
        "requirements.txt",
        "requirements-dev.txt",
        "tox.ini",
    ]
    .map(|name| read(root, name))
    .join("\n");
    let exists = |name: &str| root.join(name).is_file();
    let python = if cfg!(windows) { "python" } else { "python3" };
    let runner: &[&'static str] = if exists("uv.lock") {
        &["uv", "run", "python"]
    } else {
        &[python]
    };
    let module = |args: &[&'static str]| [runner, &["-m"], args].concat();
    let mut checks = Vec::new();
    if manifests.contains("pytest") || exists("pytest.ini") || exists("conftest.py") {
        checks.push(proposal("test", &module(&["pytest"]), 300));
    }
    if manifests.contains("ruff") || exists("ruff.toml") || exists(".ruff.toml") {
        checks.push(proposal("lint", &module(&["ruff", "check", "."]), 120));
    }
    checks
}
