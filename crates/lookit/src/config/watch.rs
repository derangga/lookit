//! Hot-reload. Editing easeMs ten times in a row is the whole tuning loop.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tokio::time::{Interval, MissedTickBehavior, interval};

/// shortcut: polls once a second. Editors save by atomic replace, so a file
/// watcher would have to watch the directory. Switch if reload ever needs to be
/// sub-second.
pub struct ConfigWatcher {
    path: PathBuf,
    ticks: Interval,
    seen: Option<Stamp>,
}

/// Size as well as mtime: two writes can share a coarse timestamp.
type Stamp = (SystemTime, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

impl ConfigWatcher {
    /// Must be called inside a Tokio runtime with time enabled.
    pub fn new(path: PathBuf) -> Self {
        let mut ticks = interval(Duration::from_secs(1));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Self {
            seen: stamp(&path),
            path,
            ticks,
        }
    }

    /// Resolves when the file differs from the last one seen, including when it
    /// disappears or comes back. Safe to drop in a `select!`.
    pub async fn changed(&mut self) {
        loop {
            self.ticks.tick().await;
            let current = stamp(&self.path);
            if current != self.seen {
                self.seen = current;
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TempDir;
    use tokio::time::timeout;

    async fn fires(watcher: &mut ConfigWatcher) -> bool {
        timeout(Duration::from_secs(3), watcher.changed())
            .await
            .is_ok()
    }

    #[tokio::test(start_paused = true)]
    async fn sees_writes_replacements_removal_and_return() {
        let dir = TempDir::new("watch");
        let path = dir.0.join("config.json");
        fs::write(&path, "{}").unwrap();
        let mut watcher = ConfigWatcher::new(path.clone());
        assert!(!fires(&mut watcher).await, "an untouched file is quiet");

        fs::write(&path, "{ }").unwrap();
        assert!(fires(&mut watcher).await, "a write");
        assert!(!fires(&mut watcher).await, "reported once");

        let temp = dir.0.join("temp");
        fs::write(&temp, "{  }").unwrap();
        fs::rename(&temp, &path).unwrap();
        assert!(fires(&mut watcher).await, "a replace by rename");

        fs::remove_file(&path).unwrap();
        assert!(fires(&mut watcher).await, "removal");

        fs::write(&path, "{}").unwrap();
        assert!(fires(&mut watcher).await, "return");
    }
}
