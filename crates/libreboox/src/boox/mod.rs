//! The tablet-facing API: classification of every request, and the BOOX side of the dispatch.
//!
//! `dispatch` runs before oc-kit's security stack. A request `classify` recognises is answered here,
//! outside the owner UI's origin check and sessions (the tablet is not a browser, and ksync sends a
//! `SyncGatewaySession` cookie). Everything else goes on to the owner UI, whose fallback records it.

pub mod account;
pub mod ai;
pub mod blip;
pub mod cluster;
pub mod envelope;
pub mod oss;
pub mod powers;
pub mod push;
pub mod share;
pub mod sinks;
pub mod sync;
pub mod template_store;
pub mod templates;

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use oc_kit::config::Deployment;

use crate::app::AppState;
use sinks::Category;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Companion,
    /// The path with `/api/v2`, `/api/1` and `/api` stripped.
    Account(String),
    /// An AI route [`ai::owns`] takes: the API-relative path ([`api_key`]), or the raw path of the
    /// one root route (`/compatible-mode/v1/files`).
    Ai(String),
    Blip,
    /// The live dictation WebSocket ([`ai::live`]).
    Speech,
    Oss,
    LogSink,
    TemplateHub,
    /// The file name after `/templates/files/`, unchecked.
    TemplateFile(String),
    /// NeoReader asks for a link to a file it uploaded, for its QR code.
    ShareLink,
    /// BooxDrop's search and delete of the files sent to the tablet ([`push::owns`]).
    Push,
    /// What follows `/s/`, unchecked: the link itself, opened by anyone who scanned the code.
    Shared(String),
    /// The cloud-data host's cloud-storage certificate list, which the Library needs for WebDAV.
    CloudCertificates,
    Telemetry,
    Refused,
    Unknown,
}

/// The installation's identifiers that OSS paths start with.
#[derive(Debug, Clone)]
pub struct Ids {
    uid: String,
    bucket: String,
}

impl Ids {
    pub fn new(uid: impl Into<String>, bucket: impl Into<String>) -> Self {
        Self { uid: uid.into(), bucket: bucket.into() }
    }
}

/// Where a table rule applies: below the main API (`/api/1`, `/api/v2`, `/api`, which are stripped
/// first), or to the raw path at the root of libreboox's origin.
#[derive(Clone, Copy)]
enum Scope {
    Api,
    Root,
}

#[derive(Clone, Copy)]
enum Match {
    /// Exactly this path.
    Is(&'static str),
    /// This path and everything below it (whole segments).
    Under(&'static str),
}

use Category::{Refused, Telemetry};
use Match::{Is, Under};
use Scope::{Api, Root};

/// What the tablet may ask for that libreboox never answers. Paths come from
/// `docs/inventory/2026-12-11-boox-retrofit-endpoints.tsv`; each group names its row in section 2 of
/// `docs/inventory/2026-12-11-boox-tablet-inventory.md`. A path not listed here is not guessed: below
/// the API it goes to the account API, elsewhere it is unknown, and either way it gets recorded.
#[rustfmt::skip]
const TABLE: &[(Scope, Match, Category)] = &[
    // Telemetry and device management / Reading statistics (OnyxStatisticsService; the speech usage
    // record of SpeechCloudService). `statistics/user/left` and `statistics/v2/user/storage` are
    // account calls (Task A5), so this group lists exact paths.
    (Api, Is("/statistics"), Telemetry),
    (Api, Is("/statistics/update"), Telemetry),
    (Api, Is("/statistics/hideRecord"), Telemetry),
    (Api, Is("/statistics/hideRecordByDocId"), Telemetry),
    (Api, Is("/statistics/annotationByDocId"), Telemetry),
    (Api, Is("/statistics/annotationByMd5"), Telemetry),
    (Api, Is("/statistics/annotationList"), Telemetry),
    (Api, Is("/statistics/readDistribute"), Telemetry),
    (Api, Is("/statistics/readTimeInfo"), Telemetry),
    (Api, Is("/statistics/readingInfo"), Telemetry),
    (Api, Is("/statistics/searchNote"), Telemetry),
    (Api, Under("/statistics/person"), Telemetry),
    (Api, Is("/statistics/usageRecord/save"), Telemetry),
    (Api, Is("/configUsers"), Telemetry),
    // Telemetry / Log and crash reports (OnyxLogService), when sent to the main host. On the log
    // host (`/sink/log`) they reach the log sink instead.
    (Api, Is("/encrypt/key"), Telemetry),
    (Api, Is("/reports"), Telemetry),
    // Telemetry / Device identity and activation (launcher; these carry serial, IMEI and MAC).
    (Api, Is("/device/detail/activate"), Telemetry),
    (Api, Is("/devices/getSN"), Telemetry),
    (Api, Is("/devices/updateIMEI"), Telemetry),
    (Api, Is("/devicessn/getByCpu"), Telemetry),
    (Api, Is("/DeviceCerts/cert"), Telemetry),
    (Api, Is("/devices/findByMac"), Telemetry),
    (Api, Is("/devices/updateInstallationIdByMac"), Telemetry),
    (Api, Is("/users/findByDeviceMac"), Telemetry),
    (Api, Is("/users/createByDevice"), Telemetry),
    // Telemetry / Anti-theft and device protection (DeviceProtectService).
    (Api, Is("/devices"), Telemetry),
    (Api, Is("/devices/canReset"), Telemetry),
    (Api, Is("/devices/resetPass"), Telemetry),
    (Api, Is("/devices/reset/password"), Telemetry),
    // Telemetry / Privacy and terms update check.
    (Api, Under("/updateLogs"), Telemetry),
    // Telemetry / Help, FAQ, user manual (FeedbackService `faqs`, `faqs/category/list`, `faqs/{id}`;
    // UserManualService `cloudFiles/download/list`): the help sink.
    (Api, Under("/faqs"), Telemetry),
    (Api, Is("/cloudFiles/download/list"), Telemetry),
    // Telemetry / Usage limits and feature flags. `service/core/feature` and `userPowers/*` are
    // answered (Tasks A5, E4).
    (Api, Is("/deviceconfigs/query"), Telemetry),
    (Api, Is("/service/noteLab/features"), Telemetry),

    // Telemetry / Firmware OTA (OnyxOTAService): phase 1 answers no firmware request.
    (Api, Under("/firmware"), Refused),
    (Api, Is("/TpFirmwares/getUpdate"), Refused),
    // Telemetry / Firmware OTA beta groups (OnyxOTAService `betaGroups/applyBeta`, `cancelBeta`,
    // `queryBeta`).
    (Api, Under("/betaGroups"), Refused),
    // Content and store / App store (OnyxOTAService app part, EACCloudService).
    (Api, Under("/apks"), Refused),
    (Api, Under("/app"), Refused),
    (Api, Is("/categories/app"), Refused),
    (Api, Under("/appConf"), Refused),
    (Api, Under("/AppConfs"), Refused),
    // Content and store / Book store and shop (OnyxBookStoreService, the JD and YueWen services).
    (Api, Under("/book"), Refused),
    (Api, Under("/books"), Refused),
    (Api, Under("/category"), Refused),
    (Api, Under("/orders"), Refused),
    (Api, Under("/vips"), Refused),
    // The shop host (`shopBookUrl`).
    (Root, Under("/sink/shop"), Refused),
    // The cloud-data host (`onyxCloudDataHostBaseUrl`), Alexandria's 404 data sink.
    (Root, Under("/sink/data"), Refused),
    // Sync and storage / Send2Boox and push (OnyxPushService, OnyxShareService).
    (Api, Under("/push"), Refused),
    (Api, Is("/filedatas/shareFileData"), Refused),
    // `POST url`, the reader's link for a shared file, is answered (`share`); nothing asks with
    // another method.
    (Api, Is("/url"), Refused),
    // Sync and storage / Backup of app data (OnyxBackupService) and export to the Onyx cloud
    // (OnyxNoteService `AppDatas/newUploadNote`).
    (Api, Under("/appDatas"), Refused),
    (Api, Under("/AppDatas"), Refused),
    // Content and store / Education: groups, classes, homework, library groups.
    (Api, Under("/group"), Refused),
    (Api, Under("/groups"), Refused),
    (Api, Under("/librarys"), Refused),
    (Api, Is("/courses/my"), Refused),
    (Api, Under("/homeworks"), Refused),
    (Api, Is("/im/getRundomGroup"), Refused),
    (Api, Is("/im/deleteRundomGroup"), Refused),
    (Api, Under("/adusers"), Refused),
    // Content and store / WeChat (EasyTransfer IoT), and the meeting-minutes WeChat push.
    (Api, Under("/wechatIot"), Refused),
    (Api, Under("/wechatIotMsg"), Refused),
    (Api, Is("/iotProducts"), Refused),
    (Api, Under("/weixin/server"), Refused),
    // Content and store / Feedback.
    (Api, Is("/feedbacks"), Refused),
    // AI / Handwriting recognition: MyScript licence activation and model download.
    (Api, Is("/myScriptActives"), Refused),
    (Api, Is("/myScriptModels/check"), Refused),
    (Api, Is("/myscripts"), Refused),
    // AI / Dictionaries (dict, kime), StarDict lists.
    (Api, Under("/dictionary"), Refused),
    (Api, Is("/dictionaries"), Refused),
    (Api, Is("/keyboard"), Refused),
    (Api, Under("/stardicts"), Refused),
    // Content and store / Cloud fonts.
    (Api, Is("/fonts"), Refused),
    // Content and store / Screensavers, mottos, poems (DreamCloudService).
    (Api, Under("/screenSavers"), Refused),
    (Api, Under("/mottos"), Refused),
    (Api, Under("/poetries"), Refused),
    // AI / Assistant, meeting minutes, book parsing, speech recognition: the paths `ai::owns` takes
    // are answered there (spec §6.2.5); everything else below these stays refused (meeting push,
    // `service/volc`: spec §6.7).
    (Api, Under("/service/ai"), Refused),
    (Api, Is("/ai/prompt/list"), Refused),
    (Api, Under("/bookparse"), Refused),
    (Root, Is("/compatible-mode/v1/files"), Refused),
    (Api, Under("/service/asr"), Refused),
    (Api, Under("/service/volc"), Refused),
];

/// `path` with `prefix` removed, if `prefix` is whole segments of it.
fn strip_segments<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    path.strip_prefix(prefix).filter(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn under(path: &str, prefix: &str) -> bool {
    strip_segments(path, prefix).is_some()
}

/// The account path: `/api/v2`, then `/api/1`, then `/api` stripped, in that order (Alexandria
/// `service.go:360-362`), each only as whole segments.
fn account_path(path: &str) -> &str {
    let p = strip_segments(path, "/api/v2").unwrap_or(path);
    let p = strip_segments(p, "/api/1").unwrap_or(p);
    strip_segments(p, "/api").unwrap_or(p)
}

/// The key the table's `Api` rules match: every API prefix stripped (relative Retrofit paths such as
/// `api/1/device/detail/activate` arrive below the API base, doubling the prefix), without a trailing
/// slash. `None` for paths outside the API.
fn api_key(path: &str) -> Option<&str> {
    if !under(path, "/api") {
        return None;
    }
    let mut p = path;
    while let Some(rest) = ["/api/v2", "/api/1", "/api"].iter().find_map(|pre| strip_segments(p, pre)) {
        p = rest;
    }
    let p = if p.len() > 1 { p.strip_suffix('/').unwrap_or(p) } else { p };
    Some(p)
}

fn listed(path: &str) -> Option<Category> {
    let api = api_key(path);
    TABLE.iter().find_map(|(scope, m, cat)| {
        let key = match scope {
            Scope::Api => api?,
            Scope::Root => path,
        };
        let hit = match m {
            Match::Is(p) => key == *p,
            Match::Under(p) => under(key, p),
        };
        hit.then_some(*cat)
    })
}

/// The key [`ai::owns`] takes for this request, if it takes it: the API-relative path, or the raw
/// path for the one root route. The root route is not taken below the API, nor API routes at the
/// root.
fn ai_key<'a>(method: &Method, path: &'a str) -> Option<&'a str> {
    if path == ai::FILES {
        return ai::owns(method, path).map(|_| path);
    }
    let key = api_key(path)?;
    (key != ai::FILES && ai::owns(method, key).is_some()).then_some(key)
}

/// Paths of the main API that go to the account API (Alexandria `service.go` `Owns`).
const ACCOUNT_PREFIXES: [&str; 8] = [
    "/api/1",
    "/api/v2",
    "/api/users",
    "/api/token",
    "/api/config",
    "/api/statistics",
    "/api/devices",
    "/api/userPowers",
];

/// Whether `path` goes to the account API (below one of [`ACCOUNT_PREFIXES`]).
fn account_route(path: &str) -> bool {
    ACCOUNT_PREFIXES.iter().any(|p| strip_segments(path, p).is_some_and(|r| r.starts_with('/')))
}

pub fn classify(method: &Method, path: &str, auth: Option<&str>, ids: &Ids) -> Route {
    if under(path, "/api/v1/companion") {
        return Route::Companion;
    }
    if under(path, "/sink/log") {
        return Route::LogSink;
    }
    if under(path, ai::live::PATH) {
        return Route::Speech;
    }
    if under(path, "/replicate") {
        return Route::Blip;
    }
    if path == "/templates/hub" {
        return Route::TemplateHub;
    }
    if let Some(name) = path.strip_prefix("/templates/files/") {
        return Route::TemplateFile(name.to_owned());
    }
    if let Some(token) = path.strip_prefix("/s/") {
        return Route::Shared(token.to_owned());
    }
    let oss_auth = auth.is_some_and(|a| a.starts_with("OSS "));
    let uid_key =
        path.strip_prefix('/').and_then(|p| p.strip_prefix(ids.uid.as_str())).is_some_and(|r| r.starts_with('/'));
    if oss_auth || uid_key || under(path, &format!("/{}", ids.bucket)) {
        return Route::Oss;
    }
    if *method == Method::GET && path == "/sink/data/api/certificates/findByNameWithKey" {
        return Route::CloudCertificates;
    }
    if let Some(key) = ai_key(method, path) {
        return Route::Ai(key.to_owned());
    }
    if *method == Method::POST && api_key(path) == Some("/url") {
        return Route::ShareLink;
    }
    if api_key(path).is_some_and(|key| push::owns(method, key)) {
        return Route::Push;
    }
    match listed(path) {
        Some(Category::Telemetry) => return Route::Telemetry,
        Some(_) => return Route::Refused,
        None => {}
    }
    if account_route(path) {
        return Route::Account(account_path(path).to_owned());
    }
    Route::Unknown
}

/// Longest template stored, in bytes.
const TEMPLATE_MAX: usize = 512;
/// What an identifier segment becomes.
const ID: &str = "{id}";
/// What everything below a table rule's prefix becomes.
const BELOW: &str = "{\u{2026}}";

/// A segment that names one thing, or may carry a device identifier: all digits, at least 8 hex
/// characters (also split by `-`, `.` or `:`), a UUID, at least 20 characters of `[A-Za-z0-9_-]`, at least 6 such characters with
/// both a digit and a letter (serials, short hex ids), or anything with a character outside
/// `[A-Za-z0-9._~-]` (MACs with `:`, percent-encoded bytes, addresses, mail addresses). Placeholders
/// already in a template (`{id}`, `{…}`) are kept, so collapsing a template again changes nothing.
fn is_id(seg: &str) -> bool {
    if seg == ID || seg == BELOW {
        return false;
    }
    let all = |f: fn(char) -> bool| !seg.is_empty() && seg.chars().all(f);
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    all(|c| c.is_ascii_digit())
        || (seg.len() >= 8 && all(|c| c.is_ascii_hexdigit()))
        || is_separated_hex(seg)
        || is_uuid(seg)
        || (seg.len() >= 20 && all(word))
        || (seg.len() >= 6
            && all(word)
            && seg.chars().any(|c| c.is_ascii_digit())
            && seg.chars().any(|c| c.is_ascii_alphabetic()))
        || seg.chars().any(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '-')))
}

/// At least 8 hex digits split by `-`, `.` or `:` (MACs as `AA-BB-…` or `aabb.ccdd.eeff`).
fn is_separated_hex(seg: &str) -> bool {
    seg.chars().all(|c| c.is_ascii_hexdigit() || matches!(c, '-' | '.' | ':'))
        && seg.chars().filter(char::is_ascii_hexdigit).count() >= 8
}

fn is_uuid(seg: &str) -> bool {
    let groups: Vec<&str> = seg.split('-').collect();
    groups.len() == 5
        && groups.iter().zip([8, 4, 4, 4, 12]).all(|(g, n)| g.len() == n && g.chars().all(|c| c.is_ascii_hexdigit()))
}

/// The path as it is recorded: identifier segments become `{id}`, and the result is at most 512
/// bytes. The version right after `api` (`/api/1`) is kept, so templates stay readable.
pub fn template(path: &str) -> String {
    let mut out = String::with_capacity(path.len().min(TEMPLATE_MAX));
    let mut prev = "";
    for (i, seg) in path.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        let version = prev == "api" && seg.chars().all(|c| c.is_ascii_digit());
        out.push_str(if is_id(seg) && !version { ID } else { seg });
        prev = seg;
        if out.len() > TEMPLATE_MAX {
            break;
        }
    }
    if out.len() > TEMPLATE_MAX {
        let mut end = TEMPLATE_MAX;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
    out
}

/// The path as the request record stores it. A request the table lists is recorded as the table's
/// rule, after the API prefixes it came with; below a telemetry `Under` prefix everything becomes
/// `/{…}`, below a refused one the rest is [`template`]d. Any other path is [`template`]d.
pub fn recorded(path: &str) -> String {
    listed_rule(path).unwrap_or_else(|| template(path))
}

fn listed_rule(path: &str) -> Option<String> {
    let api = api_key(path);
    let trimmed = if path.len() > 1 { path.strip_suffix('/').unwrap_or(path) } else { path };
    TABLE.iter().find_map(|(scope, m, cat)| {
        let (prefix, key) = match scope {
            // `api_key` strips API prefixes from the front and one slash from the end, so the key
            // is a suffix of `trimmed` and what precedes it is only `/api`, `/api/1` and `/api/v2`.
            Scope::Api => {
                let key = api?;
                (trimmed.get(..trimmed.len().checked_sub(key.len())?)?, key)
            }
            Scope::Root => ("", trimmed),
        };
        match m {
            Match::Is(p) => (key == *p).then(|| format!("{prefix}{p}")),
            Match::Under(p) if key == *p => Some(format!("{prefix}{p}")),
            // Telemetry carries device data: nothing below the rule is kept. Elsewhere the rest is
            // collapsed like any path, so the record still says what was asked for.
            Match::Under(p) => strip_segments(key, p).map(|rest| match cat {
                Category::Telemetry => format!("{prefix}{p}/{BELOW}"),
                _ => format!("{prefix}{p}{}", template(rest)),
            }),
        }
    })
}

/// What `dispatch` needs: the app, the identifiers it classifies OSS paths by, and the deployment
/// (host check, HSTS).
#[derive(Clone)]
pub struct Boox {
    st: AppState,
    ids: Arc<Ids>,
    dep: Arc<Deployment>,
}

impl Boox {
    pub fn new(st: AppState, dep: Deployment) -> Self {
        let ids = Arc::new(Ids::new(st.store.uid(), st.store.bucket()));
        Self { st, ids, dep: Arc::new(dep) }
    }
}

/// Middleware around the owner UI: a recognised BOOX request is answered here, anything else goes on.
/// No trace layer: paths and queries must not be logged. No body limit here: the handlers cap what
/// they read (JSON at 64 KiB; the AI routes by `ai::LIMITS`; blobs and the WebSocket tunnel stream).
pub async fn dispatch(State(b): State<Boox>, req: Request, next: Next) -> Response {
    let auth = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    match classify(req.method(), req.uri().path(), auth, &b.ids) {
        Route::Unknown => next.run(req).await,
        // The tablet waits while a restore swaps the stores; the owner's pages stay up.
        _ if b.st.backup.is_restoring() => {
            let mut res = (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::RETRY_AFTER, "60")],
                "This server is being restored from a backup. Try again in a minute.",
            )
                .into_response();
            boox_headers(res.headers_mut(), b.dep.secure);
            res
        }
        route => {
            let mut res = if host_allowed(&req, &b.dep) {
                handle(&b.st, route, req).await
            } else {
                (StatusCode::MISDIRECTED_REQUEST, "This server does not answer for that host name.").into_response()
            };
            boox_headers(res.headers_mut(), b.dep.secure);
            res
        }
    }
}

/// The same host check oc-kit applies to the owner UI: `Host` (or the URI's authority) must be the
/// public URL's host and port. `X-Forwarded-Host` is ignored, as nginx passes `Host` through.
fn host_allowed(req: &Request, dep: &Deployment) -> bool {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()));
    // A client may name the scheme's own port (the speech engine is a native library, not OkHttp).
    let default_port = if dep.secure { ":443" } else { ":80" };
    host.is_some_and(|h| dep.host_allowed(h) || h.strip_suffix(default_port).is_some_and(|h| dep.host_allowed(h)))
}

async fn handle(st: &AppState, route: Route, req: Request) -> Response {
    match route {
        // The body is dropped unread.
        Route::LogSink => StatusCode::NO_CONTENT.into_response(),
        Route::Telemetry => sinks::refuse(&st.store, req.method(), req.uri().path(), Category::Telemetry).await,
        Route::Refused => sinks::refuse(&st.store, req.method(), req.uri().path(), Category::Refused).await,
        Route::Companion => crate::companion::handle(st, req).await,
        Route::Account(path) if powers::owns(req.method(), &path) => powers::handle(st, &path, req).await,
        Route::Account(path) => account::handle(st, &path, req).await,
        Route::Ai(key) => ai::handle(st, &key, req).await,
        Route::Blip => blip::handle(st, req).await,
        Route::Speech => ai::live::handle(st, req).await,
        Route::Oss => oss::handle(st, req).await,
        Route::TemplateHub => templates::hub(st, req.method(), req.headers()).await,
        Route::TemplateFile(name) => templates::file(st, req.method(), &name).await,
        Route::CloudCertificates => match sinks::cloud_certificates(req.uri().query()) {
            Some(res) => res,
            None => sinks::refuse(&st.store, req.method(), req.uri().path(), Category::Refused).await,
        },
        Route::ShareLink => share::create(st, req).await,
        Route::Push => push::handle(st, req).await,
        Route::Shared(token) => share::open(st, req.method(), &token).await,
        Route::Unknown => envelope::fail(StatusCode::NOT_FOUND),
    }
}

/// The BOOX side's own small header set, in place of oc-kit's: no CSP (JSON and XML; the Template Hub
/// page sets its own), no origin check, no session.
fn boox_headers(h: &mut HeaderMap, hsts: bool) {
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    let json =
        h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("application/json"));
    if json && !h.contains_key(header::CACHE_CONTROL) {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    if hsts {
        // As oc-kit's security headers set it.
        h.insert(header::STRICT_TRANSPORT_SECURITY, HeaderValue::from_static("max-age=63072000"));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn ids() -> Ids {
        Ids::new("q_abc", "libreboox-abc")
    }

    #[test]
    fn classify_table() {
        let a = |p: &str| Route::Account(p.to_owned());
        let ai_ = |p: &str| Route::Ai(p.to_owned());
        let cases: &[(Method, &str, Option<&str>, Route)] = &[
            (Method::POST, "/api/1/users/signin", None, a("/users/signin")),
            (Method::GET, "/api/v2/users/me", None, a("/users/me")),
            (Method::GET, "/replicate/_blipsync", None, Route::Blip),
            (Method::POST, "/sink/log/anything", None, Route::LogSink),
            (Method::GET, "/generate_204", None, Route::Unknown),
            (Method::GET, "/templates/hub", None, Route::TemplateHub),
            (Method::PUT, "/q_abc/note/x", None, Route::Oss),
            (Method::GET, "/", Some("OSS a:b"), Route::Oss),
            (Method::GET, "/", None, Route::Unknown),
            (Method::POST, "/api/1/statistics/update", None, Route::Telemetry),
            (Method::GET, "/api/1/apks", None, Route::Refused),
            (Method::GET, "/api/v2/service/ai/conversation", None, ai_("/service/ai/conversation")),
            (Method::POST, "/api/v1/companion/enroll", None, Route::Companion),
            (Method::GET, "/wp-login.php", None, Route::Unknown),
            // Beyond the brief's table.
            (Method::GET, "/api/users/me", None, a("/users/me")),
            (Method::GET, "/api/1/statistics/user/left", None, a("/statistics/user/left")),
            (Method::GET, "/api/v2/statistics/v2/user/storage", None, a("/statistics/v2/user/storage")),
            (Method::GET, "/api/v2/service/core/feature", None, a("/service/core/feature")),
            (Method::GET, "/api/1/users/syncToken", None, a("/users/syncToken")),
            (Method::POST, "/api/1/statistics/", None, Route::Telemetry),
            (Method::GET, "/api/1/statistics/person/aa:bb:cc", None, Route::Telemetry),
            (Method::POST, "/api/1/devices/updateIMEI", None, Route::Telemetry),
            (Method::GET, "/api/DeviceCerts/cert", None, Route::Telemetry),
            (Method::GET, "/api/1/api/1/device/detail/activate", None, Route::Telemetry),
            (Method::GET, "/api/1/updateLogs/privacy/updatedAt", None, Route::Telemetry),
            (Method::POST, "/api/1/userPowers/useinfo", None, Route::Account("/userPowers/useinfo".into())),
            (Method::GET, "/api/1/sink/data", None, a("/sink/data")),
            (Method::GET, "/sink/data/api/firmware/update", None, Route::Refused),
            (Method::GET, "/sink/data", None, Route::Refused),
            (Method::GET, "/sink/data/api/certificates/findByNameWithKey", None, Route::CloudCertificates),
            (Method::POST, "/sink/data/api/certificates/findByNameWithKey", None, Route::Refused),
            (Method::GET, "/sink/data/api/certificates/findByName", None, Route::Refused),
            (Method::GET, "/sink/shop/book/list", None, Route::Refused),
            (Method::GET, "/sink/other", None, Route::Unknown),
            (Method::GET, "/sink/logger", None, Route::Unknown),
            (Method::POST, "/api/myScriptActives", None, Route::Refused),
            (Method::GET, "/api/1/firmware/update", None, Route::Refused),
            (Method::POST, "/api/1/appDatas/uploadData", None, Route::Refused),
            (Method::POST, "/compatible-mode/v1/files", None, ai_("/compatible-mode/v1/files")),
            (Method::GET, "/api/1/apksx", None, a("/apksx")),
            (Method::POST, "/api/1/betaGroups/queryBeta", None, Route::Refused),
            (Method::GET, "/api/1/faqs/category/list", None, Route::Telemetry),
            (Method::GET, "/api/1/faqs", None, Route::Telemetry),
            (Method::GET, "/api/1/cloudFiles/download/list", None, Route::Telemetry),
            (Method::GET, "/api/apks", None, Route::Refused),
            (Method::GET, "/apks", None, Route::Unknown),
            (Method::GET, "/devices", None, Route::Unknown),
            (Method::GET, "/api/v1/other", None, Route::Unknown),
            (Method::GET, "/api/apix", None, Route::Unknown),
            (Method::GET, "/templates/files/dots.pdf", None, Route::TemplateFile("dots.pdf".into())),
            (Method::GET, "/templates/hubx", None, Route::Unknown),
            (Method::GET, "/replicate", None, Route::Blip),
            (Method::GET, "/replicate/speech/key", None, Route::Speech),
            (Method::GET, "/replicate/speechx", None, Route::Blip),
            (Method::GET, "/libreboox-abc", None, Route::Oss),
            (Method::GET, "/libreboox-abc/q_abc/x", None, Route::Oss),
            (Method::GET, "/libreboox-abcd", None, Route::Unknown),
            (Method::GET, "/q_abc", None, Route::Unknown),
            (Method::GET, "/auth/sign-in", Some("OSS a:b"), Route::Oss),
            (Method::GET, "/auth/sign-in", Some("Bearer x"), Route::Unknown),
            (Method::GET, "/healthz", None, Route::Unknown),
            // The AI routes (Task A4): what `ai::owns` takes, before the table.
            (Method::POST, "/api/1/service/sendMessageWithStream", None, ai_("/service/sendMessageWithStream")),
            (Method::POST, "/api/1/service/ai/meetings/push", None, Route::Refused),
            (Method::GET, "/api/1/service/asr/token", None, ai_("/service/asr/token")),
            (Method::GET, "/api/1/push/message", None, Route::Push),
            (Method::POST, "/api/1/push/message/batchDelete", None, Route::Push),
            (Method::POST, "/api/1/push/message", None, Route::Refused),
            (Method::DELETE, "/api/1/push/message/1", None, Route::Refused),
            (Method::GET, "/api/v2/users/anonymousId", None, ai_("/users/anonymousId")),
            (Method::POST, "/api/v2/users/anonymousId", None, a("/users/anonymousId")),
            (
                Method::GET,
                "/api/v2/service/ai/conversation/c1/record/",
                None,
                ai_("/service/ai/conversation/c1/record"),
            ),
            (Method::GET, "/api/v2/service/ai/conversation/c1/x", None, Route::Refused),
            (Method::PATCH, "/api/v2/service/ai/conversation", None, Route::Refused),
            (Method::GET, "/api/v2/service/ai/modelConfig", Some("Bearer x"), ai_("/service/ai/modelConfig")),
            (Method::GET, "/api/1/api/1/service/asr/languages", None, ai_("/service/asr/languages")),
            (Method::GET, "/api/1/service/asr/result/5e3a91c0", None, ai_("/service/asr/result/5e3a91c0")),
            (Method::GET, "/api/1/service/asr/result", None, Route::Refused),
            (Method::GET, "/compatible-mode/v1/files", None, Route::Refused),
            (Method::POST, "/api/1/compatible-mode/v1/files", None, a("/compatible-mode/v1/files")),
            (Method::POST, "/compatible-mode/v1/files/", None, Route::Unknown),
            (Method::GET, "/service/ai/modelConfig", None, Route::Unknown),
            (Method::POST, "/api/1/service/translate", None, ai_("/service/translate")),
            (Method::POST, "/api/1/service/translateX", None, a("/service/translateX")),
            (Method::GET, "/api/1/ai/prompt/list", None, ai_("/ai/prompt/list")),
            (Method::GET, "/api/v2/bookparse/record/12345678", None, ai_("/bookparse/record/12345678")),
            (Method::GET, "/api/v2/bookparse/record", None, Route::Refused),
            // Sharing by QR code: the link request, and the link a phone opens.
            (Method::POST, "/api/1/url", Some("Bearer x"), Route::ShareLink),
            (Method::POST, "/api/v2/url/", None, Route::ShareLink),
            (Method::GET, "/api/1/url", None, Route::Refused),
            (Method::POST, "/url", None, Route::Unknown),
            (Method::GET, "/s/abc", None, Route::Shared("abc".into())),
            (Method::GET, "/s", None, Route::Unknown),
            (Method::GET, "/setup", None, Route::Unknown),
        ];
        for (m, p, auth, want) in cases {
            assert_eq!(&classify(m, p, *auth, &ids()), want, "{m} {p} {auth:?}");
        }
    }

    #[test]
    fn template_collapses_ids() {
        assert_eq!(template("/api/1/devices/1234567/x"), "/api/1/devices/{id}/x");
        assert_eq!(template("/a/0f3c9a7b2d1e/b"), "/a/{id}/b");
        assert_eq!(template("/a/550e8400-e29b-41d4-a716-446655440000"), "/a/{id}");
        assert_eq!(template("/a/abcdefghijklmnopqrstuvwxyz"), "/a/{id}");
        assert_eq!(template("/api/1/users/me"), "/api/1/users/me");
    }

    #[test]
    fn template_keeps_short_words_and_the_api_version() {
        assert_eq!(template("/api/v2/users/me"), "/api/v2/users/me");
        assert_eq!(template("/a/abcdef"), "/a/abcdef");
        assert_eq!(template("/a/wp-login.php"), "/a/wp-login.php");
        assert_eq!(template("/a/dots.pdf"), "/a/dots.pdf");
        assert_eq!(template("/a/1"), "/a/{id}");
        assert_eq!(template("/a/deadbeef/"), "/a/{id}/");
        assert_eq!(template("/a/abcdefghijklmnopqrs"), "/a/abcdefghijklmnopqrs");
        assert_eq!(template("/a/abc.def.ghi.jkl.mno.pqr"), "/a/abc.def.ghi.jkl.mno.pqr");
        assert_eq!(template("/"), "/");
    }

    /// No device identifier survives: MACs in any spelling, serials, IMEIs, addresses, and any
    /// segment with characters outside a plain word.
    #[test]
    fn template_drops_device_identifiers() {
        for seg in [
            "aa:bb:cc:dd:ee:ff",
            "AA:BB:CC:DD:EE:FF",
            "AA-BB-CC-DD-EE-FF",
            "aabb.ccdd.eeff",
            "aa%3Abb%3Acc%3Add%3Aee%3Aff",
            "aabbccddeeff",
            "aa:bb:cc",
            "5e3a91c0",
            "0f3c9a7",
            "NX3A1B2C3D",
            "Go103_2a1b",
            "356938035643809",
            "192.168.1.20",
            "fe80::1",
            "owner@example.org",
            "a+b=c",
        ] {
            assert_eq!(template(&format!("/api/1/x/{seg}/y")), "/api/1/x/{id}/y", "{seg}");
        }
    }

    /// A request the table lists is recorded as the table's rule, whatever follows it.
    #[test]
    fn recorded_uses_the_table_rule() {
        assert_eq!(recorded("/api/1/statistics/person/AA:BB:CC:DD:EE:FF"), "/api/1/statistics/person/{\u{2026}}");
        assert_eq!(recorded("/api/1/statistics/person/aa:bb/x/"), "/api/1/statistics/person/{\u{2026}}");
        assert_eq!(recorded("/api/v2/statistics/person"), "/api/v2/statistics/person");
        assert_eq!(recorded("/api/1/statistics/update/"), "/api/1/statistics/update");
        assert_eq!(recorded("/api/1/api/1/device/detail/activate"), "/api/1/api/1/device/detail/activate");
        assert_eq!(recorded("/sink/shop/book/NX3A1B2C3D"), "/sink/shop/book/{id}");
        assert_eq!(recorded("/api/1/apks/12345678/"), "/api/1/apks/{id}");
        assert_eq!(recorded("/api/1/faqs/category/list"), "/api/1/faqs/{\u{2026}}");
        // Not listed: the collapsed path.
        assert_eq!(recorded("/wp/aa:bb:cc:dd:ee:ff/x"), "/wp/{id}/x");
        // Recording a recorded template again changes nothing.
        for t in ["/api/1/statistics/person/{\u{2026}}", "/wp/{id}/x", "/api/1/apks/{id}", "/sink/data/api/x"] {
            assert_eq!(recorded(t), t);
        }
    }

    #[test]
    fn template_is_bounded() {
        let long = format!("/{}", "a.".repeat(1000));
        assert!(template(&long).len() <= 512);
        let wide = format!("/{}", "ä.".repeat(400));
        assert!(template(&wide).len() <= 512);
    }
}
