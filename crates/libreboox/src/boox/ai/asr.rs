//! Transcription of recordings (R§9b): `service/asr/languages|createTask|getTask` and the result URL
//! `GET service/asr/result/{id}` (no bearer).
//!
//! `createTask` takes an `AliBigModelTaskBean`. A recording named by `Input.FileUrl` must be in
//! libreboox's own store and at most the `audio` limit (`oss::own_meta`; any other URL is refused
//! at once and nothing is fetched). A background job (`ai::jobs`) reads it (`oss::read_own`) only
//! once it holds an upstream permit, and transcribes it through the owner's `audio/transcriptions`;
//! at most [`QUEUE_MAX`] transcription jobs wait or run, so queued tasks hold no audio in memory.
//! Without `FileUrl` the tablet asks for live meeting transcription (notes app, cluster language `zh`
//! only), which is not available; dictation is `live`. `getTask` reports the job as `ONGOING`, `COMPLETED` or `FAILED` (the job's sentence in the
//! envelope's `message`); when completed, its `result.transcription` is the result URL.
//!
//! The result URL takes no device bearer (the tablet fetches it as a plain URL): it answers only a
//! finished transcription job, by its 128-bit random id, and `404` for anything else (unknown,
//! another kind of job, unfinished, failed, or pruned after 7 days).
//!
//! Shapes: endpoint beans and result shape proven; `/api/1/` base, `taskStatus` values, language
//! codes, PCM framing and the bearer-less result fetch are inferred or guessed (see the plan).

use axum::Json;
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    MSG_NO_LIVE, OTHER, error_kind, fail, internal, limit, not_set_up, ok, read_form, read_json, segment, today,
};
use crate::ai::client::Transcript;
use crate::ai::jobs::{self, FailKind, JobError, JobKind, JobStatus};
use crate::app::AppState;
use crate::boox::oss;
use crate::settings::Feature;

/// Lets the endpoint detect the language.
const ANY_LANGUAGE: &str = "multilingual";
/// The languages live dictation offers (`LoadLangListRequest`, the only caller, takes any list;
/// the tablet translates the names it knows and starts with `en`): code and name.
const LANGUAGES: &[(&str, &str)] = &[
    (ANY_LANGUAGE, "Automatic"),
    ("en", "English"),
    ("de", "Deutsch"),
    ("fr", "Français"),
    ("es", "Español"),
    ("it", "Italiano"),
    ("pt", "Português"),
    ("nl", "Nederlands"),
    ("pl", "Polski"),
    ("cs", "Čeština"),
    ("da", "Dansk"),
    ("sv", "Svenska"),
    ("fi", "Suomi"),
    ("hu", "Magyar"),
    ("el", "Ελληνικά"),
    ("tr", "Türkçe"),
    ("uk", "Українська"),
    ("ru", "Русский"),
    ("ar", "العربية"),
    ("vi", "Tiếng Việt"),
    ("th", "ไทย"),
    ("zh", "中文"),
    ("ja", "日本語"),
    ("ko", "한국어"),
];
/// What precedes the language in an `appKey`: the live connection names its app key only, so each
/// language has its own.
const APP_KEY: &str = "libreboox-";

/// The sample rate of a PCM recording when the tablet names none.
const DEFAULT_RATE: u32 = 16_000;

const MSG_UNREADABLE: &str = "The recording could not be read.";
/// The transcription result route (no device bearer).
const RESULT: &str = "/service/asr/result/{id}";
const MSG_UNKNOWN_TASK: &str = "The transcription task is not known.";

/// Every route of this feature (see `super::ROUTES`); `key` is the API-relative path.
pub async fn handle(st: &AppState, key: &str, req: Request) -> Response {
    match (req.method().clone(), key) {
        (Method::GET, "/service/asr/languages") => languages(st, req.uri().path()).await,
        (Method::GET, "/service/asr/token") => super::live::token(st, req.uri().path()).await,
        (Method::POST, "/service/asr/createTask") => create(st, req).await,
        (Method::POST, "/service/asr/getTask") => get(st, req).await,
        (Method::GET, _) => result(st, key, req.uri().path()).await,
        _ => today(st, req.method(), req.uri().path()).await,
    }
}

/// Whether transcription is set up; `Err` with the answer when it cannot be told.
pub(super) async fn set_up(
    st: &AppState,
    route: &str,
) -> Result<Option<(crate::ai::client::Upstream, String)>, Response> {
    crate::ai::upstream(st, Feature::Transcription).await.map_err(|e| internal(route, error_kind(&e)))
}

async fn languages(st: &AppState, path: &str) -> Response {
    match set_up(st, "/service/asr/languages").await {
        Ok(Some(_)) => {}
        Ok(None) => return today(st, &Method::GET, path).await,
        Err(res) => return res,
    }
    let list: Vec<Value> =
        LANGUAGES.iter().map(|(l, n)| json!({"appKey": format!("{APP_KEY}{l}"), "language": l, "name": n})).collect();
    ok(Value::Array(list))
}

/// The part of `AliBigModelTaskBean` libreboox reads; the rest is ignored.
#[derive(Deserialize, Default)]
#[serde(default)]
struct TaskBean {
    #[serde(rename = "Input")]
    input: TaskInput,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TaskInput {
    #[serde(rename = "FileUrl")]
    file_url: Option<String>,
    #[serde(rename = "Format")]
    format: Option<String>,
    #[serde(rename = "SampleRate")]
    sample_rate: Option<Value>,
    #[serde(rename = "SourceLanguage")]
    source_language: Option<String>,
    #[serde(rename = "TaskKey")]
    task_key: Option<Value>,
}

/// A JSON value as the string the tablet meant (`"x"` or `5`); `""` for anything else.
fn plain(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// The `SampleRate` the tablet sent (a number or a numeric string), if plausible.
fn sample_rate(v: Option<&Value>) -> Option<u32> {
    let n = match v? {
        Value::Number(n) => n.as_u64()?,
        Value::String(s) => s.trim().parse().ok()?,
        _ => return None,
    };
    u32::try_from(n).ok().filter(|r| (1_000..=384_000).contains(r))
}

/// The upstream `language` for a recorder language: `cn` is `zh`; `multilingual` (and anything
/// unknown) lets the endpoint detect it.
fn upstream_language(source: &str) -> Option<&'static str> {
    match source.to_ascii_lowercase().as_str() {
        "cn" => Some("zh"),
        "en" => Some("en"),
        "ja" => Some("ja"),
        "ko" => Some("ko"),
        "yue" => Some("yue"),
        _ => None,
    }
}

/// The upstream `language` for the app key of a live connection; `None` lets the endpoint detect it.
pub(super) fn app_key_language(app_key: &str) -> Option<&'static str> {
    let code = app_key.strip_prefix(APP_KEY)?;
    LANGUAGES.iter().map(|(l, _)| *l).find(|l| *l == code && *l != ANY_LANGUAGE)
}

/// A file name extension: 1 to 8 ASCII letters or digits, lowercased.
fn extension(s: &str) -> Option<String> {
    let s = s.trim().trim_start_matches('.');
    (!s.is_empty() && s.len() <= 8 && s.bytes().all(|b| b.is_ascii_alphanumeric())).then(|| s.to_ascii_lowercase())
}

/// The extension of the last path segment of `url`, if any.
fn url_extension(url: &str) -> Option<String> {
    let path = url::Url::parse(url).ok()?.path().to_owned();
    let last = path.rsplit('/').next()?;
    extension(last.rsplit_once('.')?.1)
}

/// 16-bit mono little-endian PCM wrapped in place in a WAV (RIFF) header at `rate` samples per
/// second (the samples are moved, not copied into a second buffer).
pub(super) fn wav(mut pcm: Vec<u8>, rate: u32) -> Vec<u8> {
    let len = u32::try_from(pcm.len()).unwrap_or(u32::MAX - 36);
    let mut header = Vec::with_capacity(44);
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&(36 + len).to_le_bytes());
    header.extend_from_slice(b"WAVEfmt ");
    header.extend_from_slice(&16u32.to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes()); // PCM
    header.extend_from_slice(&1u16.to_le_bytes()); // mono
    header.extend_from_slice(&rate.to_le_bytes());
    header.extend_from_slice(&(rate * 2).to_le_bytes()); // bytes per second
    header.extend_from_slice(&2u16.to_le_bytes()); // block align
    header.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    header.extend_from_slice(b"data");
    header.extend_from_slice(&len.to_le_bytes());
    pcm.reserve_exact(header.len());
    pcm.splice(0..0, header);
    pcm
}

/// At most this many transcription jobs wait or run at once; another `createTask` is refused.
const QUEUE_MAX: i64 = 3;
const MSG_BUSY: &str = "Too many transcriptions are waiting. Try again later.";

/// Held while a `createTask` counts the queue and adds its job, so two cannot both pass the cap.
static ENQUEUE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How many transcription jobs are waiting or running.
async fn queued(st: &AppState) -> Result<i64, crate::error::Error> {
    let n = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "n!: i64" FROM ai_job WHERE kind = 'asr' AND status IN ('waiting', 'running')"#
    )
    .fetch_one(st.store.pool())
    .await
    .map_err(oc_kit::OcError::from)?;
    Ok(n)
}

async fn create(st: &AppState, req: Request) -> Response {
    let route = "/service/asr/createTask";
    let (_, bean) = match read_json::<TaskBean>(st, route, req, limit("asr")).await {
        Ok(v) => v,
        Err(res) => return res,
    };
    let (up, model) = match set_up(st, route).await {
        Ok(Some(u)) => u,
        Ok(None) => return not_set_up(),
        Err(res) => return res,
    };
    let input = bean.input;
    let Some(url) = input.file_url.filter(|u| !u.trim().is_empty()) else {
        return fail(OTHER, MSG_NO_LIVE);
    };
    // Only the own store is read (PRI-06); any other URL is refused here, nothing is fetched. The
    // recording itself is read by the job, once it holds an upstream permit.
    match oss::own_meta(st, &url, limit("audio") as u64).await {
        Ok(Some(_)) => {}
        Ok(None) => return fail(OTHER, MSG_UNREADABLE),
        Err(e) => return internal(route, error_kind(&e)),
    }
    let format = input.format.as_deref().and_then(extension).or_else(|| url_extension(&url));
    let rate = sample_rate(input.sample_rate.as_ref()).unwrap_or(DEFAULT_RATE);
    let source = input.source_language.unwrap_or_default();
    let task_key = plain(input.task_key.as_ref());
    let stored = json!({"taskKey": task_key, "language": source, "sampleRate": rate});
    let id = {
        let _enqueue = ENQUEUE.lock().await;
        match queued(st).await {
            Ok(n) if n >= QUEUE_MAX => return fail(OTHER, MSG_BUSY),
            Ok(_) => {}
            Err(e) => return internal(route, error_kind(&e)),
        }
        match st.store.ai_job_create(JobKind::Asr, &stored).await {
            Ok(id) => id,
            Err(e) => return internal(route, error_kind(&e)),
        }
    };
    let language = upstream_language(&source);
    let (st2, job_id) = (st.clone(), id.clone());
    jobs::spawn(st, id.clone(), async move {
        let st = st2;
        let _permit = st
            .ai
            .upstream
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| JobError::new(FailKind::Upstream, super::MSG_NO_ANSWER))?;
        let bytes = match oss::read_own(&st, &url, limit("audio") as u64).await {
            Ok(Some(b)) => b.bytes,
            Ok(None) => return Err(JobError::other(MSG_UNREADABLE)),
            Err(e) => {
                tracing::warn!(kind = error_kind(&e), "AI transcription: an own recording could not be read");
                return Err(JobError::other(MSG_UNREADABLE));
            }
        };
        let size = bytes.len();
        let (audio, name, pcm_duration) = if format.as_deref() == Some("pcm") {
            let ms = u64::try_from(size).unwrap_or(u64::MAX) / 2 * 1000 / u64::from(rate);
            (wav(bytes, rate), "recording.wav".to_owned(), Some(ms))
        } else {
            let name = format.map_or_else(|| "recording".to_owned(), |f| format!("recording.{f}"));
            (bytes, name, None)
        };
        let info = AudioInfo { language: source, sample_rate: rate, size, pcm_duration };
        match st.ai.client.transcribe(&up, &model, audio, &name, language).await {
            Ok(t) => Ok(result_doc(&job_id, &info, &t)),
            Err(e) => Err(super::upstream_job_error(&e)),
        }
    });
    ok(bean_json(&id, &task_key, "ONGOING", json!({})))
}

/// What the result's `AudioInfo` says besides the duration.
struct AudioInfo {
    language: String,
    sample_rate: u32,
    size: usize,
    /// A PCM recording's length from its size, used when the endpoint reports none.
    pcm_duration: Option<u64>,
}

/// The `TranscriptionResult` the result URL serves: one paragraph per segment, one word each; a
/// transcript with text only is one paragraph over the whole recording.
fn result_doc(id: &str, info: &AudioInfo, t: &Transcript) -> Value {
    let duration =
        t.duration_ms.or_else(|| t.segments.iter().map(|s| s.end_ms).max()).or(info.pcm_duration).unwrap_or(0);
    let paragraph = |n: usize, start: u64, end: u64, text: &str| {
        json!({
            "ParagraphId": (n + 1).to_string(),
            "SpeakerId": "1",
            "Words": [{"Start": start, "End": end, "Text": text.trim()}],
        })
    };
    let paragraphs: Vec<Value> = if t.segments.is_empty() {
        if t.text.trim().is_empty() { vec![] } else { vec![paragraph(0, 0, duration, &t.text)] }
    } else {
        t.segments.iter().enumerate().map(|(n, s)| paragraph(n, s.start_ms, s.end_ms, &s.text)).collect()
    };
    let language =
        if info.language.is_empty() { t.language.clone().unwrap_or_default() } else { info.language.clone() };
    json!({
        "TaskId": id,
        "Transcription": {
            "AudioInfo": {
                "Duration": duration,
                "Language": language,
                "SampleRate": info.sample_rate,
                "Size": info.size,
            },
            "Paragraphs": paragraphs,
        },
    })
}

/// `AliTaskInfo`.
fn bean_json(id: &str, task_key: &str, status: &str, result: Value) -> Value {
    json!({"taskId": id, "taskKey": task_key, "taskStatus": status, "meetingJoinUrl": "", "result": result})
}

/// A job id as `jobs::new_id` makes them: 32 lowercase hex characters.
fn job_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The transcription job `id` names, if any (other kinds of job are not this route's).
async fn asr_job(st: &AppState, route: &str, id: &str) -> Result<Option<jobs::Job>, Response> {
    if !job_id(id) {
        return Ok(None);
    }
    match st.store.ai_job(id).await {
        Ok(j) => Ok(j.filter(|j| j.kind == JobKind::Asr)),
        Err(e) => Err(internal(route, error_kind(&e))),
    }
}

/// `<public base>/api/1/service/asr/result/<id>`.
fn result_url(st: &AppState, id: &str) -> String {
    format!("{}/api/1/service/asr/result/{id}", st.cfg.public_url.as_str().trim_end_matches('/'))
}

async fn get(st: &AppState, req: Request) -> Response {
    let route = "/service/asr/getTask";
    match set_up(st, route).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            let path = req.uri().path().to_owned();
            return today(st, &Method::POST, &path).await;
        }
        Err(res) => return res,
    }
    let (_, fields) = match read_form(st, route, req, limit("asr")).await {
        Ok(v) => v,
        Err(res) => return res,
    };
    let id = fields.iter().find(|(k, _)| k == "taskId").map(|(_, v)| v.trim().to_owned()).unwrap_or_default();
    let job = match asr_job(st, route, &id).await {
        Ok(Some(j)) => j,
        Ok(None) => return fail(OTHER, MSG_UNKNOWN_TASK),
        Err(res) => return res,
    };
    let task_key = plain(job.input.get("taskKey"));
    let bean = match job.status {
        JobStatus::Waiting | JobStatus::Running => bean_json(&job.id, &task_key, "ONGOING", json!({})),
        JobStatus::Done => {
            bean_json(&job.id, &task_key, "COMPLETED", json!({"transcription": result_url(st, &job.id)}))
        }
        // `AliTaskInfo` has no message field: the job's sentence goes in the envelope's.
        JobStatus::Failed => {
            let bean = bean_json(&job.id, &task_key, "FAILED", json!({}));
            return super::ok_with_message(bean, job.error.as_deref().unwrap_or(""));
        }
    };
    ok(bean)
}

/// The result URL: not enveloped, no bearer; `404` unless a finished transcription job.
async fn result(st: &AppState, key: &str, path: &str) -> Response {
    match set_up(st, RESULT).await {
        Ok(Some(_)) => {}
        Ok(None) => return today(st, &Method::GET, path).await,
        Err(res) => return res,
    }
    let id = segment(key, 3).unwrap_or_default();
    let job = match asr_job(st, RESULT, &id).await {
        Ok(j) => j,
        Err(res) => return res,
    };
    let Some(doc) = job.filter(|j| j.status == JobStatus::Done).and_then(|j| j.result) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut res = Json(doc).into_response();
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::ai::client::Segment;

    #[test]
    fn wav_header_is_16_bit_mono() {
        let w = wav(vec![1, 2, 3, 4], 8000);
        assert_eq!(&w[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(w[4..8].try_into().unwrap()), 40);
        assert_eq!(&w[8..16], b"WAVEfmt ");
        assert_eq!(u16::from_le_bytes(w[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(w[24..28].try_into().unwrap()), 8000);
        assert_eq!(u32::from_le_bytes(w[28..32].try_into().unwrap()), 16000);
        assert_eq!(u16::from_le_bytes(w[34..36].try_into().unwrap()), 16);
        assert_eq!(&w[36..40], b"data");
        assert_eq!(u32::from_le_bytes(w[40..44].try_into().unwrap()), 4);
        assert_eq!(&w[44..], &[1, 2, 3, 4]);
    }

    #[test]
    fn inputs_are_read_leniently() {
        assert_eq!(sample_rate(Some(&json!(16000))), Some(16000));
        assert_eq!(sample_rate(Some(&json!("8000"))), Some(8000));
        assert_eq!(sample_rate(Some(&json!(0))), None);
        assert_eq!(sample_rate(Some(&json!(-1))), None);
        assert_eq!(upstream_language("CN"), Some("zh"));
        assert_eq!(upstream_language("multilingual"), None);
        assert_eq!(extension(".MP3").as_deref(), Some("mp3"));
        assert_eq!(extension("m/p3"), None);
        assert_eq!(extension(""), None);
        assert_eq!(url_extension("https://h/a/b.m4a?x=y.z").as_deref(), Some("m4a"));
        assert_eq!(url_extension("https://h/a.b/c"), None);
        assert_eq!(plain(Some(&json!(5))), "5");
        assert_eq!(plain(Some(&json!({}))), "");
        assert!(job_id(&jobs::new_id()) && !job_id("../x") && !job_id(&"A".repeat(32)));
    }

    #[test]
    fn text_only_is_one_paragraph_over_the_recording() {
        let info = AudioInfo { language: String::new(), sample_rate: 16000, size: 10, pcm_duration: None };
        let t =
            Transcript { text: " Hi ".into(), language: Some("en".into()), duration_ms: Some(900), segments: vec![] };
        let v = result_doc("i", &info, &t);
        assert_eq!(v["Transcription"]["AudioInfo"]["Language"], "en");
        assert_eq!(
            v["Transcription"]["Paragraphs"],
            json!([{"ParagraphId": "1", "SpeakerId": "1", "Words": [{"Start": 0, "End": 900, "Text": "Hi"}]}])
        );
        let t = Transcript {
            segments: vec![Segment { start_ms: 0, end_ms: 400, text: "a".into() }],
            duration_ms: None,
            ..t
        };
        assert_eq!(result_doc("i", &info, &t)["Transcription"]["AudioInfo"]["Duration"], 400);
    }
}
