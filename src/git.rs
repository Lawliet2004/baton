//! Reads repository state by running the `git` program.
//!
//! Baton only runs read-only Git commands and sets `GIT_OPTIONAL_LOCKS=0`, so
//! even the index's cached timestamps are left untouched.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Limits a command to everything except Baton's own folder.
const NOT_BATON: [&str; 3] = ["--", ".", ":(top,exclude).baton"];

/// Variables that would redirect Git to another repo, index or pathspec mode,
/// for example when Baton is started from inside a Git hook.
const REDIRECTING_VARS: [&str; 18] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_GLOB_PATHSPECS",
    "GIT_GRAFT_FILE",
    "GIT_ICASE_PATHSPECS",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_LITERAL_PATHSPECS",
    "GIT_NAMESPACE",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

#[derive(Debug, Clone)]
pub struct Repo {
    root: PathBuf,
    git_dir: PathBuf,
}

/// The repo at one moment.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// `None` before the first commit.
    pub head: Option<String>,
    /// `None` when HEAD is detached.
    pub branch: Option<String>,
    /// For example `merge`, while one is in progress.
    pub operation: Option<&'static str>,
    pub files: Vec<ChangedFile>,
    pub fingerprint: String,
    /// Reasons the fingerprint may miss a change.
    pub warnings: Vec<String>,
    entries: Vec<Entry>,
    contents: Vec<Content>,
}

/// What is in the working tree, compactly: the commit plus every path that
/// may differ from it. Values are a file mode and a Git blob ID, so an edit
/// can still be recognised after it has been committed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkState {
    pub head: Option<String>,
    pub dirty: BTreeMap<String, String>,
}

const ABSENT: &str = "absent";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    Untracked,
    Conflicted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    /// Relative to the root. Invalid UTF-8 is replaced, so use it for display only.
    pub path: String,
    pub old_path: Option<String>,
    pub kind: ChangeKind,
    /// Lines added and removed compared with HEAD. `None` for binary files,
    /// submodules and anything else without lines.
    pub lines: Option<(u64, u64)>,
}

/// One record from `git status --porcelain=v2`.
#[derive(Debug, Clone)]
struct Entry {
    path: Vec<u8>,
    old_path: Option<Vec<u8>>,
    kind: ChangeKind,
    submodule: bool,
    /// The file mode in the working tree. `None` for untracked files, and
    /// `000000` when Git says nothing exists at this path.
    mode: Option<String>,
    /// The status fields that identify the staged state, for the fingerprint.
    identity: Vec<u8>,
}

struct Status {
    head: Option<String>,
    branch: Option<String>,
    entries: Vec<Entry>,
}

#[derive(Debug, Clone)]
struct Content {
    tag: &'static str,
    digest: Vec<u8>,
    lines: Option<u64>,
    executable: bool,
    /// The checked-out commit of a submodule without local changes.
    commit: Option<String>,
}

impl Content {
    fn marker(tag: &'static str) -> Self {
        Self {
            tag,
            digest: Vec::new(),
            lines: None,
            executable: false,
            commit: None,
        }
    }
}

impl Repo {
    /// Finds the repo containing `start`.
    pub fn discover(start: &Path) -> Result<Self> {
        let inside = git(start, ["rev-parse", "--is-inside-work-tree"]).map_err(|e| {
            if format!("{e:#}").contains("not a git repository") {
                anyhow!(
                    "{} is not inside a Git repository. Baton only works in Git repositories; run `git init` first or change folder",
                    start.display()
                )
            } else {
                e
            }
        })?;
        if inside.trim_ascii() != b"true" {
            bail!("this is a bare repository or a .git folder. Run Baton from a working tree");
        }
        Ok(Self {
            root: path_output(start, "--show-toplevel")?,
            git_dir: path_output(start, "--absolute-git-dir")?,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether Git already ignores `.baton/`.
    pub fn ignores_baton_dir(&self) -> Result<bool> {
        let status = command(&self.root)
            .args(["check-ignore", "--quiet", "--no-index", ".baton/state.db"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context(GIT_MISSING)?;
        match status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => bail!("`git check-ignore` failed. Run it in this repo to see why"),
        }
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        let status = self.status()?;
        let mut warnings = Vec::new();
        let mut contents = Vec::with_capacity(status.entries.len());
        for entry in &status.entries {
            contents.push(self.content(entry, &mut warnings)?);
        }
        let fingerprint = fingerprint(status.head.as_deref(), &status.entries, &contents);
        let files = merge_files(
            &status.entries,
            &contents,
            &self.line_counts(&self.base(status.head.as_deref())?)?,
        );
        Ok(Snapshot {
            head: status.head,
            branch: status.branch,
            operation: self.operation(),
            files,
            fingerprint,
            warnings,
            entries: status.entries,
            contents,
        })
    }

    fn status(&self) -> Result<Status> {
        let args = [
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--untracked-files=all",
            "--ignore-submodules=none",
            "--find-renames",
        ];
        parse_status(&git(&self.root, args.iter().chain(&NOT_BATON))?)
    }

    /// The commit to compare with. Before the first commit this is Git's
    /// built-in empty tree, whose ID depends on the repo's hash algorithm.
    pub fn base(&self, head: Option<&str>) -> Result<String> {
        match head {
            Some(head) => Ok(head.to_string()),
            None => {
                let id = git(&self.root, ["hash-object", "-t", "tree", "--stdin"])?;
                Ok(String::from_utf8_lossy(&id).trim().to_string())
            }
        }
    }

    /// Added and removed lines of tracked files, compared with `base`.
    pub fn line_counts(&self, base: &str) -> Result<LineCounts> {
        let args = [
            "diff",
            "--numstat",
            "-z",
            "--find-renames",
            "--no-ext-diff",
            "--no-textconv",
            base,
        ];
        parse_numstat(&git(&self.root, args.iter().chain(&NOT_BATON))?)
    }

    /// Describes the working tree so that it can be compared with later.
    pub fn work_state(&self, snapshot: &Snapshot) -> Result<WorkState> {
        let is_file = |content: &Content| content.tag == "file";
        let mut paths = Vec::new();
        for (entry, content) in snapshot.entries.iter().zip(&snapshot.contents) {
            if is_file(content) {
                c_quote(&mut paths, &entry.path);
            }
        }
        let ids = if paths.is_empty() {
            String::new()
        } else {
            // This applies line-ending rules, as `git add` would.
            let args = ["hash-object", "--stdin-paths"];
            String::from_utf8_lossy(&git_with_input(&self.root, args, &paths)?).into_owned()
        };
        let mut ids = ids.lines();
        let mut dirty = BTreeMap::new();
        for (entry, content) in snapshot.entries.iter().zip(&snapshot.contents) {
            let value = if is_file(content) {
                let id = ids
                    .next()
                    .context("`git hash-object` returned too few lines")?;
                let default = if content.executable {
                    "100755"
                } else {
                    "100644"
                };
                format!("{} {id}", entry.mode.as_deref().unwrap_or(default))
            } else if let Some(commit) = &content.commit {
                format!("160000 {commit}")
            } else if content.tag == "symlink" {
                let target = fs::read_link(self.root.join(os_path(&entry.path)?))?;
                let bytes = target.as_os_str().as_encoded_bytes();
                let id = git_with_input(&self.root, ["hash-object", "--stdin"], bytes)?;
                format!("120000 {}", String::from_utf8_lossy(&id).trim())
            } else if content.tag == ABSENT {
                ABSENT.to_string()
            } else {
                format!("{} {}", content.tag, hex(&content.digest))
            };
            let path = String::from_utf8_lossy(&entry.path).into_owned();
            // A path removed from the index but still on disk has two
            // entries. The one that found something is right.
            if value != ABSENT || !dirty.contains_key(&path) {
                dirty.insert(path, value);
            }
            if let Some(old) = &entry.old_path {
                dirty
                    .entry(String::from_utf8_lossy(old).into_owned())
                    .or_insert_with(|| ABSENT.to_string());
            }
        }
        Ok(WorkState {
            head: snapshot.head.clone(),
            dirty,
        })
    }

    /// Every file in the working tree. `None` if the commit no longer exists,
    /// for example after a rebase and garbage collection.
    pub fn all_files(&self, state: &WorkState) -> Result<Option<BTreeMap<String, String>>> {
        let mut files = BTreeMap::new();
        if let Some(head) = &state.head {
            if self.commit_id(head)?.is_none() {
                return Ok(None);
            }
            let listing = git(&self.root, ["ls-tree", "-r", "-z", head])?;
            for record in listing.split(|b| *b == 0).filter(|r| !r.is_empty()) {
                // "<mode> <type> <id>\t<path>"
                let record = String::from_utf8_lossy(record);
                let parsed = record.split_once('\t').and_then(|(meta, path)| {
                    let mut meta = meta.split(' ');
                    let value = format!("{} {}", meta.next()?, meta.nth(1)?);
                    Some((path.to_string(), value))
                });
                let (path, value) = parsed.context("unexpected `git ls-tree` output")?;
                if !path.starts_with(".baton/") {
                    files.insert(path, value);
                }
            }
        }
        for (path, value) in &state.dirty {
            if value == ABSENT {
                files.remove(path);
            } else {
                files.insert(path.clone(), value.clone());
            }
        }
        Ok(Some(files))
    }

    /// Resolves a commit, tag or branch name. `None` if there is no such commit.
    pub fn commit_id(&self, name: &str) -> Result<Option<String>> {
        let spec = format!("{name}^{{commit}}");
        let args = [
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ];
        let output = command(&self.root)
            .args(args)
            .output()
            .context(GIT_MISSING)?;
        let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok((output.status.success() && !id.is_empty()).then_some(id))
    }

    /// The diff of one tracked path against `base`, reading at most `limit` bytes.
    pub fn diff(&self, base: &str, path: &str, limit: u64) -> Result<Vec<u8>> {
        let literal = format!(":(top,literal){path}");
        let mut child = command(&self.root)
            .args(["diff", "--no-color", "--no-ext-diff", "--no-textconv"])
            .args([base, "--", &literal])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context(GIT_MISSING)?;
        let mut diff = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            stdout.take(limit).read_to_end(&mut diff)?;
        }
        // Closing the pipe ends Git if it still had more to say.
        let status = child.wait()?;
        if diff.is_empty() && !status.success() {
            bail!("`git diff` failed for {path}");
        }
        Ok(diff)
    }

    /// Whether anything in `.baton/` is committed or staged.
    pub fn tracks_baton_dir(&self) -> Result<bool> {
        Ok(!git(&self.root, ["ls-files", "-z", "--", ".baton"])?.is_empty())
    }

    /// Folders that contain files Git does not ignore.
    pub fn folders(&self) -> Result<BTreeSet<PathBuf>> {
        let args = [
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ];
        let listing = git(&self.root, args)?;
        let mut folders = BTreeSet::from([self.root.clone()]);
        for path in listing.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            let mut folder = self.root.join(os_path(path)?);
            while folder.pop() && folders.insert(folder.clone()) {}
        }
        Ok(folders)
    }

    /// Keeps the paths, relative to the root, that Git does not ignore.
    pub fn not_ignored(&self, paths: Vec<String>) -> Result<Vec<String>> {
        if paths.is_empty() {
            return Ok(paths);
        }
        let input = paths.join("\0");
        let args = ["check-ignore", "-z", "--stdin"];
        let output = run_with_input(&self.root, args, input.as_bytes())?;
        // Exit code 1 means that nothing is ignored.
        if !matches!(output.status.code(), Some(0 | 1)) {
            bail!("`git check-ignore` failed");
        }
        let ignored: BTreeSet<String> = output
            .stdout
            .split(|b| *b == 0)
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .collect();
        Ok(paths.into_iter().filter(|p| !ignored.contains(p)).collect())
    }

    fn operation(&self) -> Option<&'static str> {
        [
            ("rebase-merge", "rebase"),
            ("rebase-apply", "rebase"),
            ("MERGE_HEAD", "merge"),
            ("CHERRY_PICK_HEAD", "cherry-pick"),
            ("REVERT_HEAD", "revert"),
            ("BISECT_LOG", "bisect"),
        ]
        .into_iter()
        .find(|(marker, _)| self.git_dir.join(marker).exists())
        .map(|(_, name)| name)
    }

    /// Hashes what is in the working tree for one entry. Symlinks are hashed
    /// as links and never followed.
    fn content(&self, entry: &Entry, warnings: &mut Vec<String>) -> Result<Content> {
        // Reading the path anyway could follow a parent folder that has been
        // replaced by a symlink.
        if entry.mode.as_deref() == Some("000000") {
            return Ok(Content::marker(ABSENT));
        }
        let name = String::from_utf8_lossy(&entry.path).into_owned();
        let path = self.root.join(os_path(&entry.path)?);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Content::marker(ABSENT)),
            Err(e) => return Err(e).with_context(|| format!("cannot read {name}")),
        };
        if meta.is_symlink() {
            let target =
                fs::read_link(&path).with_context(|| format!("cannot read link {name}"))?;
            return Ok(Content {
                digest: Sha256::digest(target.as_os_str().as_encoded_bytes()).to_vec(),
                lines: Some(1),
                ..Content::marker("symlink")
            });
        }
        if meta.is_dir() {
            if entry.submodule && fs::symlink_metadata(path.join(".git")).is_ok() {
                let nested = Repo::discover(&path)?.snapshot()?;
                warnings.extend(nested.warnings);
                return Ok(Content {
                    digest: nested.fingerprint.into_bytes(),
                    commit: nested.head.filter(|_| nested.files.is_empty()),
                    ..Content::marker("submodule")
                });
            }
            if !entry.submodule {
                // Running Git in there would obey that repo's own config,
                // which can name programs to execute.
                warnings.push(format!(
                    "{name} is a separate Git repo; changes inside it are not detected"
                ));
            }
            return Ok(Content::marker("directory"));
        }
        if !meta.is_file() {
            return Ok(Content::marker("special"));
        }
        match hash_file(&path) {
            Ok(content) => Ok(Content {
                executable: is_executable(&meta),
                ..content
            }),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Content::marker(ABSENT)),
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                warnings.push(format!(
                    "{name} is not readable; edits to it are detected by size and time only"
                ));
                Ok(Content {
                    digest: format!("{} {:?}", meta.len(), meta.modified().ok()).into_bytes(),
                    ..Content::marker("unreadable")
                })
            }
            Err(e) => Err(e).with_context(|| format!("cannot read {name}")),
        }
    }
}

const GIT_MISSING: &str = "cannot run `git`. Install Git and make sure it is on your PATH";

fn command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    // An fsmonitor setting can name a program to run and can miss changes.
    command
        .current_dir(dir)
        .args(["-c", "core.fsmonitor=false"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    for var in REDIRECTING_VARS {
        command.env_remove(var);
    }
    command
}

fn git<I>(dir: &Path, args: I) -> Result<Vec<u8>>
where
    I: IntoIterator,
    I::Item: AsRef<OsStr>,
{
    succeed(command(dir).args(args).output().context(GIT_MISSING)?)
}

fn git_with_input<const N: usize>(dir: &Path, args: [&str; N], input: &[u8]) -> Result<Vec<u8>> {
    succeed(run_with_input(dir, args, input)?)
}

fn run_with_input<const N: usize>(dir: &Path, args: [&str; N], input: &[u8]) -> Result<Output> {
    let mut child = command(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context(GIT_MISSING)?;
    let stdin = child.stdin.take();
    std::thread::scope(|scope| {
        // Written from its own thread, because Git may fill its output pipe
        // before it has read everything.
        scope.spawn(move || {
            if let Some(mut stdin) = stdin {
                // If Git exits early, its status and message say why.
                let _ = stdin.write_all(input);
            }
        });
        child.wait_with_output().context(GIT_MISSING)
    })
}

fn succeed(output: Output) -> Result<Vec<u8>> {
    if !output.status.success() {
        bail!(
            "git failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn path_output(dir: &Path, flag: &str) -> Result<PathBuf> {
    let mut out = git(dir, ["rev-parse", flag])?;
    if out.last() == Some(&b'\n') {
        out.pop();
    }
    os_path(&out)
}

#[cfg(unix)]
fn os_path(bytes: &[u8]) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    Ok(PathBuf::from(OsStr::from_bytes(bytes)))
}

#[cfg(not(unix))]
fn os_path(bytes: &[u8]) -> Result<PathBuf> {
    let text = std::str::from_utf8(bytes).context("Git returned a path that is not UTF-8")?;
    Ok(PathBuf::from(text))
}

/// Quotes a path the way `git hash-object --stdin-paths` reads it.
fn c_quote(out: &mut Vec<u8>, path: &[u8]) {
    out.push(b'"');
    for byte in path {
        match byte {
            b'"' | b'\\' => out.extend([b'\\', *byte]),
            b'\n' => out.extend(b"\\n"),
            _ => out.push(*byte),
        }
    }
    out.extend(b"\"\n");
}

#[cfg(unix)]
fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &fs::Metadata) -> bool {
    false
}

/// The paths whose content or mode differs.
pub fn changed_paths(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> Vec<String> {
    let paths: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    paths
        .into_iter()
        .filter(|path| before.get(*path) != after.get(*path))
        .cloned()
        .collect()
}

/// Identifies the files alone, whatever the commit and staging area say.
pub fn content_hash(files: &BTreeMap<String, String>) -> String {
    let mut hasher = Sha256::new();
    for (path, value) in files {
        for field in [path, value] {
            hasher.update((field.len() as u64).to_le_bytes());
            hasher.update(field.as_bytes());
        }
    }
    hex(&hasher.finalize())
}

fn hash_file(path: &Path) -> std::io::Result<Content> {
    /// Git looks this far for a NUL byte when deciding that a file is binary.
    const BINARY_PROBE: usize = 8000;
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let (mut offset, mut newlines, mut last, mut binary) = (0usize, 0u64, b'\n', false);
    loop {
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let chunk = &buffer[..read];
        hasher.update(chunk);
        let probe = BINARY_PROBE.saturating_sub(offset).min(read);
        binary |= chunk[..probe].contains(&0);
        newlines += chunk.iter().filter(|b| **b == b'\n').count() as u64;
        last = chunk[read - 1];
        offset += read;
    }
    Ok(Content {
        digest: hasher.finalize().to_vec(),
        lines: (!binary).then_some(newlines + u64::from(last != b'\n')),
        ..Content::marker("file")
    })
}

/// Hashes HEAD, the staged state and the working tree content of every
/// changed file. Each field is prefixed with its length, so two different
/// states cannot produce the same input.
fn fingerprint(head: Option<&str>, entries: &[Entry], contents: &[Content]) -> String {
    let mut hasher = Sha256::new();
    let mut field = |bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    field(b"baton-fingerprint-v1");
    field(head.unwrap_or("no commits").as_bytes());
    let mut order: Vec<_> = entries.iter().zip(contents).collect();
    order.sort_by(|(a, _), (b, _)| (&a.path, &a.identity).cmp(&(&b.path, &b.identity)));
    for (entry, content) in order {
        field(&entry.path);
        field(entry.old_path.as_deref().unwrap_or_default());
        field(&entry.identity);
        field(content.tag.as_bytes());
        field(&content.digest);
    }
    hex(&hasher.finalize())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn parse_status(output: &[u8]) -> Result<Status> {
    let mut status = Status {
        head: None,
        branch: None,
        entries: Vec::new(),
    };
    let mut records = output.split(|b| *b == 0).filter(|r| !r.is_empty());
    while let Some(record) = records.next() {
        let unexpected = || {
            anyhow!(
                "unexpected `git status` output: {:?}",
                String::from_utf8_lossy(record)
            )
        };
        // Number of space-separated fields, the last of which is the path.
        let count = match record[0] {
            b'#' => {
                let header = String::from_utf8_lossy(record);
                if let Some(oid) = header.strip_prefix("# branch.oid ") {
                    status.head = (oid != "(initial)").then(|| oid.to_string());
                } else if let Some(name) = header.strip_prefix("# branch.head ") {
                    status.branch = (name != "(detached)").then(|| name.to_string());
                }
                continue;
            }
            b'?' => 2,
            b'1' => 9,
            b'2' => 10,
            b'u' => 11,
            _ => return Err(unexpected()),
        };
        let fields: Vec<&[u8]> = record.splitn(count, |b| *b == b' ').collect();
        if fields.len() != count {
            return Err(unexpected());
        }
        let path = fields[count - 1].to_vec();
        if count == 2 {
            status.entries.push(Entry {
                path,
                old_path: None,
                kind: ChangeKind::Untracked,
                submodule: false,
                mode: None,
                identity: b"?".to_vec(),
            });
            continue;
        }
        let xy = fields[1];
        // Fields 1.. hold the status letters, submodule state, modes and
        // object IDs. A rename also has a similarity score, which depends on
        // Git's heuristics rather than on the content, so leave it out.
        let (kind, old_path, identity_end, worktree_mode) = match record[0] {
            b'u' => (ChangeKind::Conflicted, None, 10, fields[6]),
            b'2' => {
                let old = records.next().ok_or_else(unexpected)?.to_vec();
                (ChangeKind::Renamed, Some(old), 8, fields[5])
            }
            _ => (ordinary_kind(xy), None, 8, fields[5]),
        };
        status.entries.push(Entry {
            path,
            old_path,
            kind,
            submodule: fields[2].starts_with(b"S"),
            mode: Some(String::from_utf8_lossy(worktree_mode).into_owned()),
            identity: fields[1..identity_end].join(&b' '),
        });
    }
    Ok(status)
}

fn ordinary_kind(xy: &[u8]) -> ChangeKind {
    match xy {
        // The working tree decides first: "AD" was staged, then deleted.
        [_, b'D'] | [b'D', _] => ChangeKind::Deleted,
        [b'A', _] | [_, b'A'] => ChangeKind::Added,
        _ => ChangeKind::Modified,
    }
}

/// Lines added and removed per path. `None` for binary files.
pub type LineCounts = BTreeMap<Vec<u8>, Option<(u64, u64)>>;

fn parse_numstat(output: &[u8]) -> Result<LineCounts> {
    let mut counts = LineCounts::new();
    let mut records = output.split(|b| *b == 0).filter(|r| !r.is_empty());
    while let Some(record) = records.next() {
        let unexpected = || {
            anyhow!(
                "unexpected `git diff` output: {:?}",
                String::from_utf8_lossy(record)
            )
        };
        let fields: Vec<&[u8]> = record.splitn(3, |b| *b == b'\t').collect();
        let [added, removed, path] = fields[..] else {
            return Err(unexpected());
        };
        let path = if path.is_empty() {
            // A rename puts the old and new paths in the next two records.
            records.next().ok_or_else(unexpected)?;
            records.next().ok_or_else(unexpected)?
        } else {
            path
        };
        let number = |field: &[u8]| std::str::from_utf8(field).ok()?.parse::<u64>().ok();
        let lines = if added == b"-" {
            None
        } else {
            Some((
                number(added).ok_or_else(unexpected)?,
                number(removed).ok_or_else(unexpected)?,
            ))
        };
        // Conflicted files appear twice: once as unmerged with 0 lines.
        let slot = counts.entry(path.to_vec()).or_insert(lines);
        *slot = match (*slot, lines) {
            (Some(a), Some(b)) => Some(a.max(b)),
            _ => None,
        };
    }
    Ok(counts)
}

/// Combines status, line counts and untracked line totals into one row per path.
fn merge_files(entries: &[Entry], contents: &[Content], counts: &LineCounts) -> Vec<ChangedFile> {
    let mut files: BTreeMap<&[u8], ChangedFile> = BTreeMap::new();
    for (entry, content) in entries.iter().zip(contents) {
        let lines = if entry.kind == ChangeKind::Untracked {
            content.lines.map(|added| (added, 0))
        } else if entry.submodule {
            None
        } else {
            counts.get(&entry.path).copied().unwrap_or(Some((0, 0)))
        };
        files
            .entry(&entry.path)
            // Removed from the index but still on disk: Git reports a
            // deletion and an untracked file for the same path.
            .and_modify(|file| {
                file.kind = ChangeKind::Modified;
                file.lines = match (file.lines, lines) {
                    (Some(a), Some(b)) => Some((a.0 + b.0, a.1 + b.1)),
                    _ => None,
                };
            })
            .or_insert_with(|| ChangedFile {
                path: String::from_utf8_lossy(&entry.path).into_owned(),
                old_path: entry
                    .old_path
                    .as_ref()
                    .map(|old| String::from_utf8_lossy(old).into_owned()),
                kind: entry.kind,
                lines,
            });
    }
    files.into_values().collect()
}
