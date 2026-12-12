//! Devices: enrollment codes, the device list, revoke with Undo.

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
        .route("/devices/code", post(code))
        .route("/devices/{id}/revoke", post(revoke))
        .route("/devices/{id}/restore", post(restore))
}

#[derive(Template)]
#[template(path = "devices.html")]
struct DevicesPage {
    list: Html,
}

#[derive(Template)]
#[template(path = "device-list.html")]
struct DeviceList {
    devices: Vec<DeviceSummary>,
    /// USB setup records by device id.
    setups: std::collections::HashMap<String, crate::setup::record::Summary>,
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

    /// "Set up over USB 2027-01-15 08:00 UTC, companion 1.2 (3), 2 apps disabled, 3 settings changed".
    fn setup(&self, d: &DeviceSummary) -> Option<String> {
        let s = self.setups.get(&d.id)?;
        let mut parts = vec![format!("Set up over USB {} UTC", when(Some(s.updated_at)))];
        if let Some(c) = &s.companion {
            parts.push(format!("companion {c}"));
        }
        if s.entries == 0 {
            parts.push("nothing to undo".to_owned());
        } else {
            parts.push(match s.disabled {
                1 => "1 app disabled".to_owned(),
                n => format!("{n} apps disabled"),
            });
            parts.push(match s.settings {
                1 => "1 setting changed".to_owned(),
                n => format!("{n} settings changed"),
            });
        }
        Some(parts.join(", "))
    }

    /// Whether the device's setup record has anything left to undo.
    fn undoable(&self, d: &DeviceSummary) -> bool {
        self.setups.get(&d.id).is_some_and(|s| s.entries > 0)
    }

    fn icon(d: &DeviceSummary) -> Html {
        if d.revoked { Icon::Danger } else { Icon::Success }.sized(IconSize::Row)
    }
}

#[derive(Template)]
#[template(path = "enroll-code.html")]
struct EnrollCode {
    code: String,
}

impl EnrollCode {
    fn copy(&self) -> CopyButton {
        CopyButton::new(&self.code, "code")
    }
}

async fn list(st: &AppState) -> Result<DeviceList, Error> {
    Ok(DeviceList { devices: st.store.list_devices().await?, setups: st.store.setup_summaries().await? })
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    let body = Html::render(&DevicesPage { list: Html::render(&list(&st).await?) });
    Ok(everyday(&ctx, "/devices", "Devices", body).into_response())
}

/// The code appears in this answer only: it is stored hashed and never put in a URL or a log.
async fn code(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, Error> {
    let code = st.store.issue_enrollment_code().await?;
    Ok(Html::render(&EnrollCode { code }).into_response())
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
        parts.push(Notice::danger("Undo is no longer possible. Enroll the device again.").oob());
    }
    Ok(Html::join(parts).into_response())
}
