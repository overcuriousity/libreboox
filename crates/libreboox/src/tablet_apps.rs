//! The apps the USB setup's step list knows by name.
//!
//! The companion ships inside the release bundle ([`crate::bundled`]); nothing is uploaded any more.
//! Migration `bundled_companion` dropped the `tablet_app` table; [`remove_uploaded`] deletes the files
//! uploads left in `<data_dir>/apks/`.

use std::path::Path;

pub const COMPANION_PACKAGE: &str = "dev.overcuriousity.libreboox.companion";
pub const RETHINKDNS_PACKAGE: &str = "com.celzero.bravedns";

/// The folder in the data directory that held uploaded APKs.
pub const DIR: &str = "apks";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppKind {
    Companion,
    Rethinkdns,
}

impl AppKind {
    pub const ALL: [Self; 2] = [Self::Companion, Self::Rethinkdns];

    /// The `tablet_app.kind` value and the URL segment.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Companion => "companion",
            Self::Rethinkdns => "rethinkdns",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// The application id an APK of this kind must have.
    pub fn package(self) -> &'static str {
        match self {
            Self::Companion => COMPANION_PACKAGE,
            Self::Rethinkdns => RETHINKDNS_PACKAGE,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Companion => "Companion",
            Self::Rethinkdns => "RethinkDNS",
        }
    }
}

/// Deletes `<data_dir>/apks/`, where uploaded APKs were kept. A failure is logged, never fatal.
pub fn remove_uploaded(data_dir: &Path) {
    let dir = data_dir.join(DIR);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => tracing::info!("Deleted the uploaded APKs in {}: the companion is bundled now", dir.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("Could not delete {}: {e}", dir.display()),
    }
}
