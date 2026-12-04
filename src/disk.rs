//! Keeping state on disk: one JSON file per kind of state, rewritten whole.
//!
//! The files are small (a club's plans are tens of KB), so the whole file is
//! rewritten on every change rather than appended to: there is no log to
//! replay and nothing to compact, and the file on disk is always one complete,
//! readable document - which is also what the backup job copies.
//!
//! Writes go to a temporary file in the same directory, are fsynced, and are
//! then renamed over the real one, so a crash or a full disk mid-write leaves
//! the previous version in place rather than half a file. Changes are written
//! a moment after they happen, coalesced, off the request path; the server
//! flushes once more after it has drained on shutdown.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;

/// How long after a change the file is written. Typing into a plan saves
/// every few hundred ms; this turns a burst of saves into one write.
const COALESCE: Duration = Duration::from_millis(500);

/// Writes `bytes` to `path` so that `path` is always either the old file or
/// the new one, never a mixture.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let tmp = dir.join(format!(
        ".{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("state")
    ));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    // The rename is only durable once the directory entry is.
    fs::File::open(dir)?.sync_all()
}

/// Reads a state file. `Ok(None)` only when it does not exist yet; a file
/// that exists but cannot be read or parsed is an error, never "empty".
/// Starting empty over a file that is merely unreadable would overwrite every
/// plan on the first save.
pub fn read<T: serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| {
            anyhow::anyhow!(
                "{} exists but is not a valid state file ({e}); refusing to start \
                 rather than overwrite it - restore it from the backup or move it aside",
                path.display()
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::anyhow!("reading {}: {e}", path.display())),
    }
}

/// Saves a snapshot to a file, a moment after being told something changed.
#[derive(Clone)]
pub struct Saver {
    inner: Arc<SaverInner>,
}

struct SaverInner {
    path: PathBuf,
    what: &'static str,
    snapshot: Box<dyn Fn() -> Vec<u8> + Send + Sync>,
    changed: Notify,
}

impl Saver {
    /// Writes the snapshot once now - so a directory that cannot be written
    /// fails the start-up, loudly, rather than the first save, quietly - and
    /// then keeps it up to date in the background.
    pub fn start(
        path: PathBuf,
        what: &'static str,
        snapshot: impl Fn() -> Vec<u8> + Send + Sync + 'static,
    ) -> anyhow::Result<Saver> {
        let saver = Saver {
            inner: Arc::new(SaverInner {
                path,
                what,
                snapshot: Box::new(snapshot),
                changed: Notify::new(),
            }),
        };
        saver
            .save_now()
            .map_err(|e| anyhow::anyhow!("writing {}: {e}", saver.inner.path.display()))?;
        let bg = saver.clone();
        tokio::spawn(async move {
            loop {
                bg.inner.changed.notified().await;
                tokio::time::sleep(COALESCE).await;
                let s = bg.clone();
                match tokio::task::spawn_blocking(move || s.save_now()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::error!(
                        error = %e,
                        file = %bg.inner.path.display(),
                        "could not save {}; still held in memory, will retry on the next change",
                        bg.inner.what
                    ),
                    Err(e) => tracing::error!(error = %e, "save task failed"),
                }
            }
        });
        Ok(saver)
    }

    /// Something changed; it will be written shortly.
    pub fn changed(&self) {
        self.inner.changed.notify_one();
    }

    pub fn save_now(&self) -> std::io::Result<()> {
        write_atomic(&self.inner.path, &(self.inner.snapshot)())
    }
}

#[cfg(test)]
pub fn temp_dir(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("warmups-{name}-{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rewrite_replaces_the_file_whole() {
        let dir = temp_dir("atomic");
        let path = dir.join("state.json");
        write_atomic(&path, b"{\"a\":1}").unwrap();
        write_atomic(&path, b"{\"b\":2}").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"{\"b\":2}");
        // No temporary file left behind.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn a_missing_file_is_empty_but_a_broken_one_is_an_error() {
        let dir = temp_dir("read");
        let path = dir.join("state.json");
        assert!(read::<serde_json::Value>(&path).unwrap().is_none());
        fs::write(&path, b"{not json").unwrap();
        let err = read::<serde_json::Value>(&path).unwrap_err().to_string();
        assert!(err.contains("refusing to start"), "{err}");
    }
}
