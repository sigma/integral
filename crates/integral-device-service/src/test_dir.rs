//! A private directory for a test's sockets.
//! Behind the `test-util` feature.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::socket::{ensure_private_dir, socket_path_in};

/// A private directory of its own, removed on drop.
///
/// It is under `/tmp`, not cargo's target directory: a socket path can be
/// only about 100 bytes long, and a checkout can be anywhere.
pub struct TempDir(PathBuf);

impl TempDir {
    /// Create a directory no other test uses, in this process or another.
    ///
    /// # Panics
    ///
    /// If it can't be created, or exists and is not private.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = Path::new("/tmp").join(format!(
            "integral-test{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        ensure_private_dir(&dir).expect("private temp dir");
        Self(dir)
    }

    /// The directory itself.
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Where a service's socket goes in it.
    pub fn socket(&self) -> PathBuf {
        socket_path_in(&self.0)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
