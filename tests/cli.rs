mod common;

use std::fs;

use common::{TestRepo, baton_in, stdout};

fn read(repo: &TestRepo, path: &str) -> String {
    fs::read_to_string(repo.path().join(path)).unwrap()
}

#[test]
fn init_writes_only_what_was_confirmed() {
    let repo = TestRepo::new();
    repo.write("Cargo.toml", "[package]\nname = \"x\"\n");
    repo.write(".gitignore", "/target");

    let declined = stdout(&repo.baton(&["init"], "My \"goal\"\nn\nn\n"));
    assert!(declined.contains("Did not write baton.toml"), "{declined}");
    assert!(!repo.path().join("baton.toml").exists());
    assert_eq!(read(&repo, ".gitignore"), "/target");

    // End of input is not consent.
    stdout(&repo.baton(&["init"], ""));
    assert!(!repo.path().join("baton.toml").exists());

    stdout(&repo.baton(&["init"], "My \"goal\"\ny\ny\n"));
    assert_eq!(read(&repo, ".gitignore"), "/target\n.baton/\n");
    let status = stdout(&repo.baton(&["status"], ""));
    assert!(status.contains("GOAL      My \"goal\"\n"), "{status}");
    assert!(status.contains("test  never run"), "{status}");
    assert!(status.contains("lint  never run"), "{status}");

    let config = read(&repo, "baton.toml");
    let again = stdout(&repo.baton(&["init"], "other\ny\ny\n"));
    assert!(again.contains("already exists"), "{again}");
    assert!(again.contains("already ignored"), "{again}");
    assert_eq!(read(&repo, "baton.toml"), config);
    assert_eq!(read(&repo, ".gitignore"), "/target\n.baton/\n");
}

#[test]
fn init_proposes_checks_the_project_really_has() {
    let propose = |files: &[(&str, &str)]| {
        let repo = TestRepo::new();
        for (path, content) in files {
            repo.write(path, content);
        }
        stdout(&repo.baton(&["init"], ""))
    };
    let node = propose(&[
        (
            "package.json",
            r#"{"scripts": {"test": "echo \"Error: no test specified\" && exit 1", "lint": "eslint ."}}"#,
        ),
        ("pnpm-lock.yaml", ""),
    ]);
    assert!(
        node.contains(r#"command = ["pnpm", "run", "lint"]"#),
        "{node}"
    );
    assert!(!node.contains("[checks.test]"), "{node}");

    let python = propose(&[("requirements.txt", "pytest\n")]);
    assert!(python.contains(r#""-m", "pytest"]"#), "{python}");
    let flutter = propose(&[(
        "pubspec.yaml",
        "dependencies:\n  flutter:\n    sdk: flutter\n",
    )]);
    assert!(flutter.contains(r#"["flutter", "test"]"#), "{flutter}");
    let both = propose(&[("Cargo.toml", ""), ("requirements.txt", "pytest\n")]);
    assert!(both.contains("[checks.rust-test]"), "{both}");
    assert!(both.contains("[checks.python-test]"), "{both}");
    let unknown = propose(&[]);
    assert!(unknown.contains("No checks to propose"), "{unknown}");
}

#[test]
fn a_broken_config_is_reported_and_git_state_still_shown() {
    let repo = TestRepo::new();
    repo.write("baton.toml", "[project\n");
    let status = stdout(&repo.baton(&["status"], ""));
    assert!(
        status.contains("WARNING   no goal or checks loaded"),
        "{status}"
    );
    assert!(status.contains("BRANCH    main @ "), "{status}");
}

#[test]
fn outside_a_repo_the_error_says_what_to_do() {
    let dir = tempfile::TempDir::new().unwrap();
    let output = baton_in(dir.path(), &["status"], "");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("not inside a Git repository"), "{error}");
    assert!(error.contains("git init"), "{error}");
}

#[test]
fn five_thousand_real_files_stay_in_the_limit() {
    let repo = TestRepo::new();
    for i in 0..5000 {
        repo.write(&format!("dir{}/file_{i}.txt", i % 50), "x\n");
    }
    let status = stdout(&repo.baton(&["status"], ""));
    assert!(status.chars().count() <= 3200, "{status}");
    assert!(status.contains("5000 files uncommitted"), "{status}");
    assert!(status.contains("4990 more (baton_changes)"), "{status}");
}

#[cfg(unix)]
#[test]
fn symlinked_config_files_are_refused() {
    let outside = tempfile::TempDir::new().unwrap();
    let target = outside.path().join("target");
    fs::write(&target, "secret = 1\n").unwrap();
    let repo = TestRepo::new();
    std::os::unix::fs::symlink(&target, repo.path().join("baton.toml")).unwrap();
    std::os::unix::fs::symlink(&target, repo.path().join(".gitignore")).unwrap();
    let status = stdout(&repo.baton(&["status"], ""));
    assert!(status.contains("must be a regular file"), "{status}");
    assert!(!status.contains("secret"), "{status}");
    assert!(!repo.baton(&["init"], "y\n").status.success());
    assert_eq!(fs::read_to_string(&target).unwrap(), "secret = 1\n");
}
