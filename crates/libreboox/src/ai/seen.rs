//! Names the tablet sent that choose a prompt (`ai_seen`), shown on the AI page under "Seen from the
//! tablet" so the owner can name a prompt after what the tablet really asks for.
//!
//! Only values that could be a prompt name are kept (`is_name`: 1 to 64 letters, digits, `-`, `_`,
//! `.`); anything else is dropped unseen. At most [`KEEP`] values per kind, the newest. Recording
//! never fails a request: an error is logged by kind only.

use crate::store::Store;

/// Values kept per kind.
pub const KEEP: i64 = 20;

/// Where a name came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `ai/prompt/list?scene=`: where the tablet lists prompts.
    ListScene,
    /// Chat `PromptType`.
    PromptType,
    /// Chat `ClusterType`.
    ChatType,
    /// Reading assistant `Scene`.
    ReadingScene,
    /// Reading assistant `HighlightType`.
    Highlight,
}

impl Kind {
    pub const ALL: [Kind; 5] = [Kind::ListScene, Kind::PromptType, Kind::ChatType, Kind::ReadingScene, Kind::Highlight];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::ListScene => "list_scene",
            Kind::PromptType => "prompt_type",
            Kind::ChatType => "chat_type",
            Kind::ReadingScene => "reading_scene",
            Kind::Highlight => "highlight",
        }
    }
}

/// A value that could name a prompt.
pub fn is_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Records `value` under `kind` (now); empty and unfit values are skipped.
pub async fn record(store: &Store, kind: Kind, value: &str) {
    if !is_name(value) {
        return;
    }
    if let Err(e) = write(store, kind.as_str(), value).await {
        tracing::warn!(kind = kind.as_str(), error = %e, "ai_seen not recorded");
    }
}

async fn write(store: &Store, kind: &str, value: &str) -> Result<(), sqlx::Error> {
    let now = store.now();
    sqlx::query(
        "INSERT INTO ai_seen (kind, value, last_at) VALUES (?, ?, ?) \
         ON CONFLICT(kind, value) DO UPDATE SET last_at = excluded.last_at",
    )
    .bind(kind)
    .bind(value)
    .bind(now)
    .execute(store.pool())
    .await?;
    sqlx::query(
        "DELETE FROM ai_seen WHERE kind = ? AND value NOT IN \
         (SELECT value FROM ai_seen WHERE kind = ? ORDER BY last_at DESC, value LIMIT ?)",
    )
    .bind(kind)
    .bind(kind)
    .bind(KEEP)
    .execute(store.pool())
    .await?;
    Ok(())
}

/// Every kept value of `kind`, newest first, with its last time (Unix seconds).
pub async fn list(store: &Store, kind: Kind) -> Result<Vec<(String, i64)>, sqlx::Error> {
    sqlx::query_as("SELECT value, last_at FROM ai_seen WHERE kind = ? ORDER BY last_at DESC, value")
        .bind(kind.as_str())
        .fetch_all(store.pool())
        .await
}
