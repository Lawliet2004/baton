mod common;

use std::fs;

use baton::git::{ChangeKind, ChangedFile, Repo};
use common::TestRepo;

fn file<'a>(files: &'a [ChangedFile], path: &str) -> &'a ChangedFile {
    files
        .iter()
        .find(|f| f.path == path)
        .unwrap_or_else(|| panic!("{path} not in {files:?}"))
}

#[test]
fn fingerprint_is_stable_and_follows_every_kind_of_edit() {
    let repo = TestRepo::new();
    let clean = repo.fingerprint();
    assert_eq!(clean, repo.fingerprint());

    repo.write("a.txt", "one\nTWO\n");
    let unstaged = repo.fingerprint();
    repo.write("a.txt", "one\n2\n");
    let unstaged_again = repo.fingerprint();
    repo.git(&["add", "a.txt"]);
    let staged = repo.fingerprint();
    repo.write("new.txt", "x");
    let untracked = repo.fingerprint();
    repo.write("new.txt", "y");
    let untracked_edited = repo.fingerprint();
    fs::rename(repo.path().join("new.txt"), repo.path().join("moved.txt")).unwrap();
    let untracked_moved = repo.fingerprint();
    repo.commit("second");
    let committed = repo.fingerprint();

    let all = [
        clean,
        unstaged,
        unstaged_again,
        staged,
        untracked,
        untracked_edited,
        untracked_moved,
        committed,
    ];
    let unique: std::collections::HashSet<_> = all.iter().collect();
    assert_eq!(unique.len(), all.len(), "{all:?}");
}

#[test]
fn staged_content_counts_even_when_the_working_tree_is_the_same() {
    let repo = TestRepo::new();
    repo.write("a.txt", "staged one\n");
    repo.git(&["add", "a.txt"]);
    repo.write("a.txt", "final\n");
    let first = repo.fingerprint();
    repo.write("a.txt", "staged two\n");
    repo.git(&["add", "a.txt"]);
    repo.write("a.txt", "final\n");
    assert_ne!(first, repo.fingerprint());
}

#[test]
fn undoing_an_edit_restores_the_fingerprint() {
    let repo = TestRepo::new();
    let before = repo.fingerprint();
    repo.write("a.txt", "changed\n");
    assert_ne!(before, repo.fingerprint());
    repo.write("a.txt", "one\ntwo\n");
    assert_eq!(before, repo.fingerprint());
}

#[test]
fn ignored_files_and_the_baton_folder_do_not_count() {
    let repo = TestRepo::new();
    repo.write(".gitignore", "*.log\n");
    repo.commit("ignore logs");
    let before = repo.fingerprint();
    repo.write("debug.log", "noise");
    repo.write(".baton/state.db", "not ignored by Git here");
    let after = repo.snapshot();
    assert_eq!(before, after.fingerprint);
    assert!(after.files.is_empty(), "{:?}", after.files);
}

#[test]
fn snapshot_leaves_the_index_untouched() {
    let repo = TestRepo::new();
    repo.write("a.txt", "one\nthree\n");
    let index = repo.path().join(".git/index");
    let before = fs::read(&index).unwrap();
    repo.snapshot();
    assert_eq!(before, fs::read(&index).unwrap());
}

#[test]
fn counts_lines_for_tracked_and_untracked_files() {
    let repo = TestRepo::new();
    repo.write("a.txt", "one\nTWO\nthree\n");
    repo.write("new.txt", "1\n2\n3");
    let files = repo.snapshot().files;
    assert_eq!(file(&files, "a.txt").lines, Some((2, 1)));
    assert_eq!(file(&files, "new.txt").lines, Some((3, 0)));
    assert_eq!(file(&files, "new.txt").kind, ChangeKind::Untracked);
}

#[test]
fn works_before_the_first_commit() {
    let repo = TestRepo::empty();
    let empty = repo.snapshot();
    assert_eq!(empty.head, None);
    assert_eq!(empty.branch.as_deref(), Some("main"));
    repo.write("staged.txt", "a\nb\n");
    repo.git(&["add", "staged.txt"]);
    repo.write("loose.txt", "a\n");
    let after = repo.snapshot();
    assert_ne!(empty.fingerprint, after.fingerprint);
    assert_eq!(file(&after.files, "staged.txt").lines, Some((2, 0)));
    assert_eq!(file(&after.files, "staged.txt").kind, ChangeKind::Added);
    assert_eq!(file(&after.files, "loose.txt").lines, Some((1, 0)));
}

#[test]
fn reports_detached_head() {
    let repo = TestRepo::new();
    repo.git(&["checkout", "-q", "--detach"]);
    let snapshot = repo.snapshot();
    assert_eq!(snapshot.branch, None);
    assert!(snapshot.head.is_some());
}

#[test]
fn reports_a_merge_in_progress_with_conflicts() {
    let repo = TestRepo::new();
    repo.git(&["checkout", "-q", "-b", "other"]);
    repo.write("a.txt", "theirs\n");
    repo.commit("theirs");
    repo.git(&["checkout", "-q", "main"]);
    repo.write("a.txt", "ours\n");
    repo.commit("ours");
    assert!(!repo.try_git(&["merge", "other"]).status.success());

    let conflicted = repo.snapshot();
    assert_eq!(conflicted.operation, Some("merge"));
    assert_eq!(conflicted.files.len(), 1);
    let a = file(&conflicted.files, "a.txt");
    assert_eq!(a.kind, ChangeKind::Conflicted);
    assert_ne!(a.lines, Some((0, 0)));

    repo.write("a.txt", "resolved\n");
    assert_ne!(conflicted.fingerprint, repo.fingerprint());
}

#[test]
fn reports_renamed_deleted_and_binary_files() {
    let repo = TestRepo::new();
    repo.write("old name.txt", "1\n2\n3\n4\n5\n6\n");
    repo.write("gone.txt", "x\n");
    repo.write("image.bin", [0u8, 1, 2]);
    repo.commit("more");
    repo.git(&["mv", "old name.txt", "new name.txt"]);
    fs::remove_file(repo.path().join("gone.txt")).unwrap();
    repo.write("image.bin", [0u8, 9]);
    repo.write("loose.bin", [0u8, 7]);

    let files = repo.snapshot().files;
    let renamed = file(&files, "new name.txt");
    assert_eq!(renamed.kind, ChangeKind::Renamed);
    assert_eq!(renamed.old_path.as_deref(), Some("old name.txt"));
    assert_eq!(renamed.lines, Some((0, 0)));
    assert_eq!(file(&files, "gone.txt").kind, ChangeKind::Deleted);
    assert_eq!(file(&files, "gone.txt").lines, Some((0, 1)));
    assert_eq!(file(&files, "image.bin").lines, None);
    assert_eq!(file(&files, "loose.bin").lines, None);
}

#[test]
fn handles_spaces_and_non_english_paths() {
    let repo = TestRepo::new();
    let names = [
        "my notes/two words.txt",
        "ভাষা/ফাইল.txt",
        "日本語 テキスト.txt",
    ];
    for name in names {
        repo.write(name, "x\n");
    }
    let untracked = repo.snapshot();
    repo.git(&["add", "-A"]);
    let staged = repo.snapshot();
    for name in names {
        assert_eq!(file(&untracked.files, name).lines, Some((1, 0)));
        assert_eq!(file(&staged.files, name).lines, Some((1, 0)));
    }
    repo.write(names[1], "y\n");
    assert_ne!(staged.fingerprint, repo.fingerprint());
}

#[test]
fn a_file_removed_from_the_index_but_kept_on_disk_is_one_row() {
    let repo = TestRepo::new();
    repo.git(&["rm", "-q", "--cached", "a.txt"]);
    let files = repo.snapshot().files;
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].lines, Some((2, 2)));
}

#[test]
fn an_embedded_repo_is_flagged_as_not_covered() {
    let repo = TestRepo::new();
    let inner = repo.path().join("inner");
    fs::create_dir(&inner).unwrap();
    repo.git(&["init", "-q", "inner"]);
    repo.git(&[
        "-C",
        "inner",
        "-c",
        "user.name=T",
        "-c",
        "user.email=t@example.com",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "x",
    ]);
    let snapshot = repo.snapshot();
    assert_eq!(snapshot.warnings.len(), 1, "{:?}", snapshot.warnings);
}

#[test]
fn edits_inside_a_submodule_change_the_fingerprint() {
    let library = TestRepo::new();
    let repo = TestRepo::new();
    let source = library.path().to_str().unwrap();
    repo.git(&[
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        "-q",
        source,
        "lib",
    ]);
    repo.commit("add submodule");
    let clean = repo.fingerprint();
    repo.write("lib/a.txt", "edit one\n");
    let first = repo.fingerprint();
    repo.write("lib/a.txt", "edit two\n");
    let second = repo.fingerprint();
    assert_ne!(clean, first);
    assert_ne!(first, second);
}

#[cfg(unix)]
#[test]
fn symlinks_are_hashed_as_links_and_never_followed() {
    use std::os::unix::fs::symlink;
    let outside = tempfile::TempDir::new().unwrap();
    let secret = outside.path().join("secret");
    fs::write(&secret, "one").unwrap();
    let repo = TestRepo::new();
    symlink(&secret, repo.path().join("link")).unwrap();
    let before = repo.fingerprint();
    fs::write(&secret, "two").unwrap();
    assert_eq!(before, repo.fingerprint());

    // A tracked folder replaced by a link to a folder outside the repo.
    repo.write("dir/f.txt", "tracked\n");
    repo.commit("dir");
    fs::remove_dir_all(repo.path().join("dir")).unwrap();
    symlink(outside.path(), repo.path().join("dir")).unwrap();
    fs::write(outside.path().join("f.txt"), "outside one").unwrap();
    let before = repo.fingerprint();
    fs::write(outside.path().join("f.txt"), "outside two").unwrap();
    assert_eq!(before, repo.fingerprint());
}

#[cfg(unix)]
#[test]
fn an_unreadable_file_gives_a_warning_instead_of_an_error() {
    use std::os::unix::fs::PermissionsExt;
    let repo = TestRepo::new();
    repo.write("locked.txt", "x");
    let path = repo.path().join("locked.txt");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&path).is_ok() {
        panic!("this test must not run as root, because root can read every file");
    }
    assert_eq!(repo.snapshot().warnings.len(), 1);
}

#[test]
fn finds_the_root_from_a_subfolder_and_rejects_other_places() {
    let repo = TestRepo::new();
    repo.write("deep/er/x.txt", "x\n");
    let nested = Repo::discover(&repo.path().join("deep/er")).unwrap();
    assert_eq!(nested.snapshot().unwrap().fingerprint, repo.fingerprint());

    let plain = tempfile::TempDir::new().unwrap();
    let error = Repo::discover(plain.path()).unwrap_err().to_string();
    assert!(error.contains("not inside a Git repository"), "{error}");

    let bare = tempfile::TempDir::new().unwrap();
    repo.git(&["init", "-q", "--bare", bare.path().to_str().unwrap()]);
    let error = Repo::discover(bare.path()).unwrap_err().to_string();
    assert!(error.contains("bare repository"), "{error}");
}
