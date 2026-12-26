//! Notices file changes while the server runs.
//!
//! This is only ever a hint. Every answer is based on a fresh look at Git,
//! because events can be missed. What the watcher adds is what Git cannot
//! show afterwards: that a file was edited and restored during a check.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use notify::event::ModifyKind;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};

use crate::git::Repo;

/// Wait until things have been quiet this long before looking for new folders.
const DEBOUNCE: Duration = Duration::from_millis(300);
const MAX_REMEMBERED: usize = 10_000;

type Seen = Arc<Mutex<HashMap<PathBuf, Instant>>>;

pub struct Watcher {
    repo: Repo,
    seen: Seen,
}

impl Watcher {
    /// Starts watching on a background thread that ends with the process.
    pub fn start(repo: &Repo) -> Result<Self> {
        let seen = Seen::default();
        let (sender, receiver) = channel();
        let mut watcher = notify::recommended_watcher(handler(Arc::clone(&seen), sender))?;
        let mut watched = Vec::new();
        watch_folders(repo, &mut watcher, &mut watched);
        let thread_repo = repo.clone();
        std::thread::spawn(move || {
            // Each message means that a folder may have appeared.
            while receiver.recv().is_ok() {
                loop {
                    match receiver.recv_timeout(DEBOUNCE) {
                        Ok(()) => {}
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                watch_folders(&thread_repo, &mut watcher, &mut watched);
            }
        });
        Ok(Self {
            repo: repo.clone(),
            seen,
        })
    }

    /// Non-ignored paths, relative to the root, that changed since `start`.
    pub fn touched_since(&self, start: Instant) -> Vec<String> {
        let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let mut paths: Vec<String> = seen
            .iter()
            .filter(|(_, time)| **time >= start)
            .filter_map(|(path, _)| relative(self.repo.root(), path))
            .collect();
        drop(seen);
        paths.sort();
        self.repo.not_ignored(paths).unwrap_or_else(|error| {
            eprintln!("baton: ignoring file events: {error:#}");
            Vec::new()
        })
    }
}

fn relative(root: &Path, path: &Path) -> Option<String> {
    let path = path.strip_prefix(root).ok()?;
    let first = path.components().next()?.as_os_str();
    if first == ".git" || first == ".baton" {
        return None;
    }
    // Events on a folder only repeat what is reported for the files in it.
    if path.as_os_str().is_empty() || root.join(path).is_dir() {
        return None;
    }
    Some(path.to_str()?.replace(std::path::MAIN_SEPARATOR, "/"))
}

fn handler(seen: Seen, sender: Sender<()>) -> impl FnMut(notify::Result<notify::Event>) {
    move |event| {
        let Ok(event) = event else { return };
        let ignored = matches!(
            event.kind,
            EventKind::Access(_) | EventKind::Modify(ModifyKind::Metadata(_))
        );
        if ignored {
            return;
        }
        if matches!(
            event.kind,
            EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_))
        ) {
            // Fails only while shutting down.
            let _ = sender.send(());
        }
        let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.len() >= MAX_REMEMBERED {
            seen.clear();
        }
        for path in event.paths {
            seen.insert(path, Instant::now());
        }
    }
}

/// Watches each folder that has files Git does not ignore, one by one. A
/// recursive watch would include `target` or `node_modules`, which can use up
/// the system's limit.
fn watch_folders(repo: &Repo, watcher: &mut RecommendedWatcher, watched: &mut Vec<PathBuf>) {
    let folders = match repo.folders() {
        Ok(folders) => folders,
        Err(error) => {
            eprintln!("baton: cannot list folders to watch: {error:#}");
            return;
        }
    };
    // A deleted folder loses its watch, so it must be added again if it returns.
    watched.retain(|folder| folder.is_dir() && folders.contains(folder));
    for folder in folders {
        if watched.contains(&folder) || !folder.is_dir() {
            continue;
        }
        if let Err(error) = watcher.watch(&folder, RecursiveMode::NonRecursive) {
            eprintln!(
                "baton: cannot watch {}: {error}. Answers stay correct without it",
                folder.display()
            );
            return;
        }
        watched.push(folder);
    }
}
