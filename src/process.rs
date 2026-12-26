//! Finds and runs a check command, and stops its whole process tree.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

/// Output beyond this is dropped from the start.
const MAX_OUTPUT: usize = 4 * 1024 * 1024;

pub enum End {
    Exited(ExitStatus),
    TimedOut,
    Cancelled,
}

pub struct Finished {
    pub end: End,
    /// Standard output and error together, roughly in the order written.
    pub output: Vec<u8>,
}

/// Finds a program the way running it would. A name containing a folder is
/// relative to the repo root, never to the current folder.
pub fn find_program(name: &str, root: &Path) -> Option<PathBuf> {
    if name.contains('/') || (cfg!(windows) && name.contains('\\')) {
        return with_extensions(root.join(name));
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        // A relative entry such as "." would find programs in the repo.
        .filter(|folder| folder.is_absolute())
        .find_map(|folder| with_extensions(folder.join(name)))
}

#[cfg(unix)]
fn with_extensions(path: PathBuf) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let meta = path.metadata().ok()?;
    (meta.is_file() && meta.permissions().mode() & 0o111 != 0).then_some(path)
}

/// npm, pnpm, yarn and flutter are `.cmd` or `.bat` files on Windows. Given
/// the full name, the standard library runs them with escaped arguments and
/// refuses any it cannot escape safely.
#[cfg(not(unix))]
fn with_extensions(path: PathBuf) -> Option<PathBuf> {
    if path.extension().is_some() && path.is_file() {
        return Some(path);
    }
    ["exe", "com", "cmd", "bat"].iter().find_map(|extension| {
        let mut name = path.clone().into_os_string();
        name.push(".");
        name.push(extension);
        Some(PathBuf::from(name)).filter(|path| path.is_file())
    })
}

pub fn run(
    program: &Path,
    args: &[String],
    root: &Path,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Finished> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let started = Instant::now();
    let mut tree = Tree::spawn(command).context("cannot start the command")?;
    let output = Arc::new(Mutex::new(Vec::new()));
    let readers = [
        tree.stdout().map(|pipe| collect(pipe, &output)),
        tree.stderr().map(|pipe| collect(pipe, &output)),
    ];
    let end = loop {
        if let Some(status) = tree.try_wait().context("cannot wait for the command")? {
            break End::Exited(status);
        }
        let end = if cancel.load(Ordering::Relaxed) {
            End::Cancelled
        } else if started.elapsed() >= timeout {
            End::TimedOut
        } else {
            thread::sleep(Duration::from_millis(20));
            continue;
        };
        tree.kill().context("cannot stop the command")?;
        break end;
    };
    // A background process left by the command, such as a compiler cache, may
    // hold the pipes open for ever, so do not wait for them indefinitely.
    let deadline = Instant::now() + Duration::from_secs(2);
    for reader in readers.into_iter().flatten() {
        while !reader.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
    }
    let output = std::mem::take(&mut *output.lock().unwrap_or_else(PoisonError::into_inner));
    Ok(Finished { end, output })
}

fn collect(
    mut pipe: impl Read + Send + 'static,
    output: &Arc<Mutex<Vec<u8>>>,
) -> thread::JoinHandle<()> {
    let output = Arc::clone(output);
    thread::spawn(move || {
        let mut buffer = [0u8; 16 * 1024];
        loop {
            match pipe.read(&mut buffer) {
                Ok(0) => return,
                Ok(read) => {
                    let mut output = output.lock().unwrap_or_else(PoisonError::into_inner);
                    output.extend_from_slice(&buffer[..read]);
                    // Trim in large steps, so that it stays cheap.
                    if output.len() > 2 * MAX_OUTPUT {
                        let excess = output.len() - MAX_OUTPUT;
                        output.drain(..excess);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    })
}

/// On Unix, a process group plus any descendants that left the group.
#[cfg(unix)]
struct Tree(std::process::Child);

#[cfg(unix)]
impl Tree {
    fn spawn(mut command: Command) -> std::io::Result<Self> {
        use std::os::unix::process::CommandExt;
        command.process_group(0).spawn().map(Self)
    }

    fn stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.0.stdout.take()
    }

    fn stderr(&mut self) -> Option<std::process::ChildStderr> {
        self.0.stderr.take()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.0.try_wait()
    }

    fn kill(&mut self) -> std::io::Result<()> {
        use rustix::process::{Pid, Signal, kill_process, kill_process_group};
        // Listed before killing, because orphans lose their parent link.
        let descendants = descendants(self.0.id());
        if let Some(group) = i32::try_from(self.0.id()).ok().and_then(Pid::from_raw) {
            // Errors here mean that the process is already gone.
            let _ = kill_process_group(group, Signal::KILL);
        }
        for pid in descendants.into_iter().filter_map(Pid::from_raw) {
            let _ = kill_process(pid, Signal::KILL);
        }
        self.0.wait().map(|_| ())
    }
}

/// Finds children that started their own session or group. Uses /proc, so on
/// other Unix systems only the process group is stopped.
#[cfg(unix)]
fn descendants(root: u32) -> Vec<i32> {
    let mut parents = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        let stat = std::fs::read_to_string(entry.path().join("stat")).unwrap_or_default();
        // "pid (name) state parent ...", where the name may contain anything.
        let parent = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(1)?.parse::<i32>().ok());
        if let Some(parent) = parent {
            parents.push((pid, parent));
        }
    }
    let mut found: Vec<i32> = i32::try_from(root).into_iter().collect();
    let mut next = 0;
    while next < found.len() {
        let parent = found[next];
        found.extend(
            parents
                .iter()
                .filter(|(_, p)| *p == parent)
                .map(|(pid, _)| *pid),
        );
        next += 1;
    }
    found.split_off(found.len().min(1))
}

/// On Windows, a job object, which also contains every descendant.
#[cfg(windows)]
struct Tree(Box<dyn process_wrap::std::ChildWrapper>);

#[cfg(windows)]
impl Tree {
    fn spawn(command: Command) -> std::io::Result<Self> {
        let mut command = process_wrap::std::CommandWrap::from(command);
        command.wrap(process_wrap::std::JobObject);
        command.spawn().map(Self)
    }

    fn stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.0.stdout().take()
    }

    fn stderr(&mut self) -> Option<std::process::ChildStderr> {
        self.0.stderr().take()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.0.try_wait()
    }

    fn kill(&mut self) -> std::io::Result<()> {
        self.0.kill()
    }
}
