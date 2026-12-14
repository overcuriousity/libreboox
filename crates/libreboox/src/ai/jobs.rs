//! Background jobs of the AI features (meeting minutes, book summary, transcription), stored in
//! `ai_job` so a poll after a restart reads "failed", never "generating" forever.
//!
//! A route creates the job ([`Store::ai_job_create`]), answers the tablet with its id, and hands
//! the work to [`spawn`]; the tablet polls [`Store::ai_job`]. Jobs run one at a time
//! (`AiState.jobs`). At start every unfinished job is marked failed
//! ([`Store::ai_jobs_fail_unfinished`]); jobs and uploaded files older than [`RETENTION`] are
//! deleted at start and every [`PRUNE_EVERY`] ([`Store::ai_prune`]), by the store's clock.
//!
//! A job has no overall deadline of its own: its upstream calls are bounded by `Timings::total`
//! (600 s each), and a job making several calls (a long book) may take a multiple of that.

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::FutureExt;
use oc_kit::OcError;
use rand::RngExt;
use serde_json::Value;

use crate::app::AppState;
use crate::error::Error;
use crate::store::Store;

/// How long jobs, uploaded books and transcripts are kept: 7 days (seconds).
pub const RETENTION: i64 = 7 * 86_400;
/// How often old jobs and files are pruned while running.
pub const PRUNE_EVERY: Duration = Duration::from_secs(3600);
/// Files in `ai-files/` that no row names (and partial `tmp-*` uploads) are removed once older
/// than this.
pub const ORPHAN_AGE: Duration = Duration::from_secs(3600);
/// The error an unfinished job gets at start.
pub const RESTARTED: &str = "libreboox restarted.";
/// The error a job gets when its work panicked.
const STOPPED: &str = "The job stopped unexpectedly.";

/// `<data_dir>/ai-files`: files the tablet uploaded for the AI; `ai_file.file` names one of them.
pub fn files_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("ai-files")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Minutes,
    BookParse,
    Asr,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minutes => "minutes",
            Self::BookParse => "bookparse",
            Self::Asr => "asr",
        }
    }

    fn parse(s: &str) -> Result<Self, Error> {
        match s {
            "minutes" => Ok(Self::Minutes),
            "bookparse" => Ok(Self::BookParse),
            "asr" => Ok(Self::Asr),
            _ => Err(OcError::internal("unknown AI job kind in the database").into()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Waiting,
    Running,
    Done,
    Failed,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    fn parse(s: &str) -> Result<Self, Error> {
        match s {
            "waiting" => Ok(Self::Waiting),
            "running" => Ok(Self::Running),
            "done" => Ok(Self::Done),
            "failed" => Ok(Self::Failed),
            _ => Err(OcError::internal("unknown AI job status in the database").into()),
        }
    }
}

/// Why a job failed, the way the tablet's error codes tell failures apart (stored as
/// `ai_job.error_kind`; the code is taken from it, never from the message).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailKind {
    /// No model is set up for the feature.
    NotSetUp,
    /// The AI endpoint failed, refused or did not answer.
    Upstream,
    /// Anything else: the input, a limit, a restart, libreboox itself.
    Other,
}

impl FailKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotSetUp => "not_set_up",
            Self::Upstream => "upstream",
            Self::Other => "other",
        }
    }

    /// An unknown or missing value is `Other`.
    fn parse(s: Option<&str>) -> Self {
        match s {
            Some("not_set_up") => Self::NotSetUp,
            Some("upstream") => Self::Upstream,
            _ => Self::Other,
        }
    }
}

/// A failed job's outcome: its kind and the sentence the tablet and the AI page show (never a key,
/// URL or prompt).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobError {
    pub kind: FailKind,
    pub message: String,
}

impl JobError {
    pub fn new(kind: FailKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }

    pub fn other(message: impl Into<String>) -> Self {
        Self::new(FailKind::Other, message)
    }
}

/// One job. `input` is what the route stored at creation; `result` is set when `Done`, `error`
/// and `error_kind` when `Failed`. Times are Unix seconds; `started_at` is set once the job holds
/// the job permit, `finished_at` once it is done or failed.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub id: String,
    pub kind: JobKind,
    pub status: JobStatus,
    pub input: Value,
    pub result: Option<Value>,
    pub error: Option<String>,
    pub error_kind: Option<FailKind>,
    pub created_at: i64,
    pub updated_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

/// 32 lowercase hex characters (128 random bits): job and record ids.
pub fn new_id() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill(&mut bytes);
    hex::encode(bytes)
}

fn json(text: &str) -> Result<Value, Error> {
    serde_json::from_str(text).map_err(|e| OcError::internal(format!("unreadable AI job JSON: {e}")).into())
}

/// A row of `ai_job` as read by the queries below.
struct Row {
    id: String,
    kind: String,
    status: String,
    input: String,
    result: Option<String>,
    error: Option<String>,
    error_kind: Option<String>,
    created_at: i64,
    updated_at: i64,
    started_at: Option<i64>,
    finished_at: Option<i64>,
}

impl TryFrom<Row> for Job {
    type Error = Error;

    fn try_from(r: Row) -> Result<Self, Error> {
        let status = JobStatus::parse(&r.status)?;
        Ok(Job {
            id: r.id,
            kind: JobKind::parse(&r.kind)?,
            status,
            input: json(&r.input)?,
            result: r.result.as_deref().map(json).transpose()?,
            error: r.error,
            error_kind: (status == JobStatus::Failed).then(|| FailKind::parse(r.error_kind.as_deref())),
            created_at: r.created_at,
            updated_at: r.updated_at,
            started_at: r.started_at,
            finished_at: r.finished_at,
        })
    }
}

impl Store {
    /// Stores a waiting job; its id (32 hex characters).
    pub async fn ai_job_create(&self, kind: JobKind, input: &Value) -> Result<String, Error> {
        let id = new_id();
        let (kind, input, now) = (kind.as_str(), input.to_string(), self.now());
        sqlx::query!(
            "INSERT INTO ai_job (id, kind, status, input, created_at, updated_at) VALUES (?1, ?2, 'waiting', ?3, ?4, ?4)",
            id,
            kind,
            input,
            now
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(id)
    }

    pub async fn ai_job(&self, id: &str) -> Result<Option<Job>, Error> {
        let r = sqlx::query_as!(
            Row,
            r#"SELECT id AS "id!", kind AS "kind!", status AS "status!", input AS "input!", result, error,
                      error_kind, created_at AS "created_at!", updated_at AS "updated_at!", started_at,
                      finished_at
               FROM ai_job WHERE id = ?"#,
            id
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?;
        r.map(Job::try_from).transpose()
    }

    /// The newest `limit` jobs of every kind, newest first, plus every job still waiting or running
    /// (the AI page's job list).
    pub async fn ai_jobs_recent(&self, limit: i64) -> Result<Vec<Job>, Error> {
        let rows = sqlx::query_as!(
            Row,
            r#"SELECT id AS "id!", kind AS "kind!", status AS "status!", input AS "input!", result, error,
                      error_kind, created_at AS "created_at!", updated_at AS "updated_at!", started_at,
                      finished_at
               FROM ai_job
               WHERE status IN ('waiting', 'running')
                  OR rowid IN (SELECT rowid FROM ai_job ORDER BY created_at DESC, rowid DESC LIMIT ?1)
               ORDER BY created_at DESC, rowid DESC"#,
            limit
        )
        .fetch_all(self.pool())
        .await
        .map_err(OcError::from)?;
        rows.into_iter().map(Job::try_from).collect()
    }

    /// Jobs of `kind`, newest first: page `page` (from 1) of `page_size` (1 to 1000), and how many
    /// there are in all.
    pub async fn ai_jobs(&self, kind: JobKind, page: i64, page_size: i64) -> Result<(i64, Vec<Job>), Error> {
        let size = page_size.clamp(1, 1000);
        let offset = (page.max(1) - 1).saturating_mul(size);
        let kind = kind.as_str();
        let count = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "n!: i64" FROM ai_job WHERE kind = ?"#, kind)
            .fetch_one(self.pool())
            .await
            .map_err(OcError::from)?;
        let rows = sqlx::query_as!(
            Row,
            r#"SELECT id AS "id!", kind AS "kind!", status AS "status!", input AS "input!", result, error,
                      error_kind, created_at AS "created_at!", updated_at AS "updated_at!", started_at,
                      finished_at
               FROM ai_job WHERE kind = ?1 ORDER BY created_at DESC, rowid DESC LIMIT ?2 OFFSET ?3"#,
            kind,
            size,
            offset
        )
        .fetch_all(self.pool())
        .await
        .map_err(OcError::from)?;
        let jobs = rows.into_iter().map(Job::try_from).collect::<Result<Vec<_>, _>>()?;
        Ok((count, jobs))
    }

    /// Marks a job running, from now.
    async fn ai_job_start(&self, id: &str) -> Result<(), Error> {
        let now = self.now();
        sqlx::query!("UPDATE ai_job SET status = 'running', started_at = ?1, updated_at = ?1 WHERE id = ?2", now, id)
            .execute(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(())
    }

    /// Finishes a job: done with its result, or failed with its error.
    async fn ai_job_finish(&self, id: &str, outcome: Result<&Value, &JobError>) -> Result<(), Error> {
        let (status, result, error, kind) = match outcome {
            Ok(v) => (JobStatus::Done, Some(v.to_string()), None, None),
            Err(e) => (JobStatus::Failed, None, Some(e.message.as_str()), Some(e.kind.as_str())),
        };
        let (status, now) = (status.as_str(), self.now());
        sqlx::query!(
            "UPDATE ai_job SET status = ?1, result = ?2, error = ?3, error_kind = ?4, updated_at = ?5, finished_at = ?5
             WHERE id = ?6",
            status,
            result,
            error,
            kind,
            now,
            id
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// Marks every waiting or running job failed with [`RESTARTED`] (run at start: no job survives
    /// a restart); how many.
    pub async fn ai_jobs_fail_unfinished(&self) -> Result<usize, Error> {
        let now = self.now();
        let done = sqlx::query!(
            "UPDATE ai_job SET status = 'failed', error = ?1, error_kind = 'other', updated_at = ?2, finished_at = ?2
             WHERE status IN ('waiting', 'running')",
            RESTARTED,
            now
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(usize::try_from(done.rows_affected()).unwrap_or(usize::MAX))
    }

    /// Deletes jobs and uploaded files (`ai_file` rows and their files under [`files_dir`]) created
    /// before `before` (Unix seconds); how many rows went. A file that cannot be removed is logged
    /// (kind only) and its row is still deleted.
    pub async fn ai_prune(&self, before: i64) -> Result<usize, Error> {
        let jobs = sqlx::query!("DELETE FROM ai_job WHERE created_at < ?", before)
            .execute(self.pool())
            .await
            .map_err(OcError::from)?
            .rows_affected();
        let files =
            sqlx::query_scalar!(r#"DELETE FROM ai_file WHERE created_at < ? RETURNING file AS "file!""#, before)
                .fetch_all(self.pool())
                .await
                .map_err(OcError::from)?;
        let dir = files_dir(self.data_dir());
        for name in &files {
            let plain = !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0']);
            if !plain {
                tracing::warn!("an AI file row names no plain file; only the row was deleted");
                continue;
            }
            if let Err(e) = tokio::fs::remove_file(dir.join(name)).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(kind = ?e.kind(), "cannot remove an old AI file");
            }
        }
        Ok(usize::try_from(jobs).unwrap_or(usize::MAX).saturating_add(files.len()))
    }
}

impl Store {
    /// Removes files in [`files_dir`] that no `ai_file` row names, or that are partial uploads
    /// (`tmp-*`), last changed more than `older_than` ago; how many went. Errors are logged (kind
    /// only).
    pub async fn ai_files_sweep(&self, older_than: Duration) -> Result<usize, Error> {
        let known: std::collections::HashSet<String> = sqlx::query_scalar!(r#"SELECT file AS "file!" FROM ai_file"#)
            .fetch_all(self.pool())
            .await
            .map_err(OcError::from)?
            .into_iter()
            .collect();
        let dir = files_dir(self.data_dir());
        let mut rd = match tokio::fs::read_dir(&dir).await {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => {
                tracing::warn!(kind = ?e.kind(), "cannot list the AI files");
                return Ok(0);
            }
        };
        let mut removed = 0;
        while let Ok(Some(e)) = rd.next_entry().await {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with("tmp-") && known.contains(&name) {
                continue;
            }
            let Ok(meta) = e.metadata().await else { continue };
            let old = meta.modified().ok().and_then(|m| m.elapsed().ok()).is_some_and(|age| age > older_than);
            if !meta.is_file() || !old {
                continue;
            }
            match tokio::fs::remove_file(e.path()).await {
                Ok(()) => removed += 1,
                Err(e) => tracing::warn!(kind = ?e.kind(), "cannot remove a stray AI file"),
            }
        }
        Ok(removed)
    }
}

/// Runs a job's `work` in the background: waits for the job permit (`AiState.jobs`, one at a
/// time), marks the job running, then done with the work's value or failed with its error. A panic
/// in `work` fails the job too.
pub fn spawn<F>(st: &AppState, id: String, work: F)
where
    F: Future<Output = Result<Value, JobError>> + Send + 'static,
{
    let (store, permits) = (st.store.clone(), st.ai.jobs.clone());
    tokio::spawn(async move {
        let Ok(_permit) = permits.acquire_owned().await else {
            return;
        };
        if let Err(e) = store.ai_job_start(&id).await {
            tracing::warn!(error = %e, "AI job: cannot mark it running");
        }
        let outcome = AssertUnwindSafe(work).catch_unwind().await;
        let set = match outcome {
            Ok(Ok(v)) => store.ai_job_finish(&id, Ok(&v)).await,
            Ok(Err(e)) => store.ai_job_finish(&id, Err(&e)).await,
            Err(_) => {
                tracing::error!("AI job panicked");
                store.ai_job_finish(&id, Err(&JobError::other(STOPPED))).await
            }
        };
        if let Err(e) = set {
            tracing::warn!(error = %e, "AI job: cannot store its outcome");
        }
    });
}

/// Marks unfinished jobs failed (run in `AppState::open`; no job survives a restart).
pub async fn fail_unfinished(store: &Store) -> Result<(), Error> {
    let failed = store.ai_jobs_fail_unfinished().await?;
    if failed > 0 {
        tracing::info!("Marked {failed} unfinished AI job(s) failed after the restart");
    }
    Ok(())
}

/// Prunes old jobs and files once now, then every [`PRUNE_EVERY`] in the background. Run by
/// `app::build` with the final store, so the prune follows the store's clock (tests inject one).
pub async fn start_pruning(store: &Store) {
    prune_now(store).await;
    let store = store.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + PRUNE_EVERY, PRUNE_EVERY);
        loop {
            tick.tick().await;
            prune_now(&store).await;
        }
    });
}

async fn prune_now(store: &Store) {
    match store.ai_files_sweep(ORPHAN_AGE).await {
        Ok(0) => {}
        Ok(n) => tracing::info!("Deleted {n} stray AI file(s)"),
        Err(e) => tracing::warn!(error = %e, "Could not delete stray AI files"),
    }
    match store.ai_prune(store.now() - RETENTION).await {
        Ok(0) => {}
        Ok(n) => tracing::info!("Deleted {n} AI job(s) and file(s) older than 7 days"),
        Err(e) => tracing::warn!(error = %e, "Could not delete old AI jobs and files"),
    }
}
