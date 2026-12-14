//! USB setup (spec 2026-12-12-usb-setup-design, revised 2026-12-14): setup sessions, the step list
//! both runners execute, and what libreboox keeps per tablet. The routes are in `web::setup`.

pub mod info;
pub mod session;
pub mod steps;
