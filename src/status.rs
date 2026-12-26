//! Gathers what `baton status` and `baton_status` show.

use std::collections::BTreeMap;

use anyhow::Result;

use crate::config::{Check, Config};
use crate::git::{Repo, Snapshot, changed_paths, content_hash};
use crate::store::{Kind, Record, Run, Store};
use crate::summary::{CheckLine, CheckResult, Freshness, RecordLine, Summary};
use crate::trust::{TrustStore, command_hash};
use crate::verify::last_pass_note;

pub fn collect(repo: &Repo, trust: &TrustStore) -> Result<Summary> {
    let snapshot = repo.snapshot()?;
    let mut warnings = Vec::new();
    // Problems with Baton's own files must not hide the Git state, so report
    // them and go on.
    let config = match Config::load(repo.root()) {
        Ok(Some(config)) => config,
        Ok(None) => {
            warnings.push("no baton.toml, so no goal or checks; run `baton init`".to_string());
            Config::default()
        }
        Err(error) => {
            warnings.push(format!("no goal or checks loaded: {error:#}"));
            Config::default()
        }
    };
    if !config.checks.is_empty() {
        match trust.is_trusted(repo, &config) {
            Ok(true) => {}
            Ok(false) => warnings.push(
                "checks cannot run until the user approves them with `baton trust` in a terminal"
                    .to_string(),
            ),
            Err(error) => warnings.push(format!("cannot tell if checks are trusted: {error:#}")),
        }
    }
    warnings.extend(snapshot.warnings.iter().cloned());

    let stored = Store::open_existing(repo).and_then(|store| match store {
        Some(store) => {
            let checks = check_lines(repo, &store, &config.checks, &snapshot)?;
            Ok((checks, store.records()?))
        }
        None => Ok((never_run(&config.checks), Vec::new())),
    });
    let (checks, records) = stored.unwrap_or_else(|error| {
        warnings.insert(0, format!("saved results and records not shown: {error:#}"));
        (never_run(&config.checks), Vec::new())
    });
    let open = |kind: Kind| -> Vec<RecordLine> {
        records
            .iter()
            .filter(|record| record.kind == kind && record.is_open())
            .map(record_line)
            .collect()
    };
    Ok(Summary {
        blockers: open(Kind::Blocker),
        decisions: open(Kind::Decision),
        next_steps: open(Kind::NextStep),
        handoff: open(Kind::Handoff).into_iter().next(),
        goal: config.project.goal,
        head: snapshot.head,
        branch: snapshot.branch,
        operation: snapshot.operation,
        files: snapshot.files,
        checks,
        warnings,
        max_chars: config.summary.max_chars,
    })
}

fn record_line(record: &Record) -> RecordLine {
    let text = if record.reason.is_empty() {
        record.text.clone()
    } else {
        format!("{}: {}", record.text.trim_end_matches('.'), record.reason)
    };
    RecordLine {
        id: record.id,
        text,
    }
}

fn never_run(checks: &BTreeMap<String, Check>) -> Vec<CheckLine> {
    let line = |name: &String| CheckLine {
        name: name.clone(),
        result: None,
    };
    checks.keys().map(line).collect()
}

fn check_lines(
    repo: &Repo,
    store: &Store,
    checks: &BTreeMap<String, Check>,
    snapshot: &Snapshot,
) -> Result<Vec<CheckLine>> {
    // Listing every file is only needed to explain a stale or failed result.
    let mut current: Option<BTreeMap<String, String>> = None;
    let mut lines = Vec::new();
    for (name, check) in checks {
        let command = command_hash(check);
        let Some(run) = store.best_run(name, &command, &snapshot.fingerprint)? else {
            lines.push(CheckLine {
                name: name.clone(),
                result: None,
            });
            continue;
        };
        if current.is_none() {
            current = repo.all_files(&repo.work_state(snapshot)?)?;
        }
        let empty = BTreeMap::new();
        let files = current.as_ref().unwrap_or(&empty);
        let freshness = if run.command_hash != command {
            Freshness::CommandChanged
        } else if run.fingerprint == snapshot.fingerprint {
            Freshness::Current
        } else {
            compare(repo, &run, snapshot, files)?
        };
        let detail = if run.note.is_empty() {
            run.detail.clone()
        } else {
            run.note.clone()
        };
        let last_pass = if run.command_hash == command {
            last_pass_note(repo, store, &run, files)?.unwrap_or_default()
        } else {
            String::new()
        };
        lines.push(CheckLine {
            name: name.clone(),
            result: Some(CheckResult {
                status: run.status,
                detail,
                freshness,
                last_pass,
            }),
        });
    }
    Ok(lines)
}

fn compare(
    repo: &Repo,
    run: &Run,
    snapshot: &Snapshot,
    files: &BTreeMap<String, String>,
) -> Result<Freshness> {
    let same = Freshness::SameFiles {
        new_commit: run.state.head != snapshot.head,
    };
    if !run.content_hash.is_empty() && run.content_hash == content_hash(files) {
        return Ok(same);
    }
    Ok(match repo.all_files(&run.state)? {
        Some(before) => match changed_paths(&before, files).len() {
            0 => same,
            files_changed => Freshness::Stale { files_changed },
        },
        None => Freshness::StaleUnknown,
    })
}
