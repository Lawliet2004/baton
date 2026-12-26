//! `baton doctor`: checks everything Baton depends on.

use std::io::Write;

use anyhow::{Result, bail};

use crate::config::Config;
use crate::git::Repo;
use crate::process::find_program;
use crate::store::Store;
use crate::text::clean;
use crate::trust::{TrustStore, describe};

/// Prints one line per finding and fails if anything needs fixing.
pub fn run(repo: &Repo, trust: &TrustStore, out: &mut impl Write) -> Result<()> {
    let mut problems = 0;
    let mut say = |ok: bool, text: String| -> Result<()> {
        problems += usize::from(!ok);
        writeln!(out, "{:<8} {text}", if ok { "ok" } else { "PROBLEM" })?;
        Ok(())
    };

    match repo.snapshot() {
        Ok(snapshot) => {
            say(true, format!("Git works in {}", repo.root().display()))?;
            for warning in snapshot.warnings {
                say(false, clean(&warning))?;
            }
        }
        Err(error) => say(false, format!("Git: {error:#}"))?,
    }
    match repo.ignores_baton_dir() {
        Ok(true) => say(true, ".baton/ is ignored by Git".to_string())?,
        // Baton also puts a .gitignore inside .baton/ when it creates it.
        Ok(false) => say(
            false,
            ".baton/ is not ignored by Git; run `baton init` to add it".to_string(),
        )?,
        Err(error) => say(false, format!("{error:#}"))?,
    }
    match Config::load(repo.root()) {
        Ok(None) => say(
            false,
            "there is no baton.toml; run `baton init`".to_string(),
        )?,
        Err(error) => say(false, format!("{error:#}"))?,
        Ok(Some(config)) => {
            say(
                true,
                format!("baton.toml has {} checks", config.checks.len()),
            )?;
            if !config.checks.is_empty() {
                match trust.is_trusted(repo, &config) {
                    Ok(true) => say(true, "the checks are trusted".to_string())?,
                    Ok(false) => say(
                        false,
                        "the checks are not trusted; review them with `baton trust`".to_string(),
                    )?,
                    Err(error) => say(false, format!("{error:#}"))?,
                }
            }
            for (name, check) in &config.checks {
                let command = describe(&check.command);
                match find_program(&check.command[0], repo.root()) {
                    Some(path) => {
                        say(
                            true,
                            format!("check {name} {command} uses {}", path.display()),
                        )?;
                    }
                    None => say(
                        false,
                        format!("check {name} {command}: the program was not found"),
                    )?,
                }
            }
        }
    }
    let database = Store::open_existing(repo)
        .and_then(|store| store.map(|store| store.quick_check()).transpose());
    match database {
        Ok(None) => say(
            true,
            "no database yet; it is created when needed".to_string(),
        )?,
        Ok(Some(state)) if state == "ok" => say(true, "the database is intact".to_string())?,
        Ok(Some(damage)) => say(
            false,
            format!("the database is damaged: {}", clean(&damage)),
        )?,
        Err(error) => say(false, format!("database: {error:#}"))?,
    }
    match problems {
        0 => Ok(()),
        1 => bail!("1 problem found"),
        n => bail!("{n} problems found"),
    }
}
