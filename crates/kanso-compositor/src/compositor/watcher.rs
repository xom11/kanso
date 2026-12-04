use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use calloop::channel::Sender;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tracing::{debug, warn};

use super::util::lock_or_recover;

/// Watches configuration files (and parent directories for atomic rename updates)
/// and signals the compositor's `calloop` event loop when changes occur.
pub struct ConfigWatcher {
    watcher: RecommendedWatcher,
    watched_dirs: HashSet<PathBuf>,
    watched_files: Arc<Mutex<HashSet<PathBuf>>>,
}

impl ConfigWatcher {
    /// Create a new file watcher delivering change notifications to `tx`.
    pub fn new(initial_files: &[PathBuf], tx: Sender<()>) -> Result<Self, notify::Error> {
        let initial_set = normalize_paths(initial_files);
        let watched_files = Arc::new(Mutex::new(initial_set));
        let files_ref = Arc::clone(&watched_files);

        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(event) = res else {
                return;
            };
            if !is_relevant_event(&event.kind) {
                return;
            }
            let guard = lock_or_recover(&files_ref);
            let matches = event.paths.iter().any(|p| path_matches(p, &guard));
            if matches {
                let _ = tx.send(());
            }
        })?;

        let mut instance = Self {
            watcher,
            watched_dirs: HashSet::new(),
            watched_files,
        };
        instance.sync_watches(initial_files);
        Ok(instance)
    }

    /// Update the set of watched configuration files after a successful reload.
    pub fn sync_watches(&mut self, files: &[PathBuf]) {
        let normalized = normalize_paths(files);
        let desired_dirs: HashSet<PathBuf> = files
            .iter()
            .filter_map(|p| p.parent().map(Path::to_path_buf))
            .collect();

        {
            let mut guard = lock_or_recover(&self.watched_files);
            *guard = normalized;
        }

        let removed: Vec<PathBuf> = self
            .watched_dirs
            .difference(&desired_dirs)
            .cloned()
            .collect();
        for dir in removed {
            let _ = self.watcher.unwatch(&dir);
            self.watched_dirs.remove(&dir);
        }

        for dir in desired_dirs {
            if !self.watched_dirs.contains(&dir) && dir.exists() {
                if let Err(err) = self.watcher.watch(&dir, RecursiveMode::NonRecursive) {
                    warn!(path = %dir.display(), error = %err, "failed to watch config directory");
                } else {
                    debug!(path = %dir.display(), "watching config directory");
                    self.watched_dirs.insert(dir);
                }
            }
        }
    }
}

fn normalize_paths(files: &[PathBuf]) -> HashSet<PathBuf> {
    let mut set = HashSet::new();
    for f in files {
        set.insert(f.clone());
        if let Ok(canon) = std::fs::canonicalize(f) {
            set.insert(canon);
        }
        if let (Some(parent), Some(name)) = (f.parent(), f.file_name()) {
            if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                set.insert(canon_parent.join(name));
            }
        }
    }
    set
}

fn path_matches(event_path: &Path, watched: &HashSet<PathBuf>) -> bool {
    if watched.contains(event_path) {
        return true;
    }
    if let Ok(canon) = std::fs::canonicalize(event_path) {
        if watched.contains(&canon) {
            return true;
        }
    }
    false
}

fn is_relevant_event(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_) | EventKind::Any
    )
}
