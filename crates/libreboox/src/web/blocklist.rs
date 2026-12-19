//! The block list (`docs/blocklist/`, generated from `docs/endpoints.md` by `tests/blocklist.rs`):
//! the BOOX hosts the owner may block with the companion's filter, or a firewall or DNS blocker of
//! their choice. Served to anyone as plain text, like the setup script: the lists are the same for
//! every libreboox and reveal nothing about this one.

use axum::Router;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use crate::app::AppState;

/// One host per line.
pub const LIST: &str = "/blocklist.txt";
/// Hosts-file format (`0.0.0.0 <host>`).
pub const HOSTS: &str = "/blocklist-hosts.txt";

const LIST_BODY: &str = include_str!("../../../../docs/blocklist/libreboox-blocklist.txt");
const HOSTS_BODY: &str = include_str!("../../../../docs/blocklist/libreboox-hosts.txt");

pub fn routes() -> Router<AppState> {
    Router::new().route(LIST, get(|| async { text(LIST_BODY) })).route(HOSTS, get(|| async { text(HOSTS_BODY) }))
}

fn text(body: &'static str) -> Response {
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], body).into_response()
}
