//! Server backup and restore: a database snapshot without sign-in and device credentials, the
//! files the database names, and the Sync Gateway documents, packed into one archive.

pub mod archive;
pub mod gateway_docs;
pub mod restore;
pub mod snapshot;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The archive format this binary writes and reads.
pub const FORMAT: u32 = 1;

/// What backup and restore share: one of them runs at a time.
#[derive(Clone)]
pub struct BackupState {
    /// Taken with `try_lock` by a download and by a restore.
    pub running: Arc<tokio::sync::Mutex<()>>,
    /// Set while a restore has swapped or is about to swap the stores.
    pub restoring: Arc<AtomicBool>,
    /// Woken when a finished restore needs the process to restart.
    pub restart: Arc<tokio::sync::Notify>,
    /// `true` while a restore runs: open replication tunnels end when it turns `true`.
    stop_tunnels: Arc<tokio::sync::watch::Sender<bool>>,
}

impl Default for BackupState {
    fn default() -> Self {
        Self {
            running: Arc::default(),
            restoring: Arc::default(),
            restart: Arc::default(),
            stop_tunnels: Arc::new(tokio::sync::watch::channel(false).0),
        }
    }
}

impl BackupState {
    /// Whether a restore is swapping the stores or waiting for the restart.
    pub fn is_restoring(&self) -> bool {
        self.restoring.load(Ordering::SeqCst)
    }

    /// Tablets are turned away and open replication tunnels end.
    pub fn begin_restore(&self) {
        self.restoring.store(true, Ordering::SeqCst);
        self.stop_tunnels.send_replace(true);
    }

    /// A restore that failed: the tablets may come back.
    pub fn end_restore(&self) {
        self.restoring.store(false, Ordering::SeqCst);
        self.stop_tunnels.send_replace(false);
    }

    /// Turns `true` when a restore begins; a replication tunnel ends then.
    pub fn restore_watch(&self) -> tokio::sync::watch::Receiver<bool> {
        self.stop_tunnels.subscribe()
    }
}
