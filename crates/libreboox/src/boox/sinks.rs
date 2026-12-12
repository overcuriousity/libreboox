//! Answers that keep the tablet quiet, and the record of what it asked for.
//!
//! The record holds the method, the path template (see [`super::recorded`]), a category, a count and
//! two times. It never reads the body, the query, a header or the client address.

use std::time::{SystemTime, UNIX_EPOCH};

use aes::cipher::{BlockCipherEncrypt, KeyInit};
use aes::{Aes128, Block};
use axum::Json;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use md5::{Digest, Md5};
use oc_kit::OcError;
use serde_json::json;

use super::{envelope, recorded};
use crate::error::Error;
use crate::store::Store;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Telemetry,
    Refused,
    Unknown,
}

impl Category {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Telemetry => "telemetry",
            Self::Refused => "refused",
            Self::Unknown => "unknown",
        }
    }
}

/// Distinct (method, template) rows kept. Later new ones are counted in the overflow row, which does
/// not count toward the cap.
pub const MAX_ROWS: i64 = 2000;
const OVERFLOW_METHOD: &str = "*";
const OVERFLOW_TEMPLATE: &str = "{overflow}";
const OVERFLOW_CATEGORY: &str = "overflow";
/// Longest method stored; HTTP allows any token.
const METHOD_MAX: usize = 16;

/// Records one request. Best effort: a failure is logged with the category only and never changes
/// the answer.
pub async fn record(store: &Store, method: &Method, path: &str, category: Category) {
    if let Err(e) = try_record(store, method, path, category).await {
        tracing::warn!(route = category.as_str(), error = %e, "Could not record a request.");
    }
}

/// Records the request and answers `404` in the envelope (telemetry and refused routes).
pub async fn refuse(store: &Store, method: &Method, path: &str, category: Category) -> Response {
    record(store, method, path, category).await;
    envelope::fail(StatusCode::NOT_FOUND)
}

async fn try_record(store: &Store, method: &Method, path: &str, category: Category) -> Result<(), Error> {
    let method = truncate(method.as_str(), METHOD_MAX);
    let tpl = recorded(path);
    let cat = category.as_str();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    // One statement, so the count and the insert see the same table (SQLite serialises writers).
    let done = sqlx::query!(
        r#"INSERT INTO unknown_request (method, template, category, count, first_seen, last_seen)
           SELECT ?1, ?2, ?3, 1, ?4, ?4
           WHERE EXISTS (SELECT 1 FROM unknown_request WHERE method = ?1 AND template = ?2)
              OR (SELECT COUNT(*) FROM unknown_request WHERE NOT (method = ?5 AND template = ?6)) < ?7
           ON CONFLICT (method, template) DO UPDATE SET count = count + 1, last_seen = excluded.last_seen"#,
        method,
        tpl,
        cat,
        now,
        OVERFLOW_METHOD,
        OVERFLOW_TEMPLATE,
        MAX_ROWS,
    )
    .execute(store.pool())
    .await
    .map_err(OcError::from)?;
    if done.rows_affected() == 0 {
        sqlx::query!(
            r#"INSERT INTO unknown_request (method, template, category, count, first_seen, last_seen)
               VALUES (?1, ?2, ?3, 1, ?4, ?4)
               ON CONFLICT (method, template) DO UPDATE SET count = count + 1, last_seen = excluded.last_seen"#,
            OVERFLOW_METHOD,
            OVERFLOW_TEMPLATE,
            OVERFLOW_CATEGORY,
            now,
        )
        .execute(store.pool())
        .await
        .map_err(OcError::from)?;
    }
    Ok(())
}

/// Rewrites stored rows whose template the current collapse would record differently (rows from
/// before it dropped device identifiers): each merges into its new template, counts added, the
/// earliest first and latest last seen kept. Runs at every start; the table holds at most 2001 rows.
pub async fn scrub(store: &Store) -> Result<usize, Error> {
    let rows = sqlx::query!(
        r#"SELECT method AS "method!", template AS "template!" FROM unknown_request
           WHERE NOT (method = ?1 AND template = ?2)"#,
        OVERFLOW_METHOD,
        OVERFLOW_TEMPLATE,
    )
    .fetch_all(store.pool())
    .await
    .map_err(OcError::from)?;
    let stale: Vec<(String, String, String)> = rows
        .into_iter()
        .filter_map(|r| {
            let fresh = recorded(&r.template);
            (fresh != r.template).then_some((r.method, r.template, fresh))
        })
        .collect();
    if stale.is_empty() {
        return Ok(0);
    }
    let mut tx = store.pool().begin().await.map_err(OcError::from)?;
    for (method, old, fresh) in &stale {
        sqlx::query!(
            r#"INSERT INTO unknown_request (method, template, category, count, first_seen, last_seen)
               SELECT method, ?3, category, count, first_seen, last_seen FROM unknown_request
               WHERE method = ?1 AND template = ?2
               ON CONFLICT (method, template) DO UPDATE SET
                   count = count + excluded.count,
                   first_seen = MIN(first_seen, excluded.first_seen),
                   last_seen = MAX(last_seen, excluded.last_seen)"#,
            method,
            old,
            fresh,
        )
        .execute(&mut *tx)
        .await
        .map_err(OcError::from)?;
        sqlx::query!("DELETE FROM unknown_request WHERE method = ? AND template = ?", method, old)
            .execute(&mut *tx)
            .await
            .map_err(OcError::from)?;
    }
    tx.commit().await.map_err(OcError::from)?;
    Ok(stale.len())
}

pub const CLOUD_CERTIFICATES_KEY: &str = "libreboox-cloud-storage";
const CLOUD_PROVIDER_LIST: &str = r#"{"certificates":[]}"#;

/// The cloud-data host's answer to `GET …/certificates/findByNameWithKey?name=cloudStorageV2` (or
/// `cloudStorage`), without the envelope (Alexandria `cloud_certificates.go`, `privacy.go:37-45`). The
/// Library's WebDAV and other cloud accounts refuse to start without it. The list is empty, so every
/// provider uses the firmware's built-in defaults and no vendor application key is handed out.
/// `None` for any other name: the caller refuses it.
pub fn cloud_certificates(query: Option<&str>) -> Option<Response> {
    let name =
        url::form_urlencoded::parse(query.unwrap_or("").as_bytes()).find(|(k, _)| k == "name").map(|(_, v)| v)?;
    if name != "cloudStorageV2" && name != "cloudStorage" {
        return None;
    }
    let cert = aes_ecb_hex(CLOUD_CERTIFICATES_KEY, CLOUD_PROVIDER_LIST);
    Some(Json(json!({"cert": cert, "key": CLOUD_CERTIFICATES_KEY})).into_response())
}

/// The firmware's `AESEncryptUtils.encrypt`: AES-128 keyed with MD5(key), ECB, PKCS#5 padding,
/// lowercase hex. ECB is what the firmware speaks; the plaintext is public anyway.
fn aes_ecb_hex(key: &str, plain: &str) -> String {
    let cipher = Aes128::new(&Md5::digest(key.as_bytes()));
    let mut data = plain.as_bytes().to_vec();
    let pad = 16 - data.len() % 16;
    data.resize(data.len() + pad, pad as u8);
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.as_chunks::<16>().0 {
        let mut block = Block::from(*chunk);
        cipher.encrypt_block(&mut block);
        out.extend_from_slice(&block);
    }
    hex::encode(out)
}

fn truncate(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_certificates_known_answer() {
        // Cross-checked with: openssl enc -aes-128-ecb -K $(printf %s libreboox-cloud-storage | md5sum)
        assert_eq!(
            aes_ecb_hex(CLOUD_CERTIFICATES_KEY, CLOUD_PROVIDER_LIST),
            "f89a01feb2d502bedd58945b78538c3a8610d6a2e6516db580c19d2df5881f93"
        );
        // Alexandria's vector, for its key.
        assert_eq!(
            aes_ecb_hex("alexandria-cloud-storage", CLOUD_PROVIDER_LIST),
            "e3f43d4313d00215e9aaec03359ba96a67d03d6e0a1dc14e5d843d70119e8f19"
        );
    }
}
