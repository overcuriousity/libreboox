//! Server backup and restore: a database snapshot without sign-in and device credentials, the
//! files the database names, and the Sync Gateway documents, packed into one archive.

pub mod archive;
pub mod gateway_docs;
pub mod restore;
pub mod snapshot;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// The archive format this binary writes and reads.
pub const FORMAT: u32 = 1;

/// What backup and restore share: one of them runs at a time.
#[derive(Clone, Default)]
pub struct BackupState {
    /// Taken with `try_lock` by a download and by a restore.
    pub running: Arc<tokio::sync::Mutex<()>>,
    /// Set while a restore has swapped or is about to swap the stores.
    pub restoring: Arc<AtomicBool>,
    /// Woken when a finished restore needs the process to restart.
    pub restart: Arc<tokio::sync::Notify>,
    /// The lock of a restore that succeeded, kept until the process exits so nothing deletes
    /// `restore/ready` or `previous-gateway.jsonl` in the restart window.
    pub kept: Arc<std::sync::Mutex<Option<tokio::sync::OwnedMutexGuard<()>>>>,
}
