use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::extract::{FromRef, State};
use axum::http::{Method, StatusCode, Uri};
use axum::middleware::from_fn_with_state;
use axum::response::Response;
use axum::routing::get;
use oc_kit::assets::{AssetSet, app_assets, asset_router};
use oc_kit::auth::{AuthState, Branding, CurrentUser, resource_metadata_router};
use oc_kit::prefs::PagePrefs;
use oc_kit::security::{Limits, secure};
use oc_kit::ui::{Html, Page, Profile, TopBar};
use rust_embed::RustEmbed;

use crate::boox::sinks::{self, Category};
use crate::boox::{self, Boox};
use crate::config::{APP, Config};
use crate::error::Error;
use crate::gateway::Client as Gateway;
use crate::store::Store;

pub const BRANDING: Branding = Branding { app_name: "quire", logo_svg: include_str!("../assets/logo.svg") };

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub auth: AuthState,
    pub gateway: Gateway,
}

impl AppState {
    /// Opens the database (kit and app migrations) and sets up sign-in.
    pub async fn open(cfg: Config) -> Result<Self, Error> {
        let store = Store::open(&cfg.data_dir).await?;
        boox::oss::prepare(&cfg.data_dir)?;
        let dep = cfg.kit.deployment()?;
        let auth = AuthState::new(store.pool().clone(), dep, cfg.kit.auth.clone(), APP, BRANDING, APP).await?;
        let gateway = Gateway::new(&cfg.gateway, store.uid())?;
        Ok(Self { cfg: Arc::new(cfg), store, auth, gateway })
    }
}

impl FromRef<AppState> for AuthState {
    fn from_ref(s: &AppState) -> AuthState {
        s.auth.clone()
    }
}

#[derive(RustEmbed)]
#[folder = "assets/"]
struct QuireFiles;

static ASSETS: OnceLock<(&'static AssetSet, Router)> = OnceLock::new();

pub(crate) fn assets() -> &'static (&'static AssetSet, Router) {
    ASSETS.get_or_init(|| app_assets::<QuireFiles>("_quire"))
}

/// Everything quire serves. `boox::dispatch` runs first: a request it recognises is answered by the
/// BOOX side with its own small header set. Everything else reaches the owner UI inside oc-kit's
/// security stack, where the owner pages sit behind sessions and the fallback records the request.
pub async fn build(st: AppState) -> Result<Router, Error> {
    let dep = st.cfg.kit.deployment()?;
    let sessions = oc_kit::session::session_layer(st.store.pool(), APP, &dep).await?;
    let auth = st.auth.clone();
    let owner = Router::new()
        .route("/", get(home))
        .route("/healthz", get(health))
        .nest("/auth", oc_kit::auth::router(auth.clone()).with_state(auth.clone()))
        .nest("/_oc/prefs", oc_kit::prefs::prefs_router().with_state(auth.clone()))
        .merge(resource_metadata_router().with_state(auth))
        .with_state(st.clone())
        .layer(sessions);
    let unknown = Router::new().fallback(unknown).with_state(st.clone());
    let ui = owner.merge(asset_router()).merge(assets().1.clone()).merge(unknown);
    let ui = secure(ui, &dep, &st.cfg.kit.trusted_proxies, Limits::default());
    Ok(ui.layer(from_fn_with_state(Boox::new(st, dep), boox::dispatch)))
}

/// Neither a BOOX route nor an owner page: recorded as `unknown`, then `404`.
async fn unknown(State(st): State<AppState>, method: Method, uri: Uri) -> StatusCode {
    sinks::record(&st.store, &method, uri.path(), Category::Unknown).await;
    StatusCode::NOT_FOUND
}

async fn health(State(st): State<AppState>) -> Result<&'static str, Error> {
    sqlx::query("SELECT 1").execute(st.store.pool()).await.map_err(oc_kit::OcError::from)?;
    Ok("ok")
}

async fn home(CurrentUser(user): CurrentUser, PagePrefs(prefs, source): PagePrefs) -> Response {
    use axum::response::IntoResponse;
    let top = TopBar::new(BRANDING, "/", prefs, Some(user));
    Page::new("quire", Profile::Everyday, top, Html::default(), source).into_response()
}
