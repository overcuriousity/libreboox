//! The cloud-config documents: what the tablet's apps look up to pick a service.
//!
//! - `aliyunAI` (R§6.1): where the tablet uploads a book for the summary (`baseUrl`, libreboox's
//!   public base) and the key it sends (`apiKey`, the files key, secret `ai:files-key`). It is the
//!   only key the tablet sends elsewhere than to the address it came with. Looked up by `key`.
//! - `feishuPageOCR`: the online OCR engine that calls libreboox (`boox::ai::ocr`). Looked up by
//!   `configType` `pageOcr`; its `key` names the engine, which takes no `content`.
//! - `aliyunNLP`: the speech engine for dictation, whose address (`wssUrl`) is libreboox's
//!   (`boox::ai::live`), with the speech key (secret `ai:speech-key`) in it. Looked up by
//!   `configType` `asr`.
//! - `feishuFY`: the translation engines the tablet offers. Looked up by `configType` `translate`;
//!   this one entry leaves only ONYX, whose calls reach libreboox (`boox::ai::translate`). Without
//!   it the tablet also offers Bing, and picks it unless its language is Chinese.
//!
//! A document `<uid>-cloudconfig-<key>` lives in Sync Gateway, scope `<uid>-MESSAGE` (the message
//! channel the tablet replicates). The tablet picks it by `msgType` 4, `key` or `configType`,
//! `clusterLang` (the cluster's `lang`), `configStatus`/`active` 1 and the newest `updatedAt`
//! (proven); the other fields and the channel follow the message documents seen so far (inferred).
//!
//! Published at start ([`publish_at_start`]), after the owner saves the AI models
//! or the OCR languages ([`publish_soon`]) and after a device revoke rotates the key
//! ([`rotate_key`]). With the book summary, OCR, dictation or translation not set up its document is
//! off: `configStatus` 0, `active` 0, `content` `"{}"`.
//! Publishing never logs the key, the document or its URL.
//!
//! The tablet decrypts every cloud-config `content` before it reads it
//! (`OnyxEncryptUtils.decryptCloudConfig`, proven from the vendor code): plain JSON there makes
//! its query fail. So `content` is always [`seal`]ed. The format (Android 7+, AES-256-CBC, no
//! padding) carries its own key, so it hides nothing: it is only what the tablet reads.

use std::time::Duration;

use aes::Aes256;
use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use rand::RngExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::app::AppState;
use crate::error::Error;
use crate::settings::{AI_FILES_KEY, AI_SPEECH_KEY, Feature};
use crate::store::token;

/// The book upload document's `key`.
pub const KEY: &str = "aliyunAI";
/// The OCR document's `key`: the engine whose calls go to the cluster's main API, so to libreboox.
pub const OCR_KEY: &str = "feishuPageOCR";
/// The dictation document's `key`: the engine that takes its address from the document.
pub const SPEECH_KEY: &str = "aliyunNLP";
/// The translation document's `key`: the ONYX engine, whose calls go to libreboox.
pub const TRANSLATE_KEY: &str = "feishuFY";
/// A document's `msgType` (cloud config).
pub const MSG_TYPE: i64 = 4;
/// The first publish at start waits at most this long; then it retries in the background.
const START_WAIT: Duration = Duration::from_secs(5);
/// Retries after a failed publish at start: this many, this far apart.
const START_RETRIES: u32 = 30;
const RETRY_EVERY: Duration = Duration::from_secs(60);

/// One publish at a time: each reads the document's revision before it writes.
static PUBLISHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The id of the document `key` for installation `uid`.
pub fn doc_id(uid: &str, key: &str) -> String {
    format!("{uid}-cloudconfig-{key}")
}

/// The files key, created on first use (43 URL-safe characters).
pub async fn files_key(st: &AppState) -> Result<String, Error> {
    created(st, AI_FILES_KEY).await
}

/// The secret `id`, created on first use.
async fn created(st: &AppState, id: &str) -> Result<String, Error> {
    if let Some(k) = st.store.secret(id).await? {
        return Ok(k);
    }
    let k = token();
    st.store.set_secret(id, &k).await?;
    Ok(k)
}

/// Whether `presented` is the current files key (compared in constant time; no key: never).
pub async fn key_matches(st: &AppState, presented: &str) -> Result<bool, Error> {
    matches_secret(st, AI_FILES_KEY, presented).await
}

/// [`key_matches`] for the speech key.
pub async fn speech_key_matches(st: &AppState, presented: &str) -> Result<bool, Error> {
    matches_secret(st, AI_SPEECH_KEY, presented).await
}

async fn matches_secret(st: &AppState, id: &str, presented: &str) -> Result<bool, Error> {
    let Some(k) = st.store.secret(id).await? else {
        return Ok(false);
    };
    let (a, b) = (Sha256::digest(k.as_bytes()), Sha256::digest(presented.as_bytes()));
    Ok(a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0)
}

/// Whether `f` has a model (and so an endpoint).
fn set_up(st: &AppState, f: Feature) -> bool {
    st.settings.current().ai.model_for(f).is_some()
}

/// `plain` in the tablet's cloud-config format: lowercase hex of a little-endian `u32` tail
/// length, then chunks of a little-endian `u32` index (from 0) and 32 bytes. The chunks in index
/// order hold the 32-byte key, the 16-byte IV, the AES-256-CBC ciphertext of `plain` padded with
/// spaces to whole blocks (JSON ignores them), then `tail` filler bytes up to a whole chunk.
pub fn seal(plain: &str) -> String {
    let mut rng = rand::rng();
    let (mut key, mut iv) = ([0u8; 32], [0u8; 16]);
    rng.fill(&mut key);
    rng.fill(&mut iv);
    let mut data = plain.as_bytes().to_vec();
    data.resize(data.len().div_ceil(16).max(1) * 16, b' ');
    let cipher = Aes256::new(&key.into());
    let mut payload = [key.as_slice(), iv.as_slice()].concat();
    let mut prev = iv;
    for chunk in data.as_chunks::<16>().0 {
        let mut block = aes::Block::from(std::array::from_fn::<u8, 16, _>(|i| chunk[i] ^ prev[i]));
        cipher.encrypt_block(&mut block);
        prev.copy_from_slice(&block);
        payload.extend_from_slice(&block);
    }
    let tail = (32 - payload.len() % 32) % 32;
    let mut filler = vec![0u8; tail];
    rng.fill(filler.as_mut_slice());
    payload.extend_from_slice(&filler);
    let mut out = (tail as u32).to_le_bytes().to_vec();
    for (i, part) in payload.as_chunks::<32>().0.iter().enumerate() {
        out.extend_from_slice(&(i as u32).to_le_bytes());
        out.extend_from_slice(part);
    }
    hex::encode(out)
}

/// What the tablet reads from a [`seal`]ed `content` (trailing spaces removed); `None` when it
/// is not in that format.
pub fn open(sealed: &str) -> Option<String> {
    let raw = hex::decode(sealed).ok()?;
    let tail = usize::try_from(u32::from_le_bytes(raw.get(..4)?.try_into().ok()?)).ok()?;
    let chunks = raw.get(4..)?;
    if chunks.is_empty() || chunks.len() % 36 != 0 {
        return None;
    }
    let mut parts: Vec<(u32, &[u8])> =
        chunks.as_chunks::<36>().0.iter().map(|c| (u32::from_le_bytes([c[0], c[1], c[2], c[3]]), &c[4..])).collect();
    parts.sort_by_key(|(i, _)| *i);
    if parts.iter().enumerate().any(|(n, (i, _))| usize::try_from(*i).ok() != Some(n)) {
        return None;
    }
    let payload: Vec<u8> = parts.iter().flat_map(|(_, p)| p.iter().copied()).collect();
    let body = payload.len().checked_sub(48 + tail).filter(|n| n % 16 == 0)?;
    let (key, rest) = payload.split_at(32);
    let (iv, rest) = rest.split_at(16);
    let cipher = Aes256::new(&<[u8; 32]>::try_from(key).ok()?.into());
    let mut prev: [u8; 16] = iv.try_into().ok()?;
    let mut plain = Vec::with_capacity(body);
    for chunk in rest[..body].as_chunks::<16>().0 {
        let mut block = aes::Block::from(*chunk);
        cipher.decrypt_block(&mut block);
        plain.extend(block.iter().zip(prev.iter()).map(|(b, p)| b ^ p));
        prev = *chunk;
    }
    let text = String::from_utf8(plain).ok()?;
    Some(text.trim_end_matches(' ').to_owned())
}

/// The `configType` the tablet looks a document up by, if it does.
fn config_type(key: &str) -> Option<&'static str> {
    match key {
        OCR_KEY => Some("pageOcr"),
        SPEECH_KEY => Some("asr"),
        TRANSLATE_KEY => Some("translate"),
        _ => None,
    }
}

/// The document `key` as it should be now, without times; `content` still plain.
async fn document(st: &AppState, key: &str) -> Result<Value, Error> {
    let uid = st.store.uid().to_owned();
    let lang = crate::boox::cluster::cluster(&st.cfg, &uid, &st.store.bucket())["lang"].clone();
    let ai = &st.settings.current().ai;
    let (on, content) = if key == OCR_KEY {
        (i64::from(!ai.ocr.is_empty()), "{}".to_owned())
    } else if key == SPEECH_KEY {
        if set_up(st, Feature::Transcription) {
            let url =
                format!("{}{}/{}", st.cfg.wss_base(), crate::boox::ai::live::PATH, created(st, AI_SPEECH_KEY).await?);
            (1, json!({"wssUrl": url}).to_string())
        } else {
            (0, "{}".to_owned())
        }
    } else if key == TRANSLATE_KEY {
        (i64::from(ai.model_for(Feature::Translation).is_some()), "{}".to_owned())
    } else if set_up(st, Feature::Summary) {
        let base = format!("{}/", st.cfg.base());
        (1, json!({"baseUrl": base, "apiKey": files_key(st).await?}).to_string())
    } else {
        (0, "{}".to_owned())
    };
    let id = doc_id(&uid, key);
    let mut doc = json!({
        "user": uid,
        "dbId": format!("{uid}-MESSAGE"),
        "uniqueId": id,
        "msgType": MSG_TYPE,
        "key": key,
        "clusterLang": lang,
        "configStatus": on,
        "active": on,
        "content": content,
    });
    if let Some(t) = config_type(key) {
        doc["configType"] = json!(t);
    }
    Ok(doc)
}

/// Writes each document unless Sync Gateway already holds the same one (then its `updatedAt` stays).
pub async fn publish(st: &AppState) -> Result<(), Error> {
    // A restore is replacing the Gateway documents: writing now would be purged or kept stale.
    if st.backup.is_restoring() {
        return Ok(());
    }
    let _one = PUBLISHING.lock().await;
    publish_one(st, KEY).await?;
    publish_one(st, OCR_KEY).await?;
    publish_one(st, SPEECH_KEY).await?;
    publish_one(st, TRANSLATE_KEY).await
}

async fn publish_one(st: &AppState, key: &str) -> Result<(), Error> {
    let mut doc = document(st, key).await?;
    let id = doc_id(st.store.uid(), key);
    let old = st.gateway.get_doc(&id).await?;
    // An engine not set up has no document to take back: the tablet finds none either way.
    if config_type(key).is_some() && old.is_none() && doc["active"] == 0 {
        return Ok(());
    }
    // `content` is compared as the tablet reads it: each seal is different.
    let same = old.as_ref().is_some_and(|o| {
        doc.as_object().is_some_and(|d| {
            d.iter().all(|(k, v)| match k.as_str() {
                "content" => o[k].as_str().and_then(open).as_deref() == v.as_str(),
                _ => o.get(k) == Some(v),
            })
        })
    });
    if same {
        return Ok(());
    }
    let sealed = seal(doc["content"].as_str().unwrap_or("{}"));
    doc["content"] = json!(sealed);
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
                tracing::warn!("Could not publish the AI settings to the tablet: {e}");
                return false;
            }
            Err(_) => {}
        }
        tries += 1;
        tokio::time::sleep(every).await;
    }
}

/// Replaces the files key and the speech key (a revoked tablet's copies stop working at once) and
/// republishes the documents in the background. A key that was never made is not made here.
pub async fn rotate_key(st: &AppState) -> Result<(), Error> {
    let mut rotated = false;
    for id in [AI_FILES_KEY, AI_SPEECH_KEY] {
        if st.store.secret(id).await?.is_some() {
            st.store.set_secret(id, &token()).await?;
            rotated = true;
        }
    }
    if rotated {
        publish_soon(st);
    }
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
        serde_json::from_str(&open(doc["content"].as_str().unwrap()).unwrap()).unwrap()
    }

    #[test]
    fn seal_round_trips_in_the_tablets_format() {
        for plain in ["{}", "{\"baseUrl\":\"https://x/\"}", &"é".repeat(40), &"a".repeat(64)] {
            let sealed = seal(plain);
            assert!(sealed.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
            let raw = hex::decode(&sealed).unwrap();
            assert_eq!((raw.len() - 4) % 36, 0, "whole chunks");
            let tail = u32::from_le_bytes(raw[..4].try_into().unwrap()) as usize;
            let payload = (raw.len() - 4) / 36 * 32;
            assert_eq!((payload - 48 - tail) % 16, 0, "whole blocks");
            assert!(payload - 48 - tail >= plain.len());
            assert_eq!(open(&sealed).as_deref(), Some(plain));
            assert_ne!(seal(plain), sealed, "a fresh key each time");
        }
        assert_eq!(open("{}"), None);
        assert_eq!(open(""), None);
    }

    #[tokio::test]
    async fn doc_published_with_selectors() {
        let fake = FakeGateway::start("neocloud").await;
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), &fake).await;
        set_up_summary(&st).await;
        let before = st.store.now();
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
        assert!((before * 1000..=st.store.now() * 1000).contains(&updated));
        assert_eq!(doc["createdAt"], updated);
        // The same document again is not rewritten.
        publish(&st).await.unwrap();
        assert_eq!(fake.doc(&doc_id(&uid, KEY)).unwrap()["_rev"], doc["_rev"]);
    }

    #[tokio::test]
    async fn doc_disabled_when_not_set_up() {
        let fake = FakeGateway::start("neocloud").await;
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), &fake).await;
        publish(&st).await.unwrap();
        let doc = fake.doc(&doc_id(st.store.uid(), KEY)).unwrap();
        assert_eq!((doc["configStatus"].clone(), doc["active"].clone()), (json!(0), json!(0)));
        assert_eq!(content(&doc), json!({}));
        assert_eq!(st.store.secret(AI_FILES_KEY).await.unwrap(), None, "no key without the summary");
        // Set up, then off again: the published document follows, keeping its createdAt.
        set_up_summary(&st).await;
        publish(&st).await.unwrap();
        let on = fake.doc(&doc_id(st.store.uid(), KEY)).unwrap();
        assert_eq!(on["active"], 1);
        st.settings
            .update(&st.store, |i| {
                i.ai.models.chat = None;
                i.ai.endpoints.clear();
            })
            .await
            .unwrap();
        publish(&st).await.unwrap();
        let off = fake.doc(&doc_id(st.store.uid(), KEY)).unwrap();
        assert_eq!((off["configStatus"].clone(), content(&off)), (json!(0), json!({})));
        assert_eq!(off["createdAt"], doc["createdAt"]);
        assert_eq!(off["_rev"], "3-fake");
    }

    /// The tablet looks up its translation engines by `configType`; the one entry leaves ONYX, whose
    /// calls reach libreboox, as the only choice.
    #[tokio::test]
    async fn the_translation_document_follows_the_model() {
        let fake = FakeGateway::start("neocloud").await;
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), &fake).await;
        let id = doc_id(st.store.uid(), TRANSLATE_KEY);
        publish(&st).await.unwrap();
        assert!(fake.doc(&id).is_none(), "nothing to take back");
        // Translation falls back to the chat model.
        set_up_summary(&st).await;
        publish(&st).await.unwrap();
        let on = fake.doc(&id).unwrap();
        assert_eq!((on["key"].clone(), on["configType"].clone()), (json!("feishuFY"), json!("translate")));
        assert_eq!((on["configStatus"].clone(), on["active"].clone()), (json!(1), json!(1)));
        assert_eq!(content(&on), json!({}), "sealed, and nothing in it");
        st.settings.update(&st.store, |i| i.ai.models.chat = None).await.unwrap();
        publish(&st).await.unwrap();
        let off = fake.doc(&id).unwrap();
        assert_eq!((off["configStatus"].clone(), off["active"].clone()), (json!(0), json!(0)));
    }

    #[tokio::test]
    async fn the_ocr_document_follows_the_languages() {
        let fake = FakeGateway::start("neocloud").await;
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), &fake).await;
        publish(&st).await.unwrap();
        let id = format!("{}-cloudconfig-feishuPageOCR", st.store.uid());
        assert!(fake.doc(&id).is_none(), "nothing to take back");
        st.settings.update(&st.store, |i| i.ai.ocr = vec!["deu".into()]).await.unwrap();
        publish(&st).await.unwrap();
        let on = fake.doc(&id).unwrap();
        assert_eq!((on["msgType"].clone(), on["key"].clone()), (json!(4), json!("feishuPageOCR")));
        assert_eq!(on["configType"], "pageOcr");
        assert_eq!((on["configStatus"].clone(), on["active"].clone()), (json!(1), json!(1)));
        assert_eq!(content(&on), json!({}));
        // Another language changes nothing for the tablet, and OCR leaves the book upload as it was.
        st.settings.update(&st.store, |i| i.ai.ocr = vec!["eng".into()]).await.unwrap();
        publish(&st).await.unwrap();
        assert_eq!(fake.doc(&id).unwrap()["_rev"], on["_rev"]);
        assert_eq!(fake.doc(&doc_id(st.store.uid(), KEY)).unwrap()["_rev"], "1-fake");
        st.settings.update(&st.store, |i| i.ai.ocr.clear()).await.unwrap();
        publish(&st).await.unwrap();
        let off = fake.doc(&id).unwrap();
        assert_eq!((off["configStatus"].clone(), off["active"].clone()), (json!(0), json!(0)));
    }

    #[tokio::test]
    async fn the_dictation_document_carries_the_address_and_follows_the_model() {
        let fake = FakeGateway::start("neocloud").await;
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), &fake).await;
        set_up_summary(&st).await;
        publish(&st).await.unwrap();
        let id = doc_id(st.store.uid(), "aliyunNLP");
        assert!(fake.doc(&id).is_none(), "never published while transcription is off");

        let model = |on: bool| {
            st.settings.update(&st.store, move |i| {
                i.ai.models.transcription = on.then(|| crate::settings::ModelRef::new("default", "w"));
            })
        };
        model(true).await.unwrap();
        publish(&st).await.unwrap();
        let doc = fake.doc(&id).unwrap();
        assert_eq!((&doc["configType"], &doc["key"]), (&json!("asr"), &json!("aliyunNLP")));
        assert_eq!((&doc["active"], &doc["configStatus"]), (&json!(1), &json!(1)));
        let key = st.store.secret(AI_SPEECH_KEY).await.unwrap().unwrap();
        assert_eq!(content(&doc), json!({"wssUrl": format!("wss://libreboox.test/replicate/speech/{key}")}));

        rotate_key(&st).await.unwrap();
        assert!(!speech_key_matches(&st, &key).await.unwrap());
        model(false).await.unwrap();
        publish(&st).await.unwrap();
        let doc = fake.doc(&id).unwrap();
        assert_eq!((&doc["active"], content(&doc)), (&json!(0), json!({})));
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
        let id = doc_id(st.store.uid(), KEY);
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
        assert_eq!(fake.doc(&doc_id(st.store.uid(), KEY)).unwrap()["active"], 1);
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
