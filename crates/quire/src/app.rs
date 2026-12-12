use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::extract::{FromRef, State};
use axum::response::Response;
use axum::routing::get;
use oc_kit::assets::{AssetSet, app_assets, asset_router};
use oc_kit::auth::{AuthState, Branding, CurrentUser, resource_metadata_router};
use oc_kit::prefs::PagePrefs;
use oc_kit::security::{Limits, secure};
use oc_kit::ui::{Html, Page, Profile, TopBar};
use rust_embed::RustEmbed;

use crate::config::{APP, Config};
use crate::error::Error;
use crate::store::Store;

pub const BRANDING: Branding = Branding { app_name: "quire", logo_svg: include_str!("../assets/logo.svg") };

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub auth: AuthState,
}

impl AppState {
    /// Opens the database (kit and app migrations) and sets up sign-in.
    pub async fn open(cfg: Config) -> Result<Self, Error> {
        let store = Store::open(&cfg.data_dir).await?;
        let dep = cfg.kit.deployment()?;
        let auth = AuthState::new(store.pool().clone(), dep, cfg.kit.auth.clone(), APP, BRANDING, APP).await?;
        Ok(Self { cfg: Arc::new(cfg), store, auth })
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

fn assets() -> &'static (&'static AssetSet, Router) {
    ASSETS.get_or_init(|| app_assets::<QuireFiles>("_quire"))
}

/// Everything quire serves, inside oc-kit's security stack. The owner UI sits behind sessions;
/// the BOOX routes (Task A3) join next to the assets, outside the session layer.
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
    let app = owner.merge(asset_router()).merge(assets().1.clone());
    Ok(secure(app, &dep, &st.cfg.kit.trusted_proxies, Limits::default()))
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
