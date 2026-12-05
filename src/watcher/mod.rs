use crate::fs::sandbox::RootManager;
use crate::models::FsEvent;
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

pub struct FileWatcher {
    _watcher: Arc<Mutex<RecommendedWatcher>>,
    shutdown: Arc<AtomicBool>,
}

impl Drop for FileWatcher {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
    }
}

impl FileWatcher {
    #[allow(dead_code)]
    pub fn start(
        roots: &RootManager,
        tx: broadcast::Sender<FsEvent>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Self::start_with_limits(roots, tx, 10_000, 4)
    }

    pub fn start_with_limits(
        roots: &RootManager,
        tx: broadcast::Sender<FsEvent>,
        max_dirs: usize,
        max_depth: usize,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let roots_clone = roots.clone();
        let tx_clone = tx.clone();

        let watcher = RecommendedWatcher::new(
            move |res: Result<Event, notify::Error>| {
                if let Ok(event) = res {
                    Self::handle_event(&roots_clone, &tx_clone, event);
                }
            },
            Config::default(),
        )?;

        let watcher = Arc::new(Mutex::new(watcher));
        let shutdown = Arc::new(AtomicBool::new(false));

        let watcher_bg = Arc::clone(&watcher);
        let shutdown_bg = Arc::clone(&shutdown);
        let mut root_entries: Vec<(String, PathBuf)> = roots
            .get_roots()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        root_entries.sort_by(|a, b| a.0.cmp(&b.0));

        std::thread::Builder::new()
            .name("kv-watcher-init".into())
            .spawn(move || {
                Self::register_watches_bfs(
                    &watcher_bg,
                    &shutdown_bg,
                    &root_entries,
                    max_dirs,
                    max_depth,
                );
            })?;

        Ok(Self {
            _watcher: watcher,
            shutdown,
        })
    }

    fn register_watches_bfs(
        watcher: &Arc<Mutex<RecommendedWatcher>>,
        shutdown: &AtomicBool,
        root_entries: &[(String, PathBuf)],
        max_dirs: usize,
        max_depth: usize,
    ) {
        let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();

        for (name, path) in root_entries {
            // Avoid inotify watch storms, recursive /proc loops, and OS watch exhaustion
            // by skipping inotify watch on full system root mounts.
            if name == "root"
                || name == "rootfs"
                || path == Path::new("/")
                || path == Path::new("/root")
            {
                info!(
                    "Skipping recursive inotify watch on system root '{}' ({})",
                    name,
                    path.display()
                );
                continue;
            }

            if path.exists() {
                info!("Watching storage root '{}' at {}", name, path.display());
                queue.push_back((path.clone(), 0));
            }
        }

        let mut watched_total: usize = 0;

        while let Some((dir, depth)) = queue.pop_front() {
            if shutdown.load(Ordering::Relaxed) {
                return;
            }

            if watched_total >= max_dirs {
                info!(
                    "Reached inotify watch limit ({} directories); remaining deeper directories will not be auto-watched",
                    max_dirs
                );
                break;
            }

            let watch_res = {
                let mut guard = match watcher.lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
                guard.watch(&dir, RecursiveMode::NonRecursive)
            };

            match watch_res {
                Ok(()) => {
                    watched_total += 1;
                }
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("watch limit") || msg.contains("No space left on device") {
                        warn!(
                            "Stopping inotify watch registration at {}: {}",
                            dir.display(),
                            e
                        );
                        break;
                    }
                    debug!("Failed to watch directory '{}': {}", dir.display(), e);
                    continue;
                }
            }

            if depth < max_depth {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let Ok(ft) = entry.file_type() else {
                        continue;
                    };
                    if ft.is_dir() && !ft.is_symlink() {
                        let file_name = entry.file_name();
                        let name = file_name.to_string_lossy();
                        if !should_skip_dir(&name) {
                            queue.push_back((entry.path(), depth + 1));
                        }
                    }
                }
            }
        }

        info!(
            "Inotify filesystem watcher ready: watching {} directories (max_dirs={}, max_depth={})",
            watched_total, max_dirs, max_depth
        );
    }

    fn handle_event(roots: &RootManager, tx: &broadcast::Sender<FsEvent>, event: Event) {
        let event_type = match event.kind {
            EventKind::Create(_) => "created",
            EventKind::Modify(_) => "modified",
            EventKind::Remove(_) => "deleted",
            _ => return,
        };

        for path in event.paths {
            // Ignore hidden files, temporary files, and internal directories
            let path_str = path.to_string_lossy();
            if path_str.contains("/.")
                || path_str.contains("/proc/")
                || path_str.contains("/sys/")
                || path_str.contains("/dev/")
                || path_str.contains("/run/")
                || path_str.contains("/#snapshot/")
                || path_str.contains("/#recycle/")
                || path_str.contains("/@eaDir/")
                || path_str.ends_with("-wal")
                || path_str.ends_with("-shm")
                || path_str.ends_with(".journal")
                || path_str.ends_with(".tmp")
                || path_str.ends_with(".swp")
                || path_str.ends_with(".lock")
                || path_str.ends_with(".pid")
                || path_str.contains("/beszel_data/")
            {
                continue;
            }

            for (root_name, root_path) in roots.get_roots() {
                if let Ok(rel) = path.strip_prefix(root_path) {
                    let rel_str = rel.to_string_lossy().to_string();
                    let is_dir = path.is_dir();

                    let fs_event = FsEvent {
                        event_type: event_type.to_string(),
                        root_name: root_name.clone(),
                        path: rel_str,
                        is_dir,
                    };

                    let _ = tx.send(fs_event);
                    break;
                }
            }
        }
    }
}

fn should_skip_dir(name: &str) -> bool {
    name.starts_with('.')
        || name.starts_with('@')
        || name.ends_with(".git")
        || matches!(
            name,
            "#snapshot"
                | "#recycle"
                | "node_modules"
                | "__pycache__"
                | "venv"
                | "target"
                | "__MACOSX"
                | "immich-library-upload"
                | "thumbs"
                | "encoded-video"
                | "beszel_data"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn skips_system_snapshot_and_cache_dirs() {
        assert!(should_skip_dir("#snapshot"));
        assert!(should_skip_dir("#recycle"));
        assert!(should_skip_dir("@eaDir"));
        assert!(should_skip_dir("@docker"));
        assert!(should_skip_dir(".git"));
        assert!(should_skip_dir("kv-music.git"));
        assert!(should_skip_dir("node_modules"));
        assert!(should_skip_dir("__MACOSX"));
        assert!(should_skip_dir("immich-library-upload"));
        assert!(!should_skip_dir("Projects"));
        assert!(!should_skip_dir("music"));
    }

    #[test]
    fn start_with_limits_returns_immediately_and_filters() {
        let base = std::env::temp_dir().join(format!("kv_watcher_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(base.join("a/b/c")).unwrap();
        std::fs::create_dir_all(base.join("#snapshot/snap1")).unwrap();
        std::fs::create_dir_all(base.join("@eaDir/thumb")).unwrap();

        let roots = RootManager::new(vec![("test".to_string(), base.clone())]).unwrap();
        let (tx, _rx) = broadcast::channel(16);

        let started = Instant::now();
        let watcher = FileWatcher::start_with_limits(&roots, tx, 2, 1).unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));

        drop(watcher);
        let _ = std::fs::remove_dir_all(&base);
    }
}
