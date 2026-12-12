//! USB setup (spec 2026-12-12-usb-setup-design): setup sessions, the step list both runners execute,
//! and the per-tablet setup record. The routes are in `web::setup`.

pub mod record;
pub mod session;
pub mod steps;
