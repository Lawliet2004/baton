//! Runs configured checks and records what really happened.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::sync::LazyLock;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use regex::Regex;

use crate::config::{Check, Config};
use crate::git::{Repo, Snapshot, changed_paths, content_hash};
use crate::process::{End, find_program, run as run_process};
use crate::redact::redact;
use crate::store::{self, Run, Store};
use crate::summary::CheckStatus;
use crate::text::{clean, clean_block, clean_path, shorten, tail};
use crate::trust::{TrustStore, command_hash, describe};

const LOCK_WAIT: Duration = Duration::from_secs(5);
/// How much of the output to store.
const STORED_LINES: usize = 60;
const STORED_CHARS: usize = 6000;

pub struct Options<'a> {
    pub trust: &'a TrustStore,
    /// Set from elsewhere to stop the running check.
    pub cancel: &'a AtomicBool,
    /// Non-ignored paths that the watcher saw change since a moment. This can
    /// reveal an edit that was undone before the check ended.
    pub touched: Option<&'a dyn Fn(Instant) -> Vec<String>>,
}

/// Runs the named checks, or all of them, and stores each result.
pub fn run(repo: &Repo, names: &[String], options: &Options) -> Result<Vec<Run>> {
    // Loaded once: what was approved is exactly what runs.
    let config = Config::load(repo.root())?
        .context("there is no baton.toml; ask the user to run `baton init` in a terminal")?;
    let checks = select(&config, names)?;
    ensure!(
        options.trust.is_trusted(repo, &config)?,
        "the checks in baton.toml are new or have changed, and the user has not approved them. \
         Ask the user to run `baton trust` in a terminal; no check was run"
    );
    let mut store = Store::open(repo)?;

    // The operating system drops this lock when the process ends, even after
    // a crash, so it can never be left behind.
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(store::folder(repo)?.join("verify.lock"))
        .context("cannot open .baton/verify.lock")?;
    let started = Instant::now();
    while let Err(error) = lock.try_lock() {
        if let std::fs::TryLockError::Error(error) = error {
            return Err(error).context("cannot lock .baton/verify.lock");
        }
        ensure!(
            started.elapsed() < LOCK_WAIT,
            "another verification is running in this repo; wait for it to finish, then try again"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    let mut runs = Vec::new();
    for (name, check) in checks {
        let run = run_check(repo, name, check, options)?;
        store.add_run(&run)?;
        runs.push(run);
    }
    Ok(runs)
}

fn select<'a>(config: &'a Config, names: &[String]) -> Result<Vec<(&'a String, &'a Check)>> {
    let known: Vec<&str> = config.checks.keys().map(String::as_str).collect();
    ensure!(
        !known.is_empty(),
        "baton.toml has no checks; add a [checks.<name>] section"
    );
    for name in names {
        ensure!(
            config.checks.contains_key(name),
            "there is no check named {:?}. Configured checks: {}",
            shorten(&clean(name), 60).0,
            known.join(", ")
        );
    }
    let wanted = |name: &String| names.is_empty() || names.contains(name);
    Ok(config.checks.iter().filter(|(n, _)| wanted(n)).collect())
}

fn run_check(repo: &Repo, name: &str, check: &Check, options: &Options) -> Result<Run> {
    let before = repo.snapshot()?;
    let state = repo.work_state(&before)?;
    let content_hash = repo
        .all_files(&state)?
        .map(|files| content_hash(&files))
        .unwrap_or_default();
    let mut run = Run {
        name: name.to_string(),
        command_hash: command_hash(check),
        status: CheckStatus::CouldNotRun,
        exit_code: None,
        duration_ms: 0,
        fingerprint: before.fingerprint.clone(),
        content_hash,
        state,
        note: String::new(),
        detail: String::new(),
        output: String::new(),
    };

    let Some(program) = find_program(&check.command[0], repo.root()) else {
        run.detail = format!(
            "program {} was not found or is not executable",
            describe(&check.command[..1])
        );
        return Ok(run);
    };
    let started = Instant::now();
    let timeout = Duration::from_secs(check.timeout_seconds);
    let args = &check.command[1..];
    let finished = match run_process(&program, args, repo.root(), timeout, options.cancel) {
        Ok(finished) => finished,
        Err(error) => {
            run.detail = format!("{error:#}");
            return Ok(run);
        }
    };
    run.duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);

    // Redact first, so that cutting cannot split a token and hide it.
    let output = redact(&clean_block(&String::from_utf8_lossy(&finished.output)));
    run.output = tail(&output, STORED_LINES, STORED_CHARS).0;
    match finished.end {
        End::Cancelled => bail!("the check {name} was cancelled; nothing was recorded for it"),
        End::TimedOut => {
            run.status = CheckStatus::TimedOut;
            run.detail = format!("stopped after {} s", check.timeout_seconds);
        }
        End::Exited(status) => {
            run.exit_code = status.code();
            run.detail = useful_lines(&output);
            if !status.success() {
                run.status = CheckStatus::Failed;
                if status.code().is_none() {
                    run.note = format!("ended by a signal ({status})");
                }
            } else if no_tests_ran(&output) {
                run.status = CheckStatus::Inconclusive;
                run.note = "the command succeeded, but ran zero tests".to_string();
                run.detail.clear();
            } else {
                run.status = CheckStatus::Passed;
                run.detail.clear();
            }
        }
    }

    let after = repo.snapshot()?;
    if after.fingerprint != before.fingerprint {
        // A timeout stays a timeout: it says nothing about the code anyway.
        if run.status != CheckStatus::TimedOut {
            run.status = CheckStatus::Inconclusive;
        }
        run.note = format!(
            "the code changed during the run: {}",
            describe_changes(repo, &run, &after)?
        );
    } else if let Some(touched) = options.touched {
        let paths = touched(started);
        if !paths.is_empty() {
            let note = format!("edited and restored during the run: {}", list(&paths));
            run.note = [run.note.as_str(), &note]
                .iter()
                .filter(|part| !part.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join("; ");
        }
    }
    Ok(run)
}

fn describe_changes(repo: &Repo, run: &Run, after: &Snapshot) -> Result<String> {
    let after = repo.work_state(after)?;
    Ok(
        match (repo.all_files(&run.state)?, repo.all_files(&after)?) {
            (Some(before), Some(after)) => {
                let paths = changed_paths(&before, &after);
                if paths.is_empty() {
                    "a commit or the staging area".to_string()
                } else {
                    list(&paths)
                }
            }
            _ => "files unknown".to_string(),
        },
    )
}

/// Up to five paths, then a count.
pub fn list(paths: &[String]) -> String {
    let mut shown: Vec<String> = paths.iter().take(5).map(|p| clean_path(p)).collect();
    if paths.len() > shown.len() {
        shown.push(format!("{} more", paths.len() - shown.len()));
    }
    shown.join(", ")
}

fn patterns(sources: &[&str]) -> Vec<Regex> {
    // Every pattern is compiled by a test, so none is silently missing.
    sources.iter().filter_map(|s| Regex::new(s).ok()).collect()
}

const ZERO: [&str; 9] = [
    r"(?m)^test result: ok\. 0 passed; 0 failed", // cargo test
    r"(?m)^=* ?(?:collected 0 items|no tests ran)", // pytest
    r"(?m)^Ran 0 tests in ",                      // unittest
    r"(?m)^No tests? found",                      // jest
    r"(?m)^\s*No test files found",               // vitest
    r"(?m)^\s*0 passing\b",                       // mocha
    r"(?m)^(?:#|ℹ) tests 0$",                     // node --test
    r"(?m)^No tests ran\.",                       // flutter test
    r"(?m)^\s*Starting 0 tests across ",          // cargo nextest
];
const SOME: [&str; 5] = [
    r"\b[1-9]\d* (?:passed|passing|failed|failing)\b",
    r"(?m)^Ran [1-9]\d* tests? in ",
    r"(?m)^(?:#|ℹ) tests [1-9]",
    r"(?m)^\s*Starting [1-9]\d* tests? across ",
    r"(?m)\+[1-9]\d*(?: [~-]\d+)*: All tests passed", // flutter test
];
/// Lines that name what failed. The first group is the useful part.
const FAILURES: [&str; 7] = [
    r"(?m)^test (.+?) \.\.\. FAILED$",             // cargo test
    r"(?m)^(?:FAILED|ERROR) (\S+::\S.*)$",         // pytest
    r"(?m)^(?:FAIL|ERROR): (\w+ \(.+\))$",         // unittest
    r"(?m)^\s*● (.+ › .+)$",                       // jest
    r"(?m)^\s*(?:not ok \d+ - |✖ )(.+)$",          // TAP, node --test, eslint
    r"(?m)^(error(?:\[E\d+\])?: .+)$",             // rustc, clippy, others
    r"(?m)^\s*(\S+\(\d+,\d+\): error TS\d+: .+)$", // tsc
];

static ZERO_TESTS: LazyLock<Vec<Regex>> = LazyLock::new(|| patterns(&ZERO));
static SOME_TESTS: LazyLock<Vec<Regex>> = LazyLock::new(|| patterns(&SOME));
static FAILURE_LINES: LazyLock<Vec<Regex>> = LazyLock::new(|| patterns(&FAILURES));

/// True only if the output clearly says so. A run with several parts, such as
/// a Cargo workspace, counts as long as any part ran a test.
fn no_tests_ran(output: &str) -> bool {
    ZERO_TESTS.iter().any(|p| p.is_match(output)) && !SOME_TESTS.iter().any(|p| p.is_match(output))
}

/// Names what failed, or falls back to the last line of the output.
fn useful_lines(output: &str) -> String {
    const MAX: usize = 5;
    for pattern in FAILURE_LINES.iter() {
        let mut found: Vec<String> = Vec::new();
        for capture in pattern.captures_iter(output) {
            let line = clean(&capture[1]);
            if !found.contains(&line) {
                found.push(line);
            }
        }
        if !found.is_empty() {
            let extra = found.len().saturating_sub(MAX);
            found.truncate(MAX);
            if extra > 0 {
                found.push(format!("{extra} more"));
            }
            return shorten(&found.join("; "), 600).0;
        }
    }
    let last = output.lines().rev().find(|line| !line.trim().is_empty());
    shorten(&clean(last.unwrap_or("no output")), 300).0
}

/// Where a failing check last passed, and what has changed since.
pub fn last_pass_note(
    repo: &Repo,
    store: &Store,
    run: &Run,
    current: &BTreeMap<String, String>,
) -> Result<Option<String>> {
    if run.status == CheckStatus::Passed {
        return Ok(None);
    }
    let Some(pass) = store.last_pass(&run.name, &run.command_hash)? else {
        return Ok(Some("never recorded as passing".to_string()));
    };
    let changes = match repo.all_files(&pass.state)? {
        Some(files) => {
            let paths = changed_paths(&files, current);
            if paths.is_empty() {
                "no files changed since".to_string()
            } else {
                format!("changed since: {}", list(&paths))
            }
        }
        None => "that commit no longer exists, so changes are unknown".to_string(),
    };
    Ok(Some(format!(
        "last passed at {}; {changes}",
        describe_state(&pass)
    )))
}

fn describe_state(run: &Run) -> String {
    let commit = match &run.state.head {
        Some(head) => head.get(..7).unwrap_or(head).to_string(),
        None => "no commits".to_string(),
    };
    match run.state.dirty.len() {
        0 => commit,
        1 => format!("{commit} + 1 uncommitted file"),
        n => format!("{commit} + {n} uncommitted files"),
    }
}

/// The report for `baton verify` and `baton_verify`.
pub fn report(repo: &Repo, runs: &[Run]) -> Result<String> {
    let store = Store::open(repo)?;
    let snapshot = repo.snapshot()?;
    let current = repo.all_files(&repo.work_state(&snapshot)?)?;
    let mut text = String::new();
    for run in runs {
        let exit = match run.exit_code {
            Some(code) => format!("exit code {code}"),
            None => "no exit code".to_string(),
        };
        text.push_str(&format!(
            "{}: {} (observed; {exit}; {:.1} s; code {}; fingerprint {})\n",
            run.name,
            run.status.label(),
            run.duration_ms as f64 / 1000.0,
            describe_state(run),
            run.fingerprint.get(..12).unwrap_or(&run.fingerprint)
        ));
        if !run.note.is_empty() {
            text.push_str(&format!("  note: {}\n", run.note));
        }
        if !run.detail.is_empty() {
            text.push_str(&format!("  detail: {}\n", run.detail));
        }
        if let Some(current) = &current
            && let Some(note) = last_pass_note(repo, &store, run, current)?
        {
            text.push_str(&format!("  {note}\n"));
        }
        let (lines, chars) = match run.status {
            CheckStatus::Passed => (3, 400),
            _ => (40, 3000),
        };
        let (shown, _) = tail(&run.output, lines, chars);
        if !shown.is_empty() {
            text.push_str("  end of output:\n");
            for line in shown.lines() {
                text.push_str(&format!("  | {line}\n"));
            }
        }
    }
    if runs.iter().all(|run| run.status == CheckStatus::Passed) {
        text.push_str("These checks passed. That proves nothing beyond what they test.\n");
    } else {
        text.push_str("Not everything passed. Do not report success.\n");
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pattern_compiles() {
        assert_eq!(ZERO_TESTS.len(), ZERO.len());
        assert_eq!(SOME_TESTS.len(), SOME.len());
        assert_eq!(FAILURE_LINES.len(), FAILURES.len());
    }

    #[test]
    fn recognises_runs_without_tests() {
        let cargo_none = "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored;";
        let cargo_some = "running 2 tests\ntest result: ok. 2 passed; 0 failed; 0 ignored;";
        assert!(no_tests_ran(cargo_none));
        assert!(!no_tests_ran(cargo_some));
        assert!(!no_tests_ran(&format!("{cargo_none}\n{cargo_some}")));
        assert!(no_tests_ran("===== no tests ran in 0.01s ====="));
        assert!(no_tests_ran("Ran 0 tests in 0.000s\n\nOK"));
        assert!(no_tests_ran("No tests found, exiting with code 0"));
        assert!(no_tests_ran("ℹ tests 0\nℹ pass 0"));
        assert!(!no_tests_ran("Finished `dev` profile"));
        assert!(!no_tests_ran(""));
    }

    #[test]
    fn finds_the_failing_test() {
        let cargo =
            "test a::ok ... ok\ntest parser::handles_decimal ... FAILED\nerror: test failed";
        assert_eq!(useful_lines(cargo), "parser::handles_decimal");
        let pytest = "FAILED tests/test_a.py::test_x - assert 1 == 2\n1 failed in 0.1s";
        assert_eq!(
            useful_lines(pytest),
            "tests/test_a.py::test_x - assert 1 == 2"
        );
        assert_eq!(useful_lines("one\ntwo\n\n"), "two");
        assert_eq!(useful_lines(""), "no output");
    }
}
