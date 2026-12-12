//! **Set up tablet** (`/setup`) and the API both runners use (`/api/v1/setup/*`).
//!
//! Every API route accepts either the owner's session (the browser runner; writes also pass oc-kit's
//! origin check) or `Authorization: Setup <code>` (the script). Anything else is `401` with
//! `{"error": …}`. A `Setup` header always decides alone: a wrong code is refused even with a valid
//! session, and a code of another owner than the session's is refused. Answers are small JSON or
//! `lines`, never HTML.
//!
//! | route | answer |
//! |---|---|
//! | `GET steps?mode=setup\|update\|undo&format=json\|lines` | the [`StepList`](crate::setup::steps::StepList); `409` when setup/update has no companion APK |
//! | `GET apk/{companion\|rethinkdns}` | the APK bytes, `x-libreboox-sha256`; `404` when not uploaded |
//! | `POST enroll-code` | `{"code": "…"}` single-use, 10 minutes; `429` after 10 per setup code |
//! | `POST report` | `{"record": <record JSON or null>}` |
//! | `GET record/{installationId}?format=json\|lines` | the record; `404` when none |
//! | `GET signed-in/{installationId}` | `{"signedIn": bool}` |
//!
//! `GET /setup/libreboox-setup.sh` serves the command-line runner (`assets/libreboox-setup.sh`) to
//! anyone as a download; it holds no secret.

use askama::Template;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{FromRequestParts, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json};
use oc_kit::auth::MaybeUser;
use oc_kit::ui::{CopyButton, Html};
use serde::Deserialize;
use serde_json::json;
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use super::{Ctx, everyday};
use crate::app::AppState;
use crate::error::Error;
use crate::setup::record::{self, Change};
use crate::setup::session::{SIGNED_IN_GRACE, Session};
use crate::setup::steps::{self, Mode};
use crate::tablet_apps::AppKind;

/// Where the command-line route's script is served (Task U4 registers it).
pub const SCRIPT: &str = "/setup/libreboox-setup.sh";
/// The command-line runner itself (Task U4), served as a download to anyone: it holds no secret.
const SCRIPT_BODY: &str = include_str!("../../assets/libreboox-setup.sh");
const BODY_MAX: usize = 64 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/setup", get(page))
        .route("/setup/session", post(new_session))
        .route(SCRIPT, get(script))
        .route("/api/v1/setup/steps", get(step_list))
        .route("/api/v1/setup/apk/{kind}", get(apk))
        .route("/api/v1/setup/enroll-code", post(enroll_code))
        .route("/api/v1/setup/report", post(report))
        .route("/api/v1/setup/record/{installation}", get(record_of))
        .route("/api/v1/setup/signed-in/{installation}", get(signed_in))
}

fn fail(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

fn unauthorized() -> Response {
    let mut r = fail(StatusCode::UNAUTHORIZED, "Sign in, or send a valid setup code as Authorization: Setup <code>.");
    r.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Setup"));
    r
}

fn internal(e: &Error) -> Response {
    tracing::error!("setup request failed: {e}");
    fail(StatusCode::INTERNAL_SERVER_ERROR, "libreboox could not answer. See its log.")
}

/// Who calls: the owner, through a setup code or the session. `GRACE`: seconds a setup code is
/// still accepted after its 30 minutes (only `signed-in` uses one).
pub(crate) struct SetupAuth<const GRACE: i64 = 0> {
    /// The setup code's session (none for the browser route).
    session: Option<Session>,
    /// `true` when a setup code authenticated the request.
    by_code: bool,
}

impl<const GRACE: i64> FromRequestParts<AppState> for SetupAuth<GRACE> {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let user = match MaybeUser::from_request_parts(parts, st).await {
            Ok(MaybeUser(u)) => u,
            Err(_) => None,
        };
        if let Some(v) = parts.headers.get(header::AUTHORIZATION) {
            let code = v.to_str().ok().and_then(|v| v.strip_prefix("Setup ")).ok_or_else(unauthorized)?;
            let s = st.store.setup_session(code, GRACE).await.map_err(|e| internal(&e))?.ok_or_else(unauthorized)?;
            if user.is_some_and(|u| u.id != s.owner_id) {
                return Err(unauthorized());
            }
            return Ok(SetupAuth { session: Some(s), by_code: true });
        }
        user.ok_or_else(unauthorized)?;
        Ok(SetupAuth { session: None, by_code: false })
    }
}

#[derive(Deserialize)]
struct Format {
    mode: Option<String>,
    format: Option<String>,
}

enum Encoding {
    Json,
    Lines,
}

fn encoding(f: Option<&str>) -> Result<Encoding, Response> {
    match f.unwrap_or("json") {
        "json" => Ok(Encoding::Json),
        "lines" => Ok(Encoding::Lines),
        _ => Err(fail(StatusCode::BAD_REQUEST, "format is json or lines.")),
    }
}

fn lines(text: String) -> Response {
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response()
}

fn origin(st: &AppState) -> String {
    st.cfg.public_url.origin().ascii_serialization()
}

async fn step_list(State(st): State<AppState>, _a: SetupAuth, Query(q): Query<Format>) -> Response {
    let Some(mode) = q.mode.as_deref().and_then(Mode::parse) else {
        return fail(StatusCode::BAD_REQUEST, "mode is setup, update or undo.");
    };
    let enc = match encoding(q.format.as_deref()) {
        Ok(e) => e,
        Err(r) => return r,
    };
    let stored = async |k| st.tablet_apps.stored(k).await.map(|s| s.is_some());
    let (companion, rethinkdns) = match (stored(AppKind::Companion).await, stored(AppKind::Rethinkdns).await) {
        (Ok(c), Ok(r)) => (c, r),
        (Err(e), _) | (_, Err(e)) => return internal(&e),
    };
    if mode != Mode::Undo && !companion {
        return fail(StatusCode::CONFLICT, "Upload the companion APK first (Integrations, Tablet apps).");
    }
    let list = steps::list(mode, &steps::Ctx { public_url: origin(&st), rethinkdns });
    match enc {
        Encoding::Json => Json(list).into_response(),
        Encoding::Lines => lines(steps::encode_lines(&list)),
    }
}

/// Streams the stored APK from one open handle: a concurrent Replace deletes the old file, which
/// then either is still open here (whole old file) or is not found (404).
async fn apk(State(st): State<AppState>, _a: SetupAuth, Path(kind): Path<String>) -> Response {
    let Some(kind) = AppKind::parse(&kind) else {
        return fail(StatusCode::NOT_FOUND, "No such app.");
    };
    let not_uploaded = || fail(StatusCode::NOT_FOUND, &format!("No {} APK is uploaded.", kind.label()));
    let (info, path) = match st.tablet_apps.get(kind).await {
        Ok(Some(x)) => x,
        Ok(None) => return not_uploaded(),
        Err(e) => return internal(&e),
    };
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return not_uploaded(),
        Err(e) => return internal(&Error::Config(format!("Cannot read a stored APK: {e}."))),
    };
    let len = match file.metadata().await {
        Ok(m) => m.len(),
        Err(e) => return internal(&Error::Config(format!("Cannot read a stored APK: {e}."))),
    };
    let mut res = Body::from_stream(ReaderStream::new(file)).into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/vnd.android.package-archive"));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    if let Ok(v) = HeaderValue::from_str(&info.sha256) {
        h.insert("x-libreboox-sha256", v);
    }
    res
}

/// A fresh single-use enrollment code (the companion API's, unchanged). Never logged.
async fn enroll_code(State(st): State<AppState>, a: SetupAuth) -> Response {
    if a.by_code
        && let Some(s) = &a.session
    {
        match st.store.take_enroll_slot(&s.code_hash).await {
            Ok(true) => {}
            Ok(false) => {
                return fail(
                    StatusCode::TOO_MANY_REQUESTS,
                    "This setup code has handed out all its enrollment codes. Press Set up tablet again.",
                );
            }
            Err(e) => return internal(&e),
        }
    }
    match st.store.issue_enrollment_code().await {
        Ok(code) => Json(json!({ "code": code })).into_response(),
        Err(e) => internal(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ReportBody {
    #[serde(default)]
    installation_id: Option<String>,
    step: String,
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    before: std::collections::BTreeMap<String, String>,
    /// For `restore`: the keys whose undo did not print `LBX_OK` (shown to the owner by the
    /// runner; checked here, the entries stay until a restore reports ok).
    #[serde(default)]
    failed: Vec<String>,
}

/// `{"record":<canonical record>}` or `{"record":null}`: a runner may take the record as the text
/// between `{"record":` and the final `}`.
fn record_answer(r: Option<&record::SetupRecord>) -> Response {
    let body = match r {
        Some(r) => format!("{{\"record\":{}}}", record::canonical(r)),
        None => r#"{"record":null}"#.to_owned(),
    };
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

fn installation(s: &str) -> Option<String> {
    Uuid::parse_str(s).ok().map(|u| u.hyphenated().to_string())
}

async fn report(State(st): State<AppState>, _a: SetupAuth, req: Request) -> Response {
    let Ok(bytes) = to_bytes(req.into_body(), BODY_MAX).await else {
        return fail(StatusCode::PAYLOAD_TOO_LARGE, "The report is too large.");
    };
    let Ok(body) = serde_json::from_slice::<ReportBody>(&bytes) else {
        return fail(StatusCode::BAD_REQUEST, "The report is not {installationId, step, ok, before, failed}.");
    };
    if body.failed.len() > 100 || body.failed.iter().any(|k| !record::valid_key(k)) {
        return fail(StatusCode::BAD_REQUEST, "failed lists record keys only.");
    }
    let all = steps::all_steps(&origin(&st));
    let Some(step) = all.iter().find(|s| s.id == body.step) else {
        return fail(StatusCode::BAD_REQUEST, "Unknown step.");
    };
    let mut before = Vec::new();
    for (key, value) in &body.before {
        if !step.record.iter().any(|r| &r.key == key) {
            return fail(StatusCode::BAD_REQUEST, "This step does not record that key.");
        }
        if record::undo_for(key, value).is_none() {
            return fail(StatusCode::BAD_REQUEST, "A before value is malformed: the probe's output was unexpected.");
        }
        before.push((key.clone(), value.clone()));
    }
    let Some(id) = body.installation_id.as_deref() else {
        if !before.is_empty() {
            return fail(StatusCode::BAD_REQUEST, "Before values need the installation id.");
        }
        return record_answer(None);
    };
    let Some(id) = installation(id) else {
        return fail(StatusCode::BAD_REQUEST, "installationId is not a UUID.");
    };
    // Setup's provision and Update's grant both run after the companion's install.
    let companion = if matches!(body.step.as_str(), "grant" | "provision") && body.ok == Some(true) {
        match st.tablet_apps.stored(AppKind::Companion).await {
            Ok(s) => s.map(|s| record::clean(&format!("{} ({})", s.info.version_name, s.info.version_code))),
            Err(e) => return internal(&e),
        }
    } else {
        None
    };
    match st.store.apply_report(&id, Change { step: &body.step, ok: body.ok, before, companion }).await {
        Ok(r) => record_answer(r.as_ref()),
        Err(e) => internal(&e),
    }
}

async fn record_of(
    State(st): State<AppState>,
    _a: SetupAuth,
    Path(id): Path<String>,
    Query(q): Query<Format>,
) -> Response {
    let enc = match encoding(q.format.as_deref()) {
        Ok(e) => e,
        Err(r) => return r,
    };
    let Some(id) = installation(&id) else {
        return fail(StatusCode::BAD_REQUEST, "The installation id is not a UUID.");
    };
    match st.store.setup_record(&id).await {
        Ok(Some(r)) => match enc {
            Encoding::Json => ([(header::CONTENT_TYPE, "application/json")], record::canonical(&r)).into_response(),
            Encoding::Lines => lines(r.lines()),
        },
        Ok(None) => fail(StatusCode::NOT_FOUND, "libreboox has no setup record for this tablet."),
        Err(e) => internal(&e),
    }
}

/// Whether the tablet signed in to the BOOX side since its last ok `finish` report (false without
/// one). A setup code is accepted here for [`SIGNED_IN_GRACE`] past its 30 minutes.
async fn signed_in(State(st): State<AppState>, _a: SetupAuth<SIGNED_IN_GRACE>, Path(id): Path<String>) -> Response {
    let Some(id) = installation(&id) else {
        return fail(StatusCode::BAD_REQUEST, "The installation id is not a UUID.");
    };
    let finished = match st.store.setup_record(&id).await {
        Ok(r) => r.and_then(|r| r.finished_at()),
        Err(e) => return internal(&e),
    };
    let signed = match finished {
        Some(since) => st.store.signed_in_since(&id, since).await,
        None => Ok(false),
    };
    match signed {
        Ok(b) => Json(json!({ "signedIn": b })).into_response(),
        Err(e) => internal(&e),
    }
}

/// `GET /setup/libreboox-setup.sh`: the script, unauthenticated, as a download.
async fn script() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8"),
            (header::CONTENT_DISPOSITION, "attachment; filename=\"libreboox-setup.sh\""),
        ],
        SCRIPT_BODY,
    )
        .into_response()
}

// ---- the owner page ---------------------------------------------------------------------------

struct ModeLink {
    mode: &'static str,
    label: &'static str,
    current: bool,
}

#[derive(Template)]
#[template(path = "setup.html")]
struct SetupPage {
    mode: &'static str,
    modes: Vec<ModeLink>,
    has_companion: bool,
    rethinkdns: bool,
    disable: Vec<(&'static str, &'static str)>,
    start: &'static str,
}

#[derive(Template)]
#[template(path = "setup-session.html")]
struct SessionView {
    code: String,
    command: String,
    /// The same with the code in the environment instead of the arguments.
    env_command: String,
    script: &'static str,
}

impl SessionView {
    fn copy(&self) -> CopyButton {
        CopyButton::new(&self.code, "setup code")
    }

    fn copy_command(&self) -> CopyButton {
        CopyButton::new(&self.command, "command")
    }

    fn copy_env_command(&self) -> CopyButton {
        CopyButton::new(&self.env_command, "command with the code in the environment")
    }
}

#[derive(Deserialize)]
struct ModeForm {
    mode: Option<String>,
}

fn mode_of(m: Option<&str>) -> Mode {
    m.and_then(Mode::parse).unwrap_or(Mode::Setup)
}

async fn page(State(st): State<AppState>, ctx: Ctx, Query(q): Query<ModeForm>) -> Result<Response, Error> {
    let mode = mode_of(q.mode.as_deref());
    let modes = [(Mode::Setup, "Set up"), (Mode::Update, "Update the companion"), (Mode::Undo, "Undo")]
        .into_iter()
        .map(|(m, label)| ModeLink { mode: m.as_str(), label, current: m == mode })
        .collect();
    let view = SetupPage {
        mode: mode.as_str(),
        modes,
        has_companion: st.tablet_apps.stored(AppKind::Companion).await?.is_some(),
        rethinkdns: st.tablet_apps.stored(AppKind::Rethinkdns).await?.is_some(),
        disable: steps::DISABLE.to_vec(),
        start: match mode {
            Mode::Setup => "Set up tablet",
            Mode::Update => "Update the companion",
            Mode::Undo => "Undo setup",
        },
    };
    Ok(everyday(&ctx, "/devices", "Set up tablet", Html::render(&view)).into_response())
}

/// Creates a setup session. The code is in this answer only.
async fn new_session(State(st): State<AppState>, ctx: Ctx, Form(f): Form<ModeForm>) -> Result<Response, Error> {
    let mode = mode_of(f.mode.as_deref());
    let code = st.store.create_setup_session(ctx.user.id).await?;
    let command = format!("sh libreboox-setup.sh {} {code} {}", origin(&st), mode.as_str());
    let env_command = format!("LIBREBOOX_SETUP_CODE={code} sh libreboox-setup.sh {} {}", origin(&st), mode.as_str());
    Ok(Html::render(&SessionView { code, command, env_command, script: SCRIPT }).into_response())
}
