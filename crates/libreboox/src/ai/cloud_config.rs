//! The `aliyunAI` cloud-config document (R§6.1): where the tablet uploads a book for the summary
//! (`baseUrl`, libreboox's public base) and the key it sends (`apiKey`, the files key, secret
//! `ai:files-key`). It is the only secret the tablet gets, by design.
//!
//! The document `<uid>-cloudconfig-aliyunAI` lives in Sync Gateway, scope `<uid>-MESSAGE` (the
//! message channel the tablet replicates). The tablet picks it by `msgType` 4, `key` `aliyunAI`,
//! `clusterLang` (the cluster's `lang`), `configStatus`/`active` 1 and the newest `updatedAt`
//! (proven); the other fields and the channel follow the message documents seen so far (inferred).
//!
//! Published at start ([`publish_at_start`]), after the owner saves the AI endpoint
//! ([`publish_soon`]) and after a device revoke rotates the key ([`rotate_key`]). With the book
//! summary not set up the document is off: `configStatus` 0, `active` 0, `content` `"{}"`.
//! Publishing never logs the key, the document or its URL.

use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::app::AppState;
use crate::error::Error;
use crate::settings::{AI_FILES_KEY, Feature};
use crate::store::token;

/// The document's `key`.
pub const KEY: &str = "aliyunAI";
/// The document's `msgType` (cloud config).
pub const MSG_TYPE: i64 = 4;
/// The first publish at start waits at most this long; then it retries in the background.
const START_WAIT: Duration = Duration::from_secs(5);
/// Retries after a failed publish at start: this many, this far apart.
const START_RETRIES: u32 = 30;
const RETRY_EVERY: Duration = Duration::from_secs(60);

/// One publish at a time: each reads the document's revision before it writes.
static PUBLISHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The document id for installation `uid`.
pub fn doc_id(uid: &str) -> String {
    format!("{uid}-cloudconfig-{KEY}")
}

/// The files key, created on first use (43 URL-safe characters).
pub async fn files_key(st: &AppState) -> Result<String, Error> {
    if let Some(k) = st.store.secret(AI_FILES_KEY).await? {
        return Ok(k);
    }
    let k = token();
    st.store.set_secret(AI_FILES_KEY, &k).await?;
    Ok(k)
}

/// Whether `presented` is the current files key (compared in constant time; no key: never).
pub async fn key_matches(st: &AppState, presented: &str) -> Result<bool, Error> {
    let Some(k) = st.store.secret(AI_FILES_KEY).await? else {
        return Ok(false);
    };
    let (a, b) = (Sha256::digest(k.as_bytes()), Sha256::digest(presented.as_bytes()));
    Ok(a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0)
}

/// Whether the book summary has a model (and so an endpoint).
fn set_up(st: &AppState) -> bool {
    st.settings.current().ai.model_for(Feature::Summary).is_some()
}

/// The document as it should be now, without times.
async fn document(st: &AppState) -> Result<Value, Error> {
    let uid = st.store.uid().to_owned();
    let lang = crate::boox::cluster::cluster(&st.cfg, &uid, &st.store.bucket())["lang"].clone();
    let (on, content) = if set_up(st) {
        let base = format!("{}/", st.cfg.base());
        (1, json!({"baseUrl": base, "apiKey": files_key(st).await?}).to_string())
    } else {
        (0, "{}".to_owned())
    };
    let id = doc_id(&uid);
    Ok(json!({
        "user": uid,
        "dbId": format!("{uid}-MESSAGE"),
        "uniqueId": id,
        "msgType": MSG_TYPE,
        "key": KEY,
        "clusterLang": lang,
        "configStatus": on,
        "active": on,
        "content": content,
    }))
}

/// Writes the document unless Sync Gateway already holds the same one (then `updatedAt` stays).
pub async fn publish(st: &AppState) -> Result<(), Error> {
    let _one = PUBLISHING.lock().await;
    let mut doc = document(st).await?;
    let id = doc_id(st.store.uid());
    let old = st.gateway.get_doc(&id).await?;
    let same =
        old.as_ref().is_some_and(|o| doc.as_object().is_some_and(|d| d.iter().all(|(k, v)| o.get(k) == Some(v))));
    if same {
        return Ok(());
    }
    let now = st.store.now().saturating_mul(1000);
    let created = old.as_ref().and_then(|o| o["createdAt"].as_i64()).unwrap_or(now);
    if let Some(d) = doc.as_object_mut() {
        d.insert("createdAt".into(), json!(created));
        d.insert("updatedAt".into(), json!(now));
    }
    st.gateway.put_doc(&id, &doc).await
}

/// [`publish`] in the background: now, then (after a failure) every minute up to
/// [`START_RETRIES`] times; the last failure is logged (kind only).
pub fn publish_soon(st: &AppState) {
    let st = st.clone();
    tokio::spawn(async move { retrying(&st, Duration::ZERO, RETRY_EVERY, START_RETRIES).await });
}

/// The publish at start: one attempt of at most [`START_WAIT`]; when it fails, retried in the
/// background every minute (Sync Gateway may start after libreboox) until it succeeds.
pub async fn publish_at_start(st: &AppState) {
    if let Ok(Ok(())) = tokio::time::timeout(START_WAIT, publish(st)).await {
        return;
    }
    let st = st.clone();
    tokio::spawn(async move { retrying(&st, RETRY_EVERY, RETRY_EVERY, START_RETRIES).await });
}

/// Publishes after `first`, then after each failure waits `every`, at most `retries` more times.
async fn retrying(st: &AppState, first: Duration, every: Duration, retries: u32) -> bool {
    tokio::time::sleep(first).await;
    let mut tries = 0;
    loop {
        match publish(st).await {
            Ok(()) => return true,
            Err(e) if tries == retries => {
                tracing::warn!("Could not publish the book summary settings to the tablet: {e}");
                return false;
            }
            Err(_) => {}
        }
        tries += 1;
        tokio::time::sleep(every).await;
    }
}

/// Replaces the files key (a revoked tablet's copy stops working at once) and republishes the
/// document in the background. Without a key there is nothing to rotate.
pub async fn rotate_key(st: &AppState) -> Result<(), Error> {
    if st.store.secret(AI_FILES_KEY).await?.is_none() {
        return Ok(());
    }
    st.store.set_secret(AI_FILES_KEY, &token()).await?;
    publish_soon(st);
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::gateway::fake::FakeGateway;

    async fn state(dir: &std::path::Path, fake: &FakeGateway) -> AppState {
        let path = dir.join("libreboox.toml");
        let toml = format!(
            "public_url = \"https://libreboox.test\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"{}\"\n",
            dir.join("data"),
            fake.url
        );
        std::fs::write(&path, toml).unwrap();
        AppState::open(crate::config::load(&path).unwrap()).await.unwrap()
    }

    async fn set_up_summary(st: &AppState) {
        st.settings
            .update(&st.store, |i| {
                i.ai.endpoints = vec![crate::settings::AiEndpoint {
                    id: "default".into(),
                    name: String::new(),
                    url: "https://ai.example/v1".parse().unwrap(),
                }];
                i.ai.models.chat = Some(crate::settings::ModelRef::new("default", "c"));
            })
            .await
            .unwrap();
    }

    fn content(doc: &Value) -> Value {
        serde_json::from_str(doc["content"].as_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn doc_published_with_selectors() {
        let fake = FakeGateway::start("neocloud").await;
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), &fake).await;
        set_up_summary(&st).await;
        publish(&st).await.unwrap();
        let uid = st.store.uid().to_owned();
        let doc = fake.doc(&format!("{uid}-cloudconfig-aliyunAI")).unwrap();
        let cluster = crate::boox::cluster::cluster(&st.cfg, &uid, &st.store.bucket());
        assert_eq!(doc["msgType"], 4);
        assert_eq!(doc["key"], "aliyunAI");
        assert_eq!(doc["clusterLang"], cluster["lang"]);
        assert_eq!((doc["configStatus"].clone(), doc["active"].clone()), (json!(1), json!(1)));
        assert_eq!(doc["user"], uid.as_str());
        assert_eq!(doc["dbId"], format!("{uid}-MESSAGE"));
        assert_eq!(doc["uniqueId"], format!("{uid}-cloudconfig-aliyunAI"));
        let c = content(&doc);
        assert_eq!(c["baseUrl"], "https://libreboox.test/");
        assert!(c["baseUrl"].as_str().unwrap().ends_with('/'));
        let key = st.store.secret(AI_FILES_KEY).await.unwrap().unwrap();
        assert_eq!(c["apiKey"], key.as_str());
        assert!(key_matches(&st, &key).await.unwrap() && !key_matches(&st, "other").await.unwrap());
        let updated = doc["updatedAt"].as_i64().unwrap();
        assert_eq!(updated, st.store.now() * 1000);
        assert_eq!(doc["createdAt"], updated);
        // The same document again is not rewritten.
        publish(&st).await.unwrap();
        assert_eq!(fake.doc(&doc_id(&uid)).unwrap()["_rev"], doc["_rev"]);
    }

    #[tokio::test]
    async fn doc_disabled_when_not_set_up() {
        let fake = FakeGateway::start("neocloud").await;
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), &fake).await;
        publish(&st).await.unwrap();
        let doc = fake.doc(&doc_id(st.store.uid())).unwrap();
        assert_eq!((doc["configStatus"].clone(), doc["active"].clone()), (json!(0), json!(0)));
        assert_eq!(doc["content"], "{}");
        assert_eq!(st.store.secret(AI_FILES_KEY).await.unwrap(), None, "no key without the summary");
        // Set up, then off again: the published document follows, keeping its createdAt.
        set_up_summary(&st).await;
        publish(&st).await.unwrap();
        let on = fake.doc(&doc_id(st.store.uid())).unwrap();
        assert_eq!(on["active"], 1);
        st.settings
            .update(&st.store, |i| {
                i.ai.models.chat = None;
                i.ai.endpoints.clear();
            })
            .await
            .unwrap();
        publish(&st).await.unwrap();
        let off = fake.doc(&doc_id(st.store.uid())).unwrap();
        assert_eq!((off["configStatus"].clone(), off["content"].clone()), (json!(0), json!("{}")));
        assert_eq!(off["createdAt"], doc["createdAt"]);
        assert_eq!(off["_rev"], "3-fake");
    }

    #[tokio::test]
    async fn revoke_rotates_files_key() {
        let fake = FakeGateway::start("neocloud").await;
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), &fake).await;
        set_up_summary(&st).await;
        publish(&st).await.unwrap();
        let old = st.store.secret(AI_FILES_KEY).await.unwrap().unwrap();
        let code = st.store.issue_enrollment_code().await.unwrap();
        let device =
            st.store.enroll(&code, "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b", "s", "Go 10.3").await.unwrap().unwrap();
        assert!(crate::devices::revoke(&st, &device.device_id, crate::devices::Revoker::Owner).await.unwrap());
        let new = st.store.secret(AI_FILES_KEY).await.unwrap().unwrap();
        assert_ne!(new, old);
        assert!(!key_matches(&st, &old).await.unwrap());
        assert!(key_matches(&st, &new).await.unwrap());
        let id = doc_id(st.store.uid());
        let start = std::time::Instant::now();
        loop {
            let doc = fake.doc(&id).unwrap();
            if content(&doc)["apiKey"] == new.as_str() {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "the document still holds the old key");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // A second revoke of the same device changes nothing.
        assert!(!crate::devices::revoke(&st, &device.device_id, crate::devices::Revoker::Owner).await.unwrap());
        assert_eq!(st.store.secret(AI_FILES_KEY).await.unwrap().unwrap(), new);
    }

    #[tokio::test]
    async fn a_failed_publish_is_retried() {
        let fake = FakeGateway::start("neocloud").await;
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), &fake).await;
        set_up_summary(&st).await;
        fake.set_fail(true);
        let f = fake.clone();
        let heal = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            f.set_fail(false);
        });
        assert!(retrying(&st, Duration::ZERO, Duration::from_millis(50), 10).await);
        heal.await.unwrap();
        assert_eq!(fake.doc(&doc_id(st.store.uid())).unwrap()["active"], 1);
        fake.set_fail(true);
        assert!(!retrying(&st, Duration::ZERO, Duration::from_millis(1), 2).await);
    }

    #[tokio::test]
    async fn gateway_failure_is_an_error_without_the_key() {
        let fake = FakeGateway::start("neocloud").await;
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), &fake).await;
        set_up_summary(&st).await;
        fake.set_fail(true);
        let e = publish(&st).await.unwrap_err();
        let key = st.store.secret(AI_FILES_KEY).await.unwrap().unwrap();
        assert!(!e.to_string().contains(&key), "{e}");
    }
}
