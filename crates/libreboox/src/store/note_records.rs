//! The tablet's reading records that carry a page-name map, one row per Sync Gateway document, and
//! the map each book uses: the newest live record's (`reader_note_map`).

use oc_kit::OcError;

use super::Store;
use crate::error::Error;

impl Store {
    /// Stores the live record `doc_id` of `book_id` and recomputes the book's map.
    pub async fn put_note_record(
        &self,
        doc_id: &str,
        book_id: &str,
        updated_at: i64,
        map_json: &str,
    ) -> Result<(), Error> {
        let mut tx = self.pool().begin().await.map_err(OcError::from)?;
        let old = sqlx::query_scalar!("SELECT book_id FROM reader_note_record WHERE doc_id = ?", doc_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(OcError::from)?;
        sqlx::query!(
            "INSERT INTO reader_note_record (doc_id, book_id, updated_at, map_json) VALUES (?, ?, ?, ?)
             ON CONFLICT(doc_id) DO UPDATE SET book_id = excluded.book_id, updated_at = excluded.updated_at,
               map_json = excluded.map_json",
            doc_id,
            book_id,
            updated_at,
            map_json
        )
        .execute(&mut *tx)
        .await
        .map_err(OcError::from)?;
        if let Some(old) = old.filter(|b| b != book_id) {
            refresh_note_map(&mut tx, &old).await?;
        }
        refresh_note_map(&mut tx, book_id).await?;
        tx.commit().await.map_err(OcError::from)?;
        Ok(())
    }

    /// The record `doc_id` was deleted or is no longer live (or lost its map): forgotten, and its
    /// book's map recomputed. Nothing happens for a record that was not stored.
    pub async fn drop_note_record(&self, doc_id: &str) -> Result<(), Error> {
        let mut tx = self.pool().begin().await.map_err(OcError::from)?;
        let book = sqlx::query_scalar!("DELETE FROM reader_note_record WHERE doc_id = ? RETURNING book_id", doc_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(OcError::from)?;
        if let Some(book) = book {
            refresh_note_map(&mut tx, &book).await?;
        }
        tx.commit().await.map_err(OcError::from)?;
        Ok(())
    }
}

/// Sets the book's map to its newest record's (ties: the smallest document id), or removes it
/// when the book has no record left.
async fn refresh_note_map(tx: &mut sqlx::SqliteConnection, book_id: &str) -> Result<(), Error> {
    let newest = sqlx::query!(
        "SELECT map_json, updated_at FROM reader_note_record WHERE book_id = ?
         ORDER BY updated_at DESC, doc_id LIMIT 1",
        book_id
    )
    .fetch_optional(&mut *tx)
    .await
    .map_err(OcError::from)?;
    match newest {
        Some(n) => {
            sqlx::query!(
                "INSERT INTO reader_note_map (book_id, map_json, updated_at) VALUES (?, ?, ?)
                 ON CONFLICT(book_id) DO UPDATE SET map_json = excluded.map_json, updated_at = excluded.updated_at",
                book_id,
                n.map_json,
                n.updated_at
            )
            .execute(&mut *tx)
            .await
            .map_err(OcError::from)?;
        }
        None => {
            sqlx::query!("DELETE FROM reader_note_map WHERE book_id = ?", book_id)
                .execute(&mut *tx)
                .await
                .map_err(OcError::from)?;
        }
    }
    Ok(())
}
