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
//! | `GET steps?mode=setup\|update&format=json\|lines` | the [`StepList`](crate::setup::steps::StepList); `409` when setup/update has no usable bundled companion |
//! | `GET apk/companion` | the bundled companion's bytes, `x-libreboox-sha256`; `404` when there is none, `409` when it is unusable |
//! | `POST enroll-code` | `{"code": "…"}` single-use, 10 minutes; `429` after 10 per setup code |
//! | `POST report` | `204`, no body |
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
use crate::bundled::Bundled;
use crate::error::Error;
use crate::setup::info;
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
        return fail(StatusCode::BAD_REQUEST, "mode is setup or update.");
    };
    let enc = match encoding(q.format.as_deref()) {
        Ok(e) => e,
        Err(r) => return r,
    };
    if let Some(problem) = st.companion_apk.status().await.problem(st.companion_apk.path()) {
        return fail(StatusCode::CONFLICT, &problem);
    }
    let list = steps::list(mode, &steps::Ctx { public_url: origin(&st) });
    match enc {
        Encoding::Json => Json(list).into_response(),
        Encoding::Lines => lines(steps::encode_lines(&list)),
    }
}

/// Streams the bundled companion from one open handle, checked to be the file that was inspected,
/// so `x-libreboox-sha256` always matches the bytes sent. No other app is served.
async fn apk(State(st): State<AppState>, _a: SetupAuth, Path(kind): Path<String>) -> Response {
    if AppKind::parse(&kind) != Some(AppKind::Companion) {
        return fail(StatusCode::NOT_FOUND, "No such app.");
    }
    let (info, file, len) = match st.companion_apk.open().await {
        Ok(Ok(x)) => x,
        Ok(Err(b)) => {
            let problem = b.problem(st.companion_apk.path()).unwrap_or_default();
            let status = if b == Bundled::Missing { StatusCode::NOT_FOUND } else { StatusCode::CONFLICT };
            return fail(status, &problem);
        }
        Err(e) => return internal(&e),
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
                    "This setup code has handed out all its enrollment codes. Create a new setup code and start again.",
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
}

fn installation(s: &str) -> Option<String> {
    Uuid::parse_str(s).ok().map(|u| u.hyphenated().to_string())
}

async fn report(State(st): State<AppState>, _a: SetupAuth, req: Request) -> Response {
    let Ok(bytes) = to_bytes(req.into_body(), BODY_MAX).await else {
        return fail(StatusCode::PAYLOAD_TOO_LARGE, "The report is too large.");
    };
    let Ok(body) = serde_json::from_slice::<ReportBody>(&bytes) else {
        return fail(StatusCode::BAD_REQUEST, "The report is not {installationId, step, ok}.");
    };
    if !steps::all_steps(&origin(&st)).iter().any(|s| s.id == body.step) {
        return fail(StatusCode::BAD_REQUEST, "Unknown step.");
    }
    let Some(id) = body.installation_id.as_deref() else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let Some(id) = installation(id) else {
        return fail(StatusCode::BAD_REQUEST, "installationId is not a UUID.");
    };
    // In both modes whoami is the first step after the companion's install that knows the
    // installation, and it only runs once the bundled companion installed: so that is the version.
    let companion = if body.step == "whoami" && body.ok == Some(true) {
        st.companion_apk
            .status()
            .await
            .ready()
            .map(|i| info::clean(&format!("{} ({})", i.version_name, i.version_code)))
    } else {
        None
    };
    match st.store.note_setup(&id, &body.step, body.ok, companion).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => internal(&e),
    }
}

/// Whether the tablet signed in to the BOOX side, or used its native bearer, since its last ok
/// `finish` report (false without one). A setup code is accepted here for [`SIGNED_IN_GRACE`] past
/// its 30 minutes.
async fn signed_in(State(st): State<AppState>, _a: SetupAuth<SIGNED_IN_GRACE>, Path(id): Path<String>) -> Response {
    let Some(id) = installation(&id) else {
        return fail(StatusCode::BAD_REQUEST, "The installation id is not a UUID.");
    };
    let finished = match st.store.setup_info(&id).await {
        Ok(r) => r.and_then(|r| r.finished_at),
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
    /// Why setup cannot install the companion (none when the bundled one is usable).
    companion_problem: Option<String>,
    /// The bundled companion's version, `name (code)`.
    companion_version: Option<String>,
    disable: Vec<(&'static str, &'static str)>,
    /// The browser runner's button.
    go: &'static str,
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
    let modes = [(Mode::Setup, "Set up"), (Mode::Update, "Update the companion")]
        .into_iter()
        .map(|(m, label)| ModeLink { mode: m.as_str(), label, current: m == mode })
        .collect();
    let bundled = st.companion_apk.status().await;
    let view = SetupPage {
        mode: mode.as_str(),
        modes,
        companion_problem: bundled.problem(st.companion_apk.path()),
        companion_version: bundled.ready().map(|i| format!("{} ({})", i.version_name, i.version_code)),
        disable: steps::DISABLE.to_vec(),
        go: match mode {
            Mode::Setup => "Set up",
            Mode::Update => "Update",
        },
    };
    let mut page = everyday(&ctx, "/devices", "Set up tablet", Html::render(&view));
    page.extra_css.push(crate::app::assets().0.url("setup.css"));
    Ok(page.into_response())
}

/// Creates a setup session. The code is in this answer only.
async fn new_session(State(st): State<AppState>, ctx: Ctx, Form(f): Form<ModeForm>) -> Result<Response, Error> {
    let mode = mode_of(f.mode.as_deref());
    let code = st.store.create_setup_session(ctx.user.id).await?;
    let command = format!("sh libreboox-setup.sh {} {code} {}", origin(&st), mode.as_str());
    let env_command = format!("LIBREBOOX_SETUP_CODE={code} sh libreboox-setup.sh {} {}", origin(&st), mode.as_str());
    Ok(Html::render(&SessionView { code, command, env_command, script: SCRIPT }).into_response())
}
