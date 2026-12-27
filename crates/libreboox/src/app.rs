use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::extract::{FromRef, State};
use axum::http::{Method, StatusCode, Uri};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::IntoResponse;
use axum::routing::get;
use oc_kit::assets::{AssetSet, app_assets, asset_router};
use oc_kit::auth::{AuthState, Branding};
use oc_kit::security::{Limits, secure};
use rust_embed::RustEmbed;

use crate::boox::sinks::{self, Category};
use crate::boox::{self, Boox};
use crate::config::{APP, Config};
use crate::error::Error;
use crate::gateway::Client as Gateway;
use crate::settings::Settings;
use crate::store::Store;

pub const BRANDING: Branding = Branding { app_name: "libreboox", logo_svg: include_str!("../assets/logo.svg") };

/// Shown in the footer of every owner page and in the README (spec §7b).
pub const DISCLAIMER: &str = "libreboox is an independent project, not affiliated with or endorsed by Onyx International. BOOX is a trademark of Onyx International.";

/// The footer markup. The kit's `everyday` shell has no footer slot (its status bar is for the
/// workbench profile only), so the owner pages append this to their body.
pub const FOOTER: &str = concat!(
    "<footer><small>",
    "libreboox is an independent project, not affiliated with or endorsed by Onyx International. BOOX is a trademark of Onyx International.",
    "</small></footer>"
);

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub auth: AuthState,
    pub gateway: Gateway,
    pub settings: Settings,
    /// Nextcloud account state and pending removals (memory only).
    pub accounts: crate::web::Accounts,
    /// The owner's uploaded templates (`<data_dir>/templates/`), which the Template Hub offers.
    pub templates: crate::boox::template_store::TemplateStore,
    /// The companion APK shipped in the release bundle (`[app] companion_apk`).
    pub companion_apk: crate::bundled::BundledCompanion,
    /// The AI features' runtime state: client, limits, the endpoint's last check, running streams.
    pub ai: crate::ai::AiState,
    /// The library mirror: "check now" and the one-pass-at-a-time lock.
    pub library: crate::library::Mirror,
    /// The last read of the notes count from Sync Gateway.
    pub notes: crate::notes::Notes,
    /// Backup and restore: one at a time.
    pub backup: crate::backup::BackupState,
}

impl AppState {
    /// Opens the database (kit and app migrations) and sets up sign-in.
    pub async fn open(cfg: Config) -> Result<Self, Error> {
        let store = Store::open(&cfg.data_dir).await?;
        boox::oss::prepare(&cfg.data_dir)?;
        let dep = cfg.kit.deployment()?;
        let auth = AuthState::new(store.pool().clone(), dep, cfg.kit.auth.clone(), APP, BRANDING, APP).await?;
        let gateway = Gateway::new(&cfg.gateway, store.uid())?;
        let settings = Settings::load(&store).await?;
        // A restart inside a removal's Undo window would otherwise keep that account's secret forever.
        // An unreadable account list says nothing about which accounts exist: then nothing is pruned.
        if settings.unreadable().contains(&crate::settings::K_NEXTCLOUD) {
            tracing::warn!("Kept every stored password: the WebDAV account list is unreadable");
        } else {
            let keep: Vec<String> =
                settings.current().nextcloud.iter().map(|a| crate::webdav::secret_id(&a.id)).collect();
            let pruned = store.prune_secrets(&crate::webdav::secret_id(""), &keep).await?;
            if pruned > 0 {
                tracing::info!("Deleted {pruned} password(s) of removed WebDAV accounts");
            }
        }
        store.purge_revoked_grants().await?;
        let scrubbed = sinks::scrub(&store).await?;
        if scrubbed > 0 {
            tracing::info!("Rewrote {scrubbed} request record row(s) that held identifiers");
        }
        let accounts = crate::web::Accounts::default();
        let templates = crate::boox::template_store::TemplateStore::open(&store).await?;
        // The template source settings' caches (before 2026.12.9): uploads replaced them.
        remove_old_template_cache(&cfg.data_dir);
        remove_backup_leftovers(&cfg.data_dir);
        crate::tablet_apps::remove_uploaded(&cfg.data_dir);
        // Inspected now so the log says what setup will install; again whenever the file changes.
        let companion_apk = crate::bundled::BundledCompanion::new(cfg.companion_apk.clone());
        companion_apk.status().await;
        let mut ai = crate::ai::AiState::default();
        ai.capture = crate::ai::capture::Capture::new(&cfg.data_dir, settings.clone());
        // No job survives a restart: a poll reads "failed", never "generating" forever.
        crate::ai::jobs::fail_unfinished(&store).await?;
        let library = crate::library::Mirror::default();
        Ok(Self {
            cfg: Arc::new(cfg),
            store,
            auth,
            gateway,
            settings,
            accounts,
            templates,
            companion_apk,
            ai,
            library,
            notes: crate::notes::Notes::default(),
            backup: crate::backup::BackupState::default(),
        })
    }
}

/// Deletes `<data_dir>/backup-tmp-*`: a download that was killed left a database copy there, with
/// the AI keys and WebDAV passwords in it. Failures are logged, never fatal.
fn remove_backup_leftovers(data_dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(data_dir) else { return };
    for e in entries.flatten() {
        if e.file_name().to_string_lossy().starts_with("backup-tmp-") {
            match std::fs::remove_dir_all(e.path()) {
                Ok(()) => tracing::info!("Deleted a leftover backup directory"),
                Err(err) => tracing::warn!("Could not delete a leftover backup directory: {err}"),
            }
        }
    }
}

/// Deletes `<data_dir>/templates-cache/`, the local and WebDAV template caches of the retired
/// template sources.
fn remove_old_template_cache(data_dir: &std::path::Path) {
    let dir = data_dir.join("templates-cache");
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => tracing::info!("Deleted the old template cache {}", dir.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("Could not delete the old template cache {}: {e}", dir.display()),
    }
}

impl FromRef<AppState> for AuthState {
    fn from_ref(s: &AppState) -> AuthState {
        s.auth.clone()
    }
}

#[derive(RustEmbed)]
#[folder = "assets/"]
struct LibrebooxFiles;

static ASSETS: OnceLock<(&'static AssetSet, Router)> = OnceLock::new();

pub(crate) fn assets() -> &'static (&'static AssetSet, Router) {
    ASSETS.get_or_init(|| app_assets::<LibrebooxFiles>("_libreboox"))
}

/// Everything libreboox serves. `boox::dispatch` runs first: a request it recognises is answered by the
/// BOOX side with its own small header set. Everything else reaches the owner UI inside oc-kit's
/// security stack, where the owner pages sit behind sessions and the fallback records the request.
pub async fn build(st: AppState) -> Result<Router, Error> {
    let dep = st.cfg.kit.deployment()?;
    // Old AI jobs and files go now and hourly, by the store's clock (a test's, if it set one).
    crate::ai::jobs::start_pruning(&st.store).await;
    // AI capture files are deleted once capture has ended, now and every minute.
    crate::ai::capture::start_sweeping(&st).await;
    // Files shared by QR code are deleted after a day, now and hourly.
    crate::boox::share::start_sweeping(&st);
    // Templates in Trash for 30 days are deleted, hourly.
    oc_kit::trash::spawn_purger(st.templates.clone(), std::time::Duration::from_secs(3600));
    // The tablet learns where to upload books from a Sync Gateway document (R§6.1).
    crate::ai::cloud_config::publish_at_start(&st).await;
    let sessions = oc_kit::session::session_layer(st.store.pool(), APP, &dep).await?;
    let auth = st.auth.clone();
    let owner = Router::new()
        .merge(crate::web::routes())
        .route("/healthz", get(health))
        .nest("/auth", oc_kit::auth::router(auth.clone()).with_state(auth.clone()).layer(from_fn(sign_in_footer)))
        .nest("/_oc/prefs", oc_kit::prefs::prefs_router().with_state(auth))
        .with_state(st.clone())
        .layer(sessions);
    let unknown = Router::new().fallback(unknown).with_state(st.clone());
    let icon = Router::new().route("/favicon.ico", get(favicon));
    let ui = owner.merge(icon).merge(asset_router()).merge(assets().1.clone()).merge(unknown);
    // Every route keeps the kit's limits (1 MiB bodies), but template, book and send uploads.
    let uploads = Limits {
        body_bytes: crate::web::TEMPLATE_BATCH,
        timeout: std::time::Duration::from_secs(600),
        overrides: Vec::new(),
    };
    let books = Limits {
        body_bytes: crate::web::BOOK_BATCH,
        timeout: std::time::Duration::from_secs(3600),
        overrides: Vec::new(),
    };
    // A backup streams for as long as the disk takes.
    let backup = Limits {
        body_bytes: Limits::default().body_bytes,
        timeout: std::time::Duration::from_secs(3 * 3600),
        overrides: Vec::new(),
    };
    // A restore upload is a whole server: a day's disk, not a minute's.
    let restore = Limits {
        body_bytes: crate::backup::restore::RESTORE_MAX,
        timeout: std::time::Duration::from_secs(3 * 3600),
        overrides: Vec::new(),
    };
    let limits = Limits {
        overrides: vec![
            ("/integrations/templates/upload", uploads),
            (crate::web::BOOK_UPLOAD, books.clone()),
            (crate::web::SEND_UPLOAD, books),
            ("/backup/download", backup),
            (crate::web::RESTORE_UPLOAD, restore),
        ],
        ..Limits::default()
    };
    let ui = secure(ui, &dep, &st.cfg.kit.trusted_proxies, limits);
    // Every owner route is merged above: a route merged after this layer would bypass the dispatch.
    Ok(ui.layer(from_fn_with_state(Boox::new(st, dep), boox::dispatch)))
}

/// Neither a BOOX route nor an owner page: recorded as `unknown`, then `404`.
async fn unknown(State(st): State<AppState>, method: Method, uri: Uri) -> StatusCode {
    sinks::record(&st.store, &method, uri.path(), Category::Unknown).await;
    StatusCode::NOT_FOUND
}

/// The icon of every owner page and the sign-in page: the logo from `assets/logo.svg` in white on an
/// accent-coloured tile, at 16, 32 and 48 px, readable on light and dark tabs. Browsers also ask for
/// `/favicon.ico` on their own; without it each page load logged a 404 and an unknown request.
async fn favicon() -> impl IntoResponse {
    use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
    ([(CONTENT_TYPE, "image/x-icon"), (CACHE_CONTROL, "public, max-age=86400")], FAVICON)
}

const FAVICON: &[u8] = include_bytes!("../assets/favicon.ico");

/// The `<link>` that names the icon, its address carrying the icon's hash so a browser that cached
/// an older icon (or the 404 before it) asks again.
pub fn icon_link() -> &'static str {
    static LINK: OnceLock<String> = OnceLock::new();
    LINK.get_or_init(|| {
        use sha2::{Digest, Sha256};
        let hash = hex::encode(Sha256::digest(FAVICON));
        format!("<link rel=\"icon\" href=\"/favicon.ico?v={}\" sizes=\"16x16 32x32 48x48\">", &hash[..12])
    })
}

async fn health(State(st): State<AppState>) -> Result<&'static str, Error> {
    sqlx::query("SELECT 1").execute(st.store.pool()).await.map_err(oc_kit::OcError::from)?;
    Ok("ok")
}

/// The kit renders its sign-in page itself and has no footer slot for it: the disclaimer is put in
/// front of `</body>` of the HTML the sign-in routes answer with, and the icon link in front of `</head>`.
async fn sign_in_footer(req: axum::extract::Request, next: Next) -> axum::response::Response {
    let res = next.run(req).await;
    let html =
        res.headers().get(axum::http::header::CONTENT_TYPE).is_some_and(|v| v.as_bytes().starts_with(b"text/html"));
    if !html {
        return res;
    }
    let (mut parts, body) = res.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 1 << 20).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let page = String::from_utf8_lossy(&bytes).replacen("</head>", &format!("{}</head>", icon_link()), 1).replacen(
        "</body>",
        &format!("{FOOTER}</body>"),
        1,
    );
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    axum::response::Response::from_parts(parts, axum::body::Body::from(page))
}
