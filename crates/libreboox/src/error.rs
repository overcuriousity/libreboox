use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use oc_kit::OcError;

/// Every message is one sentence the owner can act on.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Config(String),
    /// Sync Gateway unreachable, refusing, or answering something unexpected. Never carries a
    /// session id, password or URL path.
    #[error("{0}")]
    Gateway(String),
    /// An owner-entered setting that [`crate::settings::Integrations::validate`] refused; `field`
    /// lets the form show the message at the right input.
    #[error("{msg}")]
    Invalid { field: crate::settings::Field, msg: String },
    #[error(transparent)]
    Kit(#[from] OcError),
    /// Not a failure: a restore is ready and the process leaves so that it is started again.
    #[error("Restarting to finish the restore.")]
    Restart,
}

impl Error {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Config(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Gateway(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Invalid { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Kit(e) => e.status(),
            Self::Restart => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        match self {
            Self::Kit(e) => e.into_response(),
            e => (e.status(), e.to_string()).into_response(),
        }
    }
}
