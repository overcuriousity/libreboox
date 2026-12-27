//! The owner's bitvault (<https://github.com/overcuriousity/bitvault>), which takes the files that
//! NeoReader shares by QR code when its address is set (`boox::share`).
//!
//! A file becomes one unlisted paste that expires after 24 hours, as the reader promises. Unlisted
//! means: not encrypted and open to whoever has the address, but not on bitvault's public list. The
//! uploader password goes along where the server wants one. No password or paste address is logged.

use std::time::Duration;

use reqwest::multipart::{Form, Part};
use reqwest::{Client, StatusCode, redirect};
use serde::Deserialize;
use tokio_util::io::ReaderStream;
use url::Url;

use crate::app::AppState;
use crate::error::Error;
use crate::settings::BITVAULT_PASSWORD;

const PRIVACY: &str = "unlisted";
const EXPIRY: &str = "24hour";
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);
/// The reader waits for the link, so a slow upload is given up eventually.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const REPLY_MAX: usize = 1 << 20;

/// Why bitvault gave no paste; the text is shown to the owner.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BitvaultError {
    #[error("bitvault did not answer.")]
    Unreachable,
    #[error("There is no bitvault at this address (HTTP {0}).")]
    Status(u16),
    #[error("The answer is not a bitvault's.")]
    Unreadable,
    #[error("bitvault refused the uploader password.")]
    Password,
    #[error("The file is too large for bitvault.")]
    TooLarge,
    #[error("This bitvault asks for an uploader password.")]
    PasswordMissing,
    #[error("This bitvault does not offer unlisted pastes.")]
    NoUnlisted,
    #[error("This bitvault does not offer an expiry of 24 hours.")]
    NoExpiry,
}

fn client(timeout: Duration) -> Result<Client, BitvaultError> {
    Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(timeout)
        .redirect(redirect::Policy::none())
        .no_proxy()
        .user_agent("libreboox")
        .build()
        .map_err(|_| BitvaultError::Unreachable)
}

/// `rel` below the address as the owner typed it, with or without a slash at its end.
fn at(base: &Url, rel: &str) -> Url {
    let mut u = base.clone();
    u.set_path(&format!("{}/api/v1/{rel}", base.path().trim_end_matches('/')));
    u.set_query(None);
    u.set_fragment(None);
    u
}

async fn reply<T: serde::de::DeserializeOwned>(mut res: reqwest::Response) -> Result<T, BitvaultError> {
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|_| BitvaultError::Unreachable)? {
        if body.len() + chunk.len() > REPLY_MAX {
            return Err(BitvaultError::Unreadable);
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| BitvaultError::Unreadable)
}

#[derive(Deserialize)]
struct Config {
    #[serde(default)]
    privacy_levels: Vec<String>,
    #[serde(default)]
    expiry_choices: Vec<String>,
    #[serde(default)]
    uploader_password_required: bool,
}

/// Whether the server at `base` takes what [`upload`] sends. The password itself is not tried.
pub async fn check(base: &Url, has_password: bool) -> Result<(), BitvaultError> {
    let res = client(CHECK_TIMEOUT)?.get(at(base, "config")).send().await.map_err(|_| BitvaultError::Unreachable)?;
    if !res.status().is_success() {
        return Err(BitvaultError::Status(res.status().as_u16()));
    }
    let c: Config = reply(res).await?;
    if !c.privacy_levels.iter().any(|p| p == PRIVACY) {
        return Err(BitvaultError::NoUnlisted);
    }
    if !c.expiry_choices.iter().any(|e| e == EXPIRY) {
        return Err(BitvaultError::NoExpiry);
    }
    if c.uploader_password_required && !has_password {
        return Err(BitvaultError::PasswordMissing);
    }
    Ok(())
}

#[derive(Deserialize)]
struct Created {
    url: Url,
}

/// Makes `file` (`size` bytes, called `name`) a paste at `base`; answers its address.
pub async fn upload(
    st: &AppState,
    base: &Url,
    name: &str,
    content_type: &str,
    file: tokio::fs::File,
    size: u64,
) -> Result<Result<Url, BitvaultError>, Error> {
    let password = st.store.secret(BITVAULT_PASSWORD).await?;
    Ok(send(base, password.as_deref(), name, content_type, file, size).await)
}

async fn send(
    base: &Url,
    password: Option<&str>,
    name: &str,
    content_type: &str,
    file: tokio::fs::File,
    size: u64,
) -> Result<Url, BitvaultError> {
    let part = Part::stream_with_length(reqwest::Body::wrap_stream(ReaderStream::new(file)), size)
        .file_name(name.to_owned())
        .mime_str(content_type)
        .map_err(|_| BitvaultError::Unreadable)?;
    // bitvault reads the options before the file.
    let form = Form::new().text("privacy", PRIVACY).text("expiry", EXPIRY).part("file", part);
    let mut req = client(UPLOAD_TIMEOUT)?.post(at(base, "pastes")).multipart(form);
    if let Some(p) = password {
        req = req.header("x-uploader-password", p.as_bytes());
    }
    let res = req.send().await.map_err(|_| BitvaultError::Unreachable)?;
    match res.status() {
        s if s.is_success() => {}
        StatusCode::FORBIDDEN => return Err(BitvaultError::Password),
        StatusCode::PAYLOAD_TOO_LARGE => return Err(BitvaultError::TooLarge),
        s => return Err(BitvaultError::Status(s.as_u16())),
    }
    let c: Created = reply(res).await?;
    // The phone opens whatever the code holds.
    Some(c.url).filter(|u| matches!(u.scheme(), "http" | "https")).ok_or(BitvaultError::Unreadable)
}
