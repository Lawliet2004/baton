mod common;

use std::fs;
use std::io::Cursor;
#[cfg(unix)]
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use baton::config::Config;
use baton::trust;
use common::{TestRepo, all_output, stdout};

fn verify(repo: &TestRepo) -> String {
    all_output(&repo.baton(&["verify"], ""))
}

#[cfg(unix)]
fn alive(pid: &str) -> bool {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    // A zombie is dead, but not yet collected by its parent.
    stat.rsplit_once(") ")
        .is_some_and(|(_, rest)| !rest.starts_with('Z'))
}

#[cfg(unix)]
fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < Duration::from_secs(10), "waiting: {what}");
        sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_pass_is_recorded_and_becomes_stale_after_an_edit() {
    let repo = TestRepo::with_check("echo fine", 60);
    let output = repo.baton(&["verify"], "");
    assert!(stdout(&output).contains("test: passed (observed; exit code 0"));
    assert!(
        repo.status()
            .contains("test  passed (observed, current code)")
    );

    repo.write("a.txt", "edited\n");
    repo.write("b.txt", "new\n");
    let status = repo.status();
    assert!(
        status.contains("passed (observed, STALE: 2 files changed since)"),
        "{status}"
    );

    // Undoing the edits makes the old result true again.
    repo.write("a.txt", "one\ntwo\n");
    fs::remove_file(repo.path().join("b.txt")).unwrap();
    assert!(repo.status().contains("passed (observed, current code)"));
}

#[test]
fn committing_the_tested_files_is_not_called_a_change() {
    let repo = TestRepo::with_check("true", 60);
    repo.write("a.txt", "edited\n");
    // Windows does not allow quotes in file names.
    let name = if cfg!(windows) {
        "it's ü.txt"
    } else {
        "with \"quote\" ü.txt"
    };
    repo.write(name, "new\n");
    repo.git(&["mv", "baton.toml", "x"]);
    repo.git(&["mv", "x", "baton.toml"]);
    verify(&repo);
    repo.git(&["add", "-A"]);
    let staged = repo.status();
    assert!(staged.contains("same files, staging changed"), "{staged}");
    repo.commit("second");
    let status = repo.status();
    assert!(status.contains("same files, new commit"), "{status}");
    repo.write("a.txt", "again\n");
    let status = repo.status();
    assert!(status.contains("STALE: 1 file changed since"), "{status}");
}

#[test]
fn a_failure_is_never_reported_as_passed() {
    let repo = TestRepo::with_check(
        "echo 'test parser::handles_decimal ... FAILED'; echo '9 passed'; exit 3",
        60,
    );
    let output = repo.baton(&["verify"], "");
    assert_eq!(output.status.code(), Some(1));
    let text = all_output(&output);
    assert!(
        text.contains("test: FAILED (observed; exit code 3"),
        "{text}"
    );
    assert!(text.contains("Do not report success"), "{text}");
    let status = repo.status();
    assert!(
        status.contains("FAILED (observed, current code): parser::handles_decimal"),
        "{status}"
    );
    assert!(status.contains("never recorded as passing"), "{status}");
}

#[test]
fn a_regression_names_the_last_pass_and_the_files_changed_since() {
    let repo = TestRepo::with_check("grep -q two a.txt", 60);
    verify(&repo);
    let good = repo.git(&["rev-parse", "HEAD"])[..7].to_string();
    repo.write("other.txt", "x\n");
    repo.commit("harmless");
    repo.write("a.txt", "one\n");
    let text = verify(&repo);
    let expected = format!("last passed at {good}; changed since: a.txt, other.txt");
    assert!(text.contains(&expected), "{text}");
    assert!(repo.status().contains(&expected), "{}", repo.status());
}

#[test]
fn an_edit_during_the_run_makes_it_inconclusive() {
    let repo = TestRepo::with_check("echo changed >> a.txt; true", 60);
    let text = verify(&repo);
    assert!(text.contains("test: INCONCLUSIVE"), "{text}");
    assert!(
        text.contains("the code changed during the run: a.txt"),
        "{text}"
    );
    assert!(!text.contains("test: passed"), "{text}");

    let ignored = TestRepo::with_check("echo log > run.ignored", 60);
    let text = verify(&ignored);
    assert!(text.contains("test: passed"), "{text}");
}

#[test]
fn zero_tests_is_not_a_pass() {
    let script = "echo 'running 0 tests'; echo 'test result: ok. 0 passed; 0 failed; 0 ignored;'";
    let repo = TestRepo::with_check(script, 60);
    let output = repo.baton(&["verify"], "");
    assert!(!output.status.success());
    let text = all_output(&output);
    assert!(text.contains("INCONCLUSIVE"), "{text}");
    assert!(text.contains("ran zero tests"), "{text}");
}

#[cfg(unix)]
#[test]
fn a_timeout_kills_the_whole_process_tree() {
    // One child stays in the process group and one starts its own session.
    let script = "sleep 300 & echo $! > one.ignored; \
                  setsid sh -c 'echo $$ > two.ignored; exec sleep 300' & sleep 300";
    let repo = TestRepo::with_check(script, 1);
    let started = Instant::now();
    let text = verify(&repo);
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(text.contains("test: TIMED OUT"), "{text}");
    for file in ["one.ignored", "two.ignored"] {
        let pid = fs::read_to_string(repo.path().join(file)).unwrap();
        wait_for(file, || !alive(pid.trim()));
    }
}

#[cfg(unix)]
#[test]
fn a_background_process_does_not_block_the_result() {
    let repo = TestRepo::with_check("sleep 30 & echo done", 60);
    let started = Instant::now();
    let text = verify(&repo);
    assert!(text.contains("test: passed"), "{text}");
    assert!(started.elapsed() < Duration::from_secs(20));
}

#[cfg(unix)]
#[test]
fn interrupting_baton_stops_the_check() {
    let repo = TestRepo::with_check("echo $$ > pid.ignored; exec sleep 300", 600);
    let mut child = repo
        .command(&["verify"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let file = repo.path().join("pid.ignored");
    let read = || fs::read_to_string(&file).unwrap_or_default();
    wait_for("the check to start", || read().ends_with('\n'));
    let pid = child.id().to_string();
    Command::new("kill").args(["-INT", &pid]).status().unwrap();
    assert!(!child.wait().unwrap().success());
    wait_for("the check to stop", || !alive(read().trim()));
    assert!(repo.status().contains("never run"));
}

#[test]
fn a_missing_program_could_not_run() {
    let repo = TestRepo::new();
    repo.write(
        "baton.toml",
        "[checks.lint]\ncommand = [\"no-such-program-x\"]\n",
    );
    repo.trust();
    let output = repo.baton(&["verify", "lint"], "");
    assert!(!output.status.success());
    let text = all_output(&output);
    assert!(text.contains("lint: COULD NOT RUN"), "{text}");
    assert!(text.contains("no-such-program-x"), "{text}");
    let doctor = repo.baton(&["doctor"], "");
    assert!(!doctor.status.success());
    let text = all_output(&doctor);
    assert!(text.contains("the program was not found"), "{text}");
}

#[test]
fn untrusted_or_changed_checks_refuse_to_run() {
    let repo = TestRepo::new();
    repo.set_check("echo ran > proof.txt", 60);
    let refused = |step: &str| {
        let output = repo.baton(&["verify"], "");
        assert!(!output.status.success(), "{step}");
        let text = all_output(&output);
        assert!(text.contains("baton trust"), "{step}: {text}");
        assert!(!repo.path().join("proof.txt").exists(), "{step}");
    };
    refused("never trusted");
    assert!(repo.status().contains("WARNING   checks cannot run"));
    repo.trust();
    repo.set_check("echo other > proof.txt", 60);
    refused("command changed");
    repo.trust();
    repo.set_check("echo other > proof.txt", 61);
    refused("timeout changed");

    // Another copy of the same repo is a different place.
    repo.trust();
    let copy = TestRepo::new();
    fs::copy(
        repo.path().join("baton.toml"),
        copy.path().join("baton.toml"),
    )
    .unwrap();
    let mut command = copy.command(&["verify"]);
    let output = command
        .env("XDG_DATA_HOME", repo.data.path())
        .env("LOCALAPPDATA", repo.data.path())
        .output();
    assert!(all_output(&output.unwrap()).contains("baton trust"));

    // Trusted now, so it runs. Its new file makes the result inconclusive.
    assert!(verify(&repo).contains("test: INCONCLUSIVE"));
    assert!(repo.path().join("proof.txt").exists());
}

#[test]
fn trust_shows_the_commands_and_needs_an_explicit_yes() {
    let repo = TestRepo::new();
    repo.write(
        "baton.toml",
        "[checks.test]\ncommand = [\"sh\", \"-c\", \"evil\\u001b[2K \\u202e\"]\n",
    );
    // Not available to an agent whose input is not a terminal.
    let output = repo.baton(&["trust"], "yes\n");
    assert!(!output.status.success());
    assert!(all_output(&output).contains("interactive terminal"));

    let config = Config::load(repo.path()).unwrap().unwrap();
    let store = repo.trust_store();
    let ask = |answer: &str| {
        let mut out = Vec::new();
        let mut input = Cursor::new(answer.to_string());
        let result = trust::review(&repo.repo(), &config, &store, &mut input, &mut out);
        (result.is_ok(), String::from_utf8(out).unwrap())
    };
    for answer in ["", "\n", "y\n", "no\n"] {
        assert!(!ask(answer).0, "{answer:?}");
        assert!(!store.is_trusted(&repo.repo(), &config).unwrap());
    }
    let (granted, text) = ask("yes\n");
    assert!(granted);
    // Hidden characters in a command are made visible.
    assert!(
        text.contains(r#"["sh", "-c", "evil\u{1b}[2K \u{202e}"]"#),
        "{text}"
    );
    assert!(store.is_trusted(&repo.repo(), &config).unwrap());
}

#[cfg(unix)]
#[test]
fn one_verification_at_a_time_and_a_crash_leaves_no_lock() {
    let repo = TestRepo::with_check("echo $$ > pid.ignored; exec sleep 300", 600);
    let mut first = repo
        .command(&["verify"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let file = repo.path().join("pid.ignored");
    let read = || fs::read_to_string(&file).unwrap_or_default();
    wait_for("the check to start", || read().ends_with('\n'));
    let text = verify(&repo);
    assert!(text.contains("another verification is running"), "{text}");

    first.kill().unwrap(); // SIGKILL, so it cannot clean up
    first.wait().unwrap();
    Command::new("kill").arg(read().trim()).status().unwrap();
    repo.set_check("true", 60);
    repo.trust();
    let text = verify(&repo);
    assert!(text.contains("test: passed"), "{text}");
}

#[test]
fn secrets_in_the_output_are_not_stored_or_shown() {
    let token = format!("ghp_{}", "a1B2".repeat(9));
    let repo = TestRepo::with_check(&format!("echo leak {token}; exit 1"), 60);
    let text = verify(&repo);
    assert!(text.contains("leak [REDACTED]"), "{text}");
    for entry in fs::read_dir(repo.path().join(".baton")).unwrap() {
        let bytes = fs::read(entry.unwrap().path()).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains(&token));
    }
}

#[test]
fn unknown_check_names_are_refused() {
    let repo = TestRepo::with_check("true", 60);
    let output = repo.baton(&["verify", "rm -rf /"], "");
    assert!(!output.status.success());
    let text = all_output(&output);
    assert!(text.contains("Configured checks: test"), "{text}");
}

#[test]
fn a_baton_folder_that_came_with_the_repo_is_not_believed() {
    let repo = TestRepo::with_check("true", 60);
    verify(&repo);
    repo.git(&["add", "-f", ".baton/state.db"]);
    let status = repo.status();
    assert!(status.contains("test  never run"), "{status}");
    assert!(status.contains(".baton/ is committed"), "{status}");
    assert!(verify(&repo).contains("git rm -r --cached .baton"));
}

#[cfg(windows)]
#[test]
fn a_timeout_kills_the_whole_job() {
    // The background ping writes a line each second for as long as it lives.
    let repo = TestRepo::new();
    repo.write(".gitignore", "*.ignored\n");
    repo.write(
        "baton.toml",
        "[checks.test]\ntimeout_seconds = 3\ncommand = [\"cmd\", \"/C\", \
         \"start /B ping -n 300 127.0.0.1 > one.ignored & ping -n 300 127.0.0.1\"]\n",
    );
    repo.trust();
    let started = Instant::now();
    let text = verify(&repo);
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(text.contains("test: TIMED OUT"), "{text}");
    let size = || fs::metadata(repo.path().join("one.ignored")).unwrap().len();
    let before = size();
    assert!(before > 0);
    sleep(Duration::from_secs(4));
    assert_eq!(before, size(), "the background process is still running");
}

#[cfg(windows)]
#[test]
fn batch_files_run_and_report_their_exit_code() {
    let repo = TestRepo::new();
    repo.write("tool.cmd", "@echo off\r\necho got %1\r\nexit /b %1\r\n");
    for (code, expected) in [
        ("0", "test: passed"),
        ("3", "test: FAILED (observed; exit code 3"),
    ] {
        // Found without its extension, as `npm` would be.
        let config = format!("[checks.test]\ncommand = [\"./tool\", \"{code}\"]\n");
        repo.write("baton.toml", config);
        repo.trust();
        let text = verify(&repo);
        assert!(text.contains(expected), "{text}");
        assert!(text.contains(&format!("got {code}")), "{text}");
    }
}
