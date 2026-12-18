//! The Sync Gateway half of a backup: every document (tombstones included) as one JSON line, and
//! the way back.

use std::path::Path;

use serde_json::Value;
use tokio::fs::File;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};

use crate::error::Error;
use crate::gateway::Client;

/// Documents per page of the changes feed.
const PAGE: u32 = 500;
/// An import batch ends at this many documents ...
const BATCH_DOCS: usize = 100;
/// ... or this many bytes of JSON, whichever comes first.
const BATCH_BYTES: usize = 8 << 20;

fn io(what: &str) -> impl Fn(std::io::Error) -> Error + '_ {
    move |_| Error::Config(format!("The Gateway documents file could not be {what}."))
}

/// Writes every document to `out`, one per line; returns how many.
pub async fn export_to(gw: &Client, out: &Path) -> Result<u64, Error> {
    let mut w = BufWriter::new(File::create(out).await.map_err(io("created"))?);
    let (mut since, mut count) = (String::new(), 0u64);
    loop {
        let (revs, next) = gw.doc_revs(&since, PAGE).await?;
        if next == since {
            break;
        }
        for r in &revs {
            let doc = gw.export_doc(r).await?;
            let mut line = serde_json::to_vec(&doc)
                .map_err(|_| Error::Gateway("A Sync Gateway document could not be written.".into()))?;
            line.push(b'\n');
            w.write_all(&line).await.map_err(io("written"))?;
            count += 1;
        }
        since = next;
    }
    w.flush().await.map_err(io("written"))?;
    Ok(count)
}

/// Imports the documents of `path` in batches; returns how many.
pub async fn import_from(gw: &Client, path: &Path) -> Result<u64, Error> {
    import_batched(gw, path, BATCH_DOCS, BATCH_BYTES).await
}

/// [`import_from`] with its limits given: a batch holds at most `max_docs` documents and, unless it
/// is one document alone, `max_bytes` of JSON.
pub async fn import_batched(gw: &Client, path: &Path, max_docs: usize, max_bytes: usize) -> Result<u64, Error> {
    import_batched_with(gw, path, max_docs, max_bytes, || {}).await
}

/// [`import_batched`], calling `tick` before each batch: a slow import shows it is still going.
async fn import_batched_with(
    gw: &Client,
    path: &Path,
    max_docs: usize,
    max_bytes: usize,
    mut tick: impl FnMut(),
) -> Result<u64, Error> {
    let mut lines = BufReader::new(File::open(path).await.map_err(io("opened"))?).lines();
    let (mut batch, mut bytes, mut count) = (Vec::new(), 0usize, 0u64);
    while let Some(line) = lines.next_line().await.map_err(io("read"))? {
        if line.is_empty() {
            continue;
        }
        let doc: Value = serde_json::from_str(&line)
            .map_err(|_| Error::Config("The Gateway documents file holds a line that is not a document.".into()))?;
        if !batch.is_empty() && (batch.len() >= max_docs || bytes + line.len() > max_bytes) {
            tick();
            gw.import_docs(&batch).await?;
            batch.clear();
            bytes = 0;
        }
        bytes += line.len();
        batch.push(doc);
        count += 1;
    }
    tick();
    gw.import_docs(&batch).await?;
    Ok(count)
}

/// Purges every document, then imports `path`; returns how many were imported.
pub async fn replace_with(gw: &Client, path: &Path) -> Result<u64, Error> {
    replace_with_ticks(gw, path, || {}).await
}

/// [`replace_with`], calling `tick` before the purge and before each import batch (at start, to
/// ask systemd for more time as long as the import moves).
pub async fn replace_with_ticks(gw: &Client, path: &Path, mut tick: impl FnMut()) -> Result<u64, Error> {
    tick();
    gw.purge_all().await?;
    import_batched_with(gw, path, BATCH_DOCS, BATCH_BYTES, tick).await
}
