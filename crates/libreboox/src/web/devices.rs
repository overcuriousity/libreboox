//! Devices: the device list, revoke with Undo. Tablets are added by USB setup (`/setup`).

use askama::Template;
use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use oc_kit::OcError;
use oc_kit::ui::{Button, CopyButton, Html, HxAttrs, Icon, IconSize, Notice};

use super::{Ctx, everyday, when};
use crate::app::AppState;
use crate::devices::{DeviceSummary, Revoker};
use crate::error::Error;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/devices", get(page))
        .route("/devices/{id}/revoke", post(revoke))
        .route("/devices/{id}/restore", post(restore))
}

/// Seconds after a finish from which a report belongs to another run.
const LATER_RUN: i64 = 10 * 60;

#[derive(Template)]
#[template(path = "devices.html")]
struct DevicesPage {
    list: Html,
}

#[derive(Template)]
#[template(path = "device-list.html")]
struct DeviceList {
    devices: Vec<DeviceSummary>,
    /// USB setup by device id.
    setups: std::collections::HashMap<String, crate::setup::info::SetupInfo>,
}

impl DeviceList {
    fn name(d: &DeviceSummary) -> &str {
        d.model.as_deref().filter(|m| !m.is_empty()).unwrap_or("Unnamed device")
    }

    fn when(secs: &Option<i64>) -> String {
        when(*secs)
    }

    fn copy(d: &DeviceSummary) -> CopyButton {
        CopyButton::new(&d.account, "account")
    }

    /// "Set up over USB 2027-01-15 08:00 UTC, companion 1.2 (3)" for a finished setup; a run that
    /// did not finish says so with its time instead.
    fn setup(&self, d: &DeviceSummary) -> Option<String> {
        let s = self.setups.get(&d.id)?;
        let Some(done) = s.finished_at else {
            return Some(format!("Setup not finished (last run {} UTC)", when(Some(s.updated_at))));
        };
        let mut out = format!("Set up over USB {} UTC", when(Some(done)));
        if let Some(c) = &s.companion {
            out.push_str(&format!(", companion {c}"));
        }
        // A finished run reports its restart seconds later; a report long after is a later run.
        if s.updated_at > done + LATER_RUN {
            out.push_str(&format!("; a later run ({} UTC) did not finish", when(Some(s.updated_at))));
        }
        Some(out)
    }

    fn icon(d: &DeviceSummary) -> Html {
        if d.revoked { Icon::Danger } else { Icon::Success }.sized(IconSize::Row)
    }
}

async fn list(st: &AppState) -> Result<DeviceList, Error> {
    Ok(DeviceList { devices: st.store.list_devices().await?, setups: st.store.setup_infos().await? })
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    let body = Html::render(&DevicesPage { list: Html::render(&list(&st).await?) });
    Ok(everyday(&ctx, "/devices", "Devices", body).into_response())
}

async fn found(st: &AppState, id: &str) -> Result<DeviceSummary, Error> {
    st.store.device(id).await?.ok_or(Error::Kit(OcError::NotFound))
}

async fn revoke(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let device = found(&st, &id).await?;
    let notice = if crate::devices::revoke(&st, &id, Revoker::Owner).await? {
        let undo = Button::default("Undo")
            .attrs(HxAttrs::post(format!("/devices/{id}/restore")).target("#device-list").swap("outerHTML"));
        Notice::success(format!("Revoked '{}'", DeviceList::name(&device)))
            .action(undo)
            .autohide(oc_kit::trash::UNDO_MS)
    } else {
        Notice::info("Already revoked.").autohide(oc_kit::trash::UNDO_MS)
    };
    Ok(Html::join([Html::render(&list(&st).await?), notice.oob()]).into_response())
}

/// Undo of an owner's revoke. An active device just gets the list back.
async fn restore(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let device = found(&st, &id).await?;
    let restored = device.revoked && st.store.undo_revoke(&id).await?;
    let mut parts = vec![Html::render(&list(&st).await?)];
    if device.revoked && !restored {
        parts.push(
            Notice::danger("Undo is no longer possible. Set the tablet up again over USB (Set up tablet).").oob(),
        );
    }
    Ok(Html::join(parts).into_response())
}
