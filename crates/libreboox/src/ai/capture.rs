//! Body capture for confirming the tablet's AI shapes (owner debug mode). Off by default.
//!
//! Interface only for now: [`Capture::record`] writes nothing.

use axum::body::Bytes;

/// Which way a captured body went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    FromTablet,
    ToTablet,
}

/// A captured body, or why it was left out.
#[derive(Clone, PartialEq, Eq)]
pub enum Body {
    Json(Bytes),
    Text(String),
    Omitted { bytes: u64, content_type: String },
}

/// Prints lengths, never the body.
impl std::fmt::Debug for Body {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json(b) => write!(f, "Json({} bytes)", b.len()),
            Self::Text(t) => write!(f, "Text({} bytes)", t.len()),
            Self::Omitted { bytes, content_type } => write!(f, "Omitted({bytes} bytes, {content_type})"),
        }
    }
}

/// One request or answer of an AI route.
#[derive(Debug, Clone)]
pub struct Entry {
    pub route: &'static str,
    pub dir: Dir,
    pub status: Option<u16>,
    pub headers: Vec<(String, String)>,
    pub body: Body,
}

/// The capture writer. Cheap to clone.
#[derive(Debug, Clone, Default)]
pub struct Capture {}

impl Capture {
    /// Records one entry while capture is on; now a no-op.
    pub fn record(&self, e: Entry) {
        let _ = e;
    }
}
