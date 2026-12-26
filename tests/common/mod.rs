//! A throwaway Git repo, isolated from the user's Git configuration.
#![allow(dead_code)] // each test binary uses a different part

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use baton::config::Config;
use baton::git::{Repo, Snapshot};
use baton::trust::TrustStore;
use tempfile::TempDir;

pub struct TestRepo {
    pub dir: TempDir,
    /// Stands in for the user's data folder, where trust is stored.
    pub data: TempDir,
}

impl TestRepo {
    pub fn empty() -> Self {
        let repo = Self {
            dir: TempDir::new().unwrap(),
            data: TempDir::new().unwrap(),
        };
        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["config", "user.name", "Test"]);
        repo.git(&["config", "user.email", "test@example.com"]);
        repo.git(&["config", "commit.gpgsign", "false"]);
        repo.git(&["config", "core.autocrlf", "false"]);
        repo
    }

    /// Has one commit containing `a.txt`.
    pub fn new() -> Self {
        let repo = Self::empty();
        repo.write("a.txt", "one\ntwo\n");
        repo.commit("first");
        repo
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn write(&self, path: &str, content: impl AsRef<[u8]>) {
        let path = self.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    pub fn try_git(&self, args: &[&str]) -> Output {
        Command::new("git")
            .current_dir(self.path())
            .env("GIT_CONFIG_GLOBAL", self.path().join(".git/no-global"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap()
    }

    pub fn git(&self, args: &[&str]) -> String {
        let output = self.try_git(args);
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    pub fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
    }

    pub fn snapshot(&self) -> Snapshot {
        Repo::discover(self.path()).unwrap().snapshot().unwrap()
    }

    pub fn fingerprint(&self) -> String {
        self.snapshot().fingerprint
    }

    pub fn baton(&self, args: &[&str], stdin: &str) -> Output {
        run(self.command(args), stdin)
    }

    /// The `baton` program, set up to use this repo and its data folder.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_baton"));
        command
            .current_dir(self.path())
            .env("XDG_DATA_HOME", self.data.path())
            .env("LOCALAPPDATA", self.data.path())
            .env_remove("CLAUDE_PROJECT_DIR")
            .args(args);
        command
    }

    pub fn repo(&self) -> Repo {
        Repo::discover(self.path()).unwrap()
    }

    pub fn trust_store(&self) -> TrustStore {
        TrustStore::at(self.data.path().join("baton"))
    }

    /// Approves the current checks, as `baton trust` would.
    pub fn trust(&self) {
        let config = Config::load(self.path()).unwrap().unwrap();
        self.trust_store().grant(&self.repo(), &config).unwrap();
    }

    /// Commits a baton.toml whose check `test` runs this shell script. On
    /// Windows, `sh` comes with Git and must be on the PATH.
    pub fn with_check(script: &str, timeout: u64) -> Self {
        let repo = Self::new();
        repo.set_check(script, timeout);
        repo.write(".gitignore", ".baton/\n*.ignored\n");
        repo.commit("configure");
        repo.trust();
        repo
    }

    pub fn set_check(&self, script: &str, timeout: u64) {
        let config = format!(
            "[project]\ngoal = \"demo\"\n[checks.test]\n\
             command = [\"sh\", \"-c\", '''{script}''']\ntimeout_seconds = {timeout}\n"
        );
        self.write("baton.toml", config);
    }

    pub fn status(&self) -> String {
        stdout(&self.baton(&["status"], ""))
    }
}

pub fn baton_in(dir: &Path, args: &[&str], stdin: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_baton"));
    command.current_dir(dir).args(args);
    run(command, stdin)
}

fn run(mut command: Command, stdin: &str) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The command may exit without reading its input.
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    child.wait_with_output().unwrap()
}

pub fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "baton failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

/// Everything the command printed, whether or not it succeeded.
pub fn all_output(output: &Output) -> String {
    let mut text = String::from_utf8(output.stdout.clone()).unwrap();
    text.push_str(&String::from_utf8(output.stderr.clone()).unwrap());
    text
}
