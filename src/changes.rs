//! `baton_changes`: which files changed, and the diff of a chosen path.

use std::collections::BTreeMap;
use std::fs;

use anyhow::{Context, Result, ensure};

use crate::git::{ChangeKind, Repo, Snapshot, changed_paths};
use crate::memory::repo_path;
use crate::redact::{is_secret_file, redact};
use crate::store::Store;
use crate::text::{clean, clean_block, clean_path, shorten};

const MAX_LISTED: usize = 100;
const MAX_DIFF_CHARS: usize = 12_000;
const MAX_READ: u64 = 2 * 1024 * 1024;

struct Row {
    path: String,
    old_path: Option<String>,
    note: &'static str,
    lines: Option<(u64, u64)>,
}

pub fn changes(repo: &Repo, since: Option<&str>, path: Option<&str>) -> Result<String> {
    let path = path.map(|path| repo_path(repo, path)).transpose()?;
    let snapshot = repo.snapshot()?;
    let mut only: Option<Vec<String>> = None;
    let (base, title) = match since.map(str::trim) {
        None | Some("") => (
            snapshot.head.clone(),
            "Uncommitted changes, with lines added and removed since HEAD".to_string(),
        ),
        Some("last_handoff") => {
            let handoff = match Store::open_existing(repo)? {
                Some(store) => store.last_handoff()?,
                None => None,
            };
            let (id, state) = handoff.context(
                "no handoff has been recorded yet; leave out `since` to see uncommitted changes",
            )?;
            let before = repo.all_files(&state)?.with_context(|| {
                format!(
                    "the commit of handoff #{id} no longer exists, perhaps after a rebase; \
                     leave out `since` or give a commit"
                )
            })?;
            let now = repo.all_files(&repo.work_state(&snapshot)?)?;
            only = Some(changed_paths(&before, &now.context("HEAD has just moved")?));
            let base = match &state.head {
                Some(head) => format!("commit {}", head.get(..7).unwrap_or(head)),
                None => "the empty repo".to_string(),
            };
            let title = format!(
                "Files changed since handoff #{id}. Line counts and diffs compare with {base}, \
                 so they include edits that were uncommitted at the handoff"
            );
            (state.head, title)
        }
        Some(name) => {
            let shown = shorten(&clean(name), 60).0;
            let id = repo.commit_id(name)?.with_context(|| {
                format!(
                    "{shown:?} is not a commit here; give a commit ID, a branch or last_handoff"
                )
            })?;
            let short = id.get(..7).unwrap_or(&id).to_string();
            (Some(id), format!("Files changed since commit {short}"))
        }
    };
    let base = repo.base(base.as_deref())?;
    let mut rows = rows(repo, &snapshot, &base)?;
    if let Some(only) = &only {
        // A file can also have gone back to how it is in the base commit.
        for path in only {
            if !rows.iter().any(|row| &row.path == path) {
                rows.push(Row {
                    path: path.clone(),
                    old_path: None,
                    note: " (now as in that commit)",
                    lines: Some((0, 0)),
                });
            }
        }
        rows.retain(|row| only.contains(&row.path));
    }
    if let Some(path) = &path {
        let folder = format!("{path}/");
        rows.retain(|row| &row.path == path || row.path.starts_with(&folder));
    }
    if rows.is_empty() {
        let place = path.map_or(String::new(), |path| format!(" in {}", clean_path(&path)));
        return Ok(format!("{title}:\nnothing{place}\n"));
    }

    let mut out = format!("{title}:\n");
    for row in rows.iter().take(MAX_LISTED) {
        let lines = match row.lines {
            Some((added, removed)) => format!("+{added} -{removed}"),
            None => "(no line count)".to_string(),
        };
        let old = match &row.old_path {
            Some(old) => format!("{} -> ", clean_path(old)),
            None => String::new(),
        };
        out.push_str(&format!(
            "{old}{} {lines}{}\n",
            clean_path(&row.path),
            row.note
        ));
    }
    if rows.len() > MAX_LISTED {
        out.push_str(&format!(
            "{} more files not listed; give a folder as `path`\n",
            rows.len() - MAX_LISTED
        ));
    }
    if path.is_some() {
        diffs(repo, &rows, &base, &mut out)?;
    }
    Ok(out)
}

fn rows(repo: &Repo, snapshot: &Snapshot, base: &str) -> Result<Vec<Row>> {
    let mut rows: BTreeMap<String, Row> = BTreeMap::new();
    for (path, lines) in repo.line_counts(base)? {
        let path = String::from_utf8_lossy(&path).into_owned();
        rows.insert(
            path.clone(),
            Row {
                path,
                old_path: None,
                note: "",
                lines,
            },
        );
    }
    for file in &snapshot.files {
        let note = match file.kind {
            ChangeKind::Untracked => " (untracked)",
            ChangeKind::Deleted => " (deleted)",
            ChangeKind::Conflicted => " (CONFLICT)",
            _ => "",
        };
        // Untracked files are not in Git's own line counts. Other files that
        // are missing there are the same as in the base commit.
        if file.kind == ChangeKind::Untracked {
            rows.insert(
                file.path.clone(),
                Row {
                    path: file.path.clone(),
                    old_path: None,
                    note,
                    lines: file.lines,
                },
            );
        } else if let Some(row) = rows.get_mut(&file.path) {
            row.note = note;
            row.old_path.clone_from(&file.old_path);
        }
    }
    Ok(rows.into_values().collect())
}

fn diffs(repo: &Repo, rows: &[Row], base: &str, out: &mut String) -> Result<()> {
    let mut left = MAX_DIFF_CHARS;
    for (index, row) in rows.iter().enumerate() {
        if left == 0 {
            let hidden = rows.len() - index;
            out.push_str(&format!(
                "\n[diffs of {hidden} more files not shown; give one of them as `path`]\n"
            ));
            break;
        }
        out.push_str(&format!("\n--- {}\n", clean_path(&row.path)));
        // Also after renaming, so that `.env` cannot be shown as `notes.txt`.
        let secret =
            is_secret_file(&row.path) || row.old_path.as_deref().is_some_and(is_secret_file);
        if secret {
            out.push_str("[content not shown: this kind of file often holds secrets]\n");
            continue;
        }
        let diff = if row.note == " (untracked)" {
            untracked(repo, &row.path)?
        } else {
            let bytes = repo.diff(base, &row.path, MAX_READ)?;
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let diff = redact(&clean_block(&diff));
        let total = diff.chars().count();
        let shown: String = diff.chars().take(left).collect();
        out.push_str(&shown);
        if !shown.ends_with('\n') {
            out.push('\n');
        }
        if total > left {
            out.push_str(&format!(
                "[DIFF CUT: {left} of {total} characters shown; read the file for the rest]\n"
            ));
        }
        left = left.saturating_sub(total);
    }
    Ok(())
}

/// Shows a new file as added lines. Links are described, never followed.
fn untracked(repo: &Repo, path: &str) -> Result<String> {
    use std::io::Read;
    let full = repo.root().join(path);
    let meta = fs::symlink_metadata(&full).with_context(|| format!("cannot read {path}"))?;
    if meta.is_symlink() {
        let target = fs::read_link(&full)?;
        return Ok(format!("new symlink to {}\n", target.display()));
    }
    // Checked again, in case a parent folder has just become a link.
    repo_path(repo, path)?;
    ensure!(meta.is_file(), "{path} is not a regular file");
    let mut bytes = Vec::new();
    fs::File::open(&full)?
        .take(MAX_READ)
        .read_to_end(&mut bytes)?;
    if bytes.iter().take(8000).any(|b| *b == 0) {
        return Ok("new binary file\n".to_string());
    }
    let text = String::from_utf8_lossy(&bytes);
    Ok(text.lines().map(|line| format!("+{line}\n")).collect())
}
