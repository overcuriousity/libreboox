//! Conversation storage (R§4): conversations and their records, kept until the tablet deletes them.
//!
//! Values are the tablet's beans as JSON with R§4's field names: `ConversationModel` and
//! `ConversationRecordModel`, each with the `BaseSyncModel` fields `uniqueId`, `dbId` (always `""`),
//! `createdAt`, `updatedAt` (milliseconds) and `user` (the installation uid). Ids are the tablet's
//! own or, when it sends none, 32 hex characters.

use oc_kit::OcError;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};

use crate::ai::jobs::new_id;
use crate::error::Error;
use crate::store::Store;

/// A record's status: answered.
pub const STATUS_DONE: i64 = 0;
/// A record's status: the tablet interrupted the answer.
pub const STATUS_INTERRUPTED: i64 = 5;
/// The largest page the list queries return.
const PAGE_MAX: i64 = 1000;

/// The tablet's `ConversationInfoBean` (R§4), as `POST`/`PUT service/ai/conversation` send it.
/// Fields the tablet adds (`createAt`, `selected`) are ignored; a missing, `null` or numeric text
/// field reads as text, so a firmware that changes one does not fail the call.
#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ConversationIn {
    #[serde(deserialize_with = "lenient")]
    pub unique_id: String,
    #[serde(deserialize_with = "lenient")]
    pub name: String,
    #[serde(deserialize_with = "lenient")]
    pub doc_id: String,
    #[serde(deserialize_with = "lenient")]
    pub engine: String,
    #[serde(deserialize_with = "lenient")]
    pub model: String,
    /// The `bookInfo` object (`systemPrompt`, `author`, `bookName`, …), kept as sent. Anything but
    /// an object (or a string holding one) counts as absent.
    pub book_info: Value,
}

fn lenient<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::String(s) => s,
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    })
}

/// `bookInfo` as stored, or `None` when the bean carries none.
fn book_info_text(v: &Value) -> Option<String> {
    match v {
        Value::Object(_) => Some(v.to_string()),
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(o @ Value::Object(_)) => Some(o.to_string()),
            _ => None,
        },
        _ => None,
    }
}

struct ConversationRow {
    id: String,
    name: String,
    doc_id: String,
    engine: String,
    model: String,
    book_info: String,
    created_at: i64,
    updated_at: i64,
}

fn conversation_model(uid: &str, r: ConversationRow) -> Value {
    let book: Value = serde_json::from_str(&r.book_info).unwrap_or_else(|_| json!({}));
    json!({
        "uniqueId": r.id,
        "dbId": "",
        "createdAt": r.created_at.saturating_mul(1000),
        "updatedAt": r.updated_at.saturating_mul(1000),
        "user": uid,
        "name": r.name,
        "docId": r.doc_id,
        "engine": r.engine,
        "model": r.model,
        "bookInfo": book,
    })
}

struct RecordRow {
    id: String,
    conversation: String,
    account: String,
    content: String,
    status: i64,
    fields: String,
    created_at: i64,
    updated_at: i64,
}

/// A `ConversationRecordModel`: every R§4 field with an empty default, then the record's stored
/// `fields`, then the columns (which the fields cannot override).
fn record_model(uid: &str, r: RecordRow) -> Value {
    let mut m = Map::new();
    for (k, v) in [
        ("action", json!("")),
        ("engine", json!("")),
        ("fileUrl", json!("")),
        ("followUpQuestions", json!([])),
        ("highlightAroundContext", json!("")),
        ("highlightText", json!("")),
        ("highlightType", json!("")),
        ("model", json!("")),
        ("ossFileUrl", json!("")),
        ("recordType", json!(0)),
        ("relationDocId", json!("")),
        ("scene", json!("")),
        ("userRecord", json!("")),
    ] {
        m.insert(k.to_owned(), v);
    }
    if let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(&r.fields) {
        m.extend(fields);
    }
    for (k, v) in [
        ("uniqueId", json!(r.id)),
        ("dbId", json!("")),
        ("createdAt", json!(r.created_at.saturating_mul(1000))),
        ("updatedAt", json!(r.updated_at.saturating_mul(1000))),
        ("user", json!(uid)),
        ("account", json!(r.account)),
        ("content", json!(r.content)),
        ("conversation", json!(r.conversation)),
        ("status", json!(r.status)),
    ] {
        m.insert(k.to_owned(), v);
    }
    Value::Object(m)
}

impl Store {
    async fn ai_conversation_row(&self, id: &str) -> Result<Option<ConversationRow>, Error> {
        let r = sqlx::query_as!(
            ConversationRow,
            r#"SELECT id AS "id!", name AS "name!", doc_id AS "doc_id!", engine AS "engine!", model AS "model!",
                      book_info AS "book_info!", created_at AS "created_at!", updated_at AS "updated_at!"
               FROM ai_conversation WHERE id = ?"#,
            id
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(r)
    }

    /// Creates or updates a conversation; its `ConversationModel`. The id is `id` (a `PUT`), else
    /// the bean's `uniqueId`, else a new one. On update, an empty text field and a missing
    /// `bookInfo` keep what is stored (a rename sends only the name).
    pub async fn ai_conversation_put(&self, id: Option<&str>, c: &ConversationIn) -> Result<Value, Error> {
        let id = match id.filter(|i| !i.is_empty()) {
            Some(i) => i.to_owned(),
            None if !c.unique_id.is_empty() => c.unique_id.clone(),
            None => new_id(),
        };
        let book = book_info_text(&c.book_info);
        let now = self.now();
        sqlx::query!(
            r#"INSERT INTO ai_conversation (id, name, doc_id, engine, model, book_info, created_at, updated_at)
               VALUES (?1, ?2, ?3, ?4, ?5, COALESCE(?6, '{}'), ?7, ?7)
               ON CONFLICT (id) DO UPDATE SET
                 name = CASE WHEN ?2 = '' THEN name ELSE ?2 END,
                 doc_id = CASE WHEN ?3 = '' THEN doc_id ELSE ?3 END,
                 engine = CASE WHEN ?4 = '' THEN engine ELSE ?4 END,
                 model = CASE WHEN ?5 = '' THEN model ELSE ?5 END,
                 book_info = COALESCE(?6, book_info),
                 updated_at = ?7"#,
            id,
            c.name,
            c.doc_id,
            c.engine,
            c.model,
            book,
            now
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        let row = self
            .ai_conversation_row(&id)
            .await?
            .ok_or_else(|| OcError::internal("a conversation vanished while it was stored"))?;
        Ok(conversation_model(self.uid(), row))
    }

    /// Creates the conversation `id` named `name` unless it exists (a stream may start one the
    /// tablet never created).
    pub async fn ai_conversation_ensure(&self, id: &str, name: &str) -> Result<(), Error> {
        let now = self.now();
        sqlx::query!(
            "INSERT INTO ai_conversation (id, name, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT (id) DO NOTHING",
            id,
            name,
            now
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// Conversations whose name contains `query` (ASCII case ignored; empty: all), most recently
    /// updated first: up to `page_size` (1 to 1000) after the conversation `before` (none, or an
    /// unknown id: from the start), and how many match in all.
    pub async fn ai_conversations(
        &self,
        before: Option<&str>,
        page_size: i64,
        query: &str,
    ) -> Result<(i64, Vec<Value>), Error> {
        let size = page_size.clamp(1, PAGE_MAX);
        let count = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "n!: i64" FROM ai_conversation WHERE ?1 = '' OR instr(lower(name), lower(?1)) > 0"#,
            query
        )
        .fetch_one(self.pool())
        .await
        .map_err(OcError::from)?;
        let cursor = match before {
            Some(b) => self.ai_conversation_row(b).await?.map(|r| (r.updated_at, r.id)),
            None => None,
        };
        let (cur_at, cur_id) = cursor.map_or((None, None), |(a, i)| (Some(a), Some(i)));
        let rows = sqlx::query_as!(
            ConversationRow,
            r#"SELECT id AS "id!", name AS "name!", doc_id AS "doc_id!", engine AS "engine!", model AS "model!",
                      book_info AS "book_info!", created_at AS "created_at!", updated_at AS "updated_at!"
               FROM ai_conversation
               WHERE (?1 = '' OR instr(lower(name), lower(?1)) > 0)
                 AND (?2 IS NULL OR updated_at < ?2 OR (updated_at = ?2 AND id < ?3))
               ORDER BY updated_at DESC, id DESC LIMIT ?4"#,
            query,
            cur_at,
            cur_id,
            size
        )
        .fetch_all(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok((count, rows.into_iter().map(|r| conversation_model(self.uid(), r)).collect()))
    }

    /// Deletes the conversation `id` with its records, or with `None` every conversation.
    pub async fn ai_conversation_delete(&self, id: Option<&str>) -> Result<(), Error> {
        match id {
            Some(id) => sqlx::query!("DELETE FROM ai_conversation WHERE id = ?", id).execute(self.pool()).await,
            None => sqlx::query!("DELETE FROM ai_conversation").execute(self.pool()).await,
        }
        .map_err(OcError::from)?;
        Ok(())
    }

    /// Adds a record (`account` is `user` or `ai`) after the conversation's last one, status done;
    /// its id. `fields` (an object; anything else counts as `{}`) holds the bean's other fields,
    /// such as `action`, `scene`, `engine`, `model`, `recordType`, `userRecord`. The conversation
    /// must exist ([`Store::ai_conversation_ensure`]); its `updatedAt` moves to now.
    pub async fn ai_record_add(
        &self,
        conversation: &str,
        account: &str,
        content: &str,
        fields: &Value,
    ) -> Result<String, Error> {
        let id = new_id();
        let fields = if fields.is_object() { fields.to_string() } else { "{}".to_owned() };
        let now = self.now();
        let mut tx = self.pool().begin().await.map_err(OcError::from)?;
        sqlx::query!(
            "INSERT INTO ai_record (id, conversation, seq, account, content, status, fields, created_at, updated_at)
             SELECT ?1, ?2, COALESCE(MAX(seq), 0) + 1, ?3, ?4, 0, ?5, ?6, ?6 FROM ai_record WHERE conversation = ?2",
            id,
            conversation,
            account,
            content,
            fields,
            now
        )
        .execute(&mut *tx)
        .await
        .map_err(OcError::from)?;
        sqlx::query!("UPDATE ai_conversation SET updated_at = ? WHERE id = ?", now, conversation)
            .execute(&mut *tx)
            .await
            .map_err(OcError::from)?;
        tx.commit().await.map_err(OcError::from)?;
        Ok(id)
    }

    /// Stores a record's final text, its status ([`STATUS_DONE`], [`STATUS_INTERRUPTED`]) and its
    /// `followUpQuestions`.
    pub async fn ai_record_finish(
        &self,
        id: &str,
        content: &str,
        status: i64,
        follow_ups: &[String],
    ) -> Result<(), Error> {
        let follow = Value::from(follow_ups.to_vec()).to_string();
        let now = self.now();
        sqlx::query!(
            "UPDATE ai_record SET content = ?1, status = ?2, fields = json_set(fields, '$.followUpQuestions', json(?3)),
                    updated_at = ?4
             WHERE id = ?5",
            content,
            status,
            follow,
            now,
            id
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// Records of `conversation`, newest first: up to `page_size` (1 to 1000) older than the
    /// record `before` (none, or not a record of this conversation: from the newest), and how many
    /// the conversation holds.
    pub async fn ai_records(
        &self,
        conversation: &str,
        before: Option<&str>,
        page_size: i64,
    ) -> Result<(i64, Vec<Value>), Error> {
        let size = page_size.clamp(1, PAGE_MAX);
        let count =
            sqlx::query_scalar!(r#"SELECT COUNT(*) AS "n!: i64" FROM ai_record WHERE conversation = ?"#, conversation)
                .fetch_one(self.pool())
                .await
                .map_err(OcError::from)?;
        let cursor = match before {
            Some(b) => sqlx::query_scalar!(
                r#"SELECT seq AS "seq!" FROM ai_record WHERE id = ? AND conversation = ?"#,
                b,
                conversation
            )
            .fetch_optional(self.pool())
            .await
            .map_err(OcError::from)?,
            None => None,
        };
        let rows = sqlx::query_as!(
            RecordRow,
            r#"SELECT id AS "id!", conversation AS "conversation!", account AS "account!", content AS "content!",
                      status AS "status!", fields AS "fields!", created_at AS "created_at!", updated_at AS "updated_at!"
               FROM ai_record WHERE conversation = ?1 AND (?2 IS NULL OR seq < ?2)
               ORDER BY seq DESC LIMIT ?3"#,
            conversation,
            cursor,
            size
        )
        .fetch_all(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok((count, rows.into_iter().map(|r| record_model(self.uid(), r)).collect()))
    }

    /// Deletes the record `id` if it belongs to `conversation`.
    pub async fn ai_record_delete(&self, conversation: &str, id: &str) -> Result<(), Error> {
        sqlx::query!("DELETE FROM ai_record WHERE id = ? AND conversation = ?", id, conversation)
            .execute(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(())
    }
}
