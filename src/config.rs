//! `baton.toml`: the goal, the checks and the summary limit.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

pub const FILE_NAME: &str = "baton.toml";
pub const DEFAULT_MAX_CHARS: usize = 3200;
/// Below this, failing checks, blockers and the next step might not all fit.
pub const MIN_MAX_CHARS: usize = 1000;
const MAX_CHECK_NAME: usize = 32;
const MAX_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub project: Project,
    #[serde(default)]
    pub checks: BTreeMap<String, Check>,
    #[serde(default)]
    pub summary: SummaryConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    #[serde(default)]
    pub goal: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub command: Vec<String>,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SummaryConfig {
    #[serde(default = "default_max_chars")]
    pub max_chars: usize,
}

impl Default for SummaryConfig {
    fn default() -> Self {
        Self {
            max_chars: DEFAULT_MAX_CHARS,
        }
    }
}

fn default_timeout() -> u64 {
    300
}

fn default_max_chars() -> usize {
    DEFAULT_MAX_CHARS
}

impl Config {
    /// Returns `None` when the repo has no `baton.toml`.
    pub fn load(root: &Path) -> Result<Option<Self>> {
        let path = root.join(FILE_NAME);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).context("cannot read baton.toml"),
        };
        // A symlink could point outside the repo.
        ensure!(
            meta.is_file(),
            "baton.toml must be a regular file, not a symlink or folder"
        );
        ensure!(
            meta.len() <= MAX_FILE_BYTES,
            "baton.toml is larger than 1 MiB"
        );
        let text = fs::read_to_string(&path).context("cannot read baton.toml")?;
        Self::parse(&text).map(Some)
    }

    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text).context("baton.toml is not valid")?;
        for (name, check) in &config.checks {
            validate_check(name, check)?;
        }
        ensure!(
            config.summary.max_chars >= MIN_MAX_CHARS,
            "summary.max_chars in baton.toml must be at least {MIN_MAX_CHARS}"
        );
        Ok(config)
    }
}

fn validate_check(name: &str, check: &Check) -> Result<()> {
    let name_ok = !name.is_empty()
        && name.len() <= MAX_CHECK_NAME
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !name_ok {
        bail!(
            "check name {name:?} in baton.toml must be 1 to {MAX_CHECK_NAME} letters, digits, '-' or '_'"
        );
    }
    ensure!(
        check.command.first().is_some_and(|p| !p.trim().is_empty()),
        "checks.{name}.command in baton.toml must start with a program name"
    );
    ensure!(
        (1..=86_400).contains(&check.timeout_seconds),
        "checks.{name}.timeout_seconds in baton.toml must be between 1 and 86400"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_documented_example() -> Result<()> {
        let config = Config::parse(
            r#"
            [project]
            goal = "One line"
            [checks.test]
            command = ["cargo", "test"]
            timeout_seconds = 300
            [summary]
            max_chars = 3200
            "#,
        )?;
        assert_eq!(config.project.goal, "One line");
        assert_eq!(config.checks["test"].command, ["cargo", "test"]);
        Ok(())
    }

    #[test]
    fn rejects_bad_values_and_typos() {
        for bad in [
            "[checks.test]\ncommand = []",
            "[checks.test]\ncommand = \"cargo test\"",
            "[checks.\"a b\"]\ncommand = [\"x\"]",
            "[checks.test]\ncommand = [\"x\"]\ntimeout_seconds = 0",
            "[summary]\nmax_chars = 10",
            "[project]\ngaol = \"typo\"",
        ] {
            assert!(Config::parse(bad).is_err(), "accepted: {bad}");
        }
    }
}
