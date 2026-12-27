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
use crate::settings::{BITVAULT_PASSWORD, is_local_host};

const PRIVACY: &str = "unlisted";
const EXPIRY: &str = "24hour";
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);
/// The reader waits for the link, so a slow upload is given up eventually.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const REPLY_MAX: usize = 1 << 20;

/// Why bitvault gave no paste; the text is shown to the owner.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BitvaultError {
    #[error(
        "The libreboox server finds no server named {0}. Check the spelling. If the name opens on other devices, check the DNS server that machine uses."
    )]
    Dns(String),
    #[error("{0} refuses the connection. Check that bitvault or its proxy runs there, and the port.")]
    Refused(String),
    #[error(
        "{0} did not answer in time. A firewall may be in between, or the libreboox server cannot reach your network's own public address."
    )]
    Timeout(String),
    #[error("The certificate of {0} is not accepted: {1}. It must come from a public authority, with its full chain.")]
    Certificate(String, String),
    #[error("{0} does not speak https there. Check the port.")]
    NotHttps(String),
    #[error("{0} could not be reached: {1}.")]
    Unreachable(String, String),
    #[error("The proxy at {0} answers HTTP {1}: the bitvault behind it does not run or cannot be reached.")]
    Proxy(String, u16),
    #[error("{0} answers HTTP {1}, not as a bitvault does.")]
    Status(String, u16),
    #[error("{0} redirects to {1}. Enter that address if it is your bitvault.")]
    Redirect(String, String),
    #[error("{0} answers, but it is not a bitvault, or something like a sign-in page is in front of it.")]
    Unreadable(String),
    #[error("The HTTP client could not start.")]
    Client,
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

impl BitvaultError {
    /// Whether some server spoke HTTP there: that says more than another address nobody answers at.
    fn answered(&self) -> bool {
        matches!(self, Self::Proxy(..) | Self::Status(..) | Self::Redirect(..) | Self::Unreadable(_))
    }
}

fn client(timeout: Duration) -> Result<Client, BitvaultError> {
    Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(timeout)
        .redirect(redirect::Policy::none())
        .no_proxy()
        .user_agent("libreboox")
        .build()
        .map_err(|_| BitvaultError::Client)
}

/// `host`, or `host:port` where the port is not the scheme's own.
fn host(u: &Url) -> String {
    let name = u.host_str().unwrap_or_default();
    u.port().map_or_else(|| name.to_owned(), |p| format!("{name}:{p}"))
}

/// What a request to `u` failed of, from the causes behind reqwest's error.
fn failure(u: &Url, e: &reqwest::Error) -> BitvaultError {
    let mut causes = Vec::new();
    let mut cause = std::error::Error::source(e);
    let mut refused = false;
    while let Some(c) = cause {
        refused |=
            c.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused);
        causes.push(c.to_string());
        cause = c.source();
    }
    let any = |s: &str| causes.iter().any(|c| c.contains(s));
    let last = causes.last().cloned().unwrap_or_else(|| "no reason given".to_owned());
    if e.is_timeout() {
        BitvaultError::Timeout(host(u))
    } else if refused {
        BitvaultError::Refused(host(u))
    } else if any("dns error") {
        BitvaultError::Dns(u.host_str().unwrap_or_default().to_owned())
    } else if any("certificate") {
        let why = last.rsplit("certificate: ").next().unwrap_or(&last).to_owned();
        BitvaultError::Certificate(host(u), why)
    } else if any("InvalidContentType") {
        BitvaultError::NotHttps(host(u))
    } else {
        BitvaultError::Unreachable(host(u), last)
    }
}

fn status(u: &Url, s: StatusCode) -> BitvaultError {
    match s.as_u16() {
        n @ 502..=504 => BitvaultError::Proxy(host(u), n),
        n => BitvaultError::Status(host(u), n),
    }
}

/// `rel` below the address as the owner typed it, with or without a slash at its end.
fn at(base: &Url, rel: &str) -> Url {
    let mut u = base.clone();
    u.set_path(&format!("{}/api/v1/{rel}", base.path().trim_end_matches('/')));
    u.set_query(None);
    u.set_fragment(None);
    u
}

async fn reply<T: serde::de::DeserializeOwned>(u: &Url, mut res: reqwest::Response) -> Result<T, BitvaultError> {
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| failure(u, &e))? {
        if body.len() + chunk.len() > REPLY_MAX {
            return Err(BitvaultError::Unreadable(host(u)));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| BitvaultError::Unreadable(host(u)))
}

#[derive(Deserialize)]
struct Config {
    privacy_levels: Vec<String>,
    expiry_choices: Vec<String>,
    #[serde(default)]
    uploader_password_required: bool,
}

/// The addresses the owner may mean by `typed`, best guess first: always the start page (bitvault
/// lives at the root of its host), whatever page of it was pasted. Without a scheme that is https, and
/// http too inside the local network; http outside it becomes https. Empty when it is no address.
pub fn candidates(typed: &str) -> Vec<Url> {
    let typed = typed.trim();
    let root = |s: &str| {
        let mut u = Url::parse(s).ok().filter(|u| u.has_host())?;
        u.set_username("").ok()?;
        u.set_password(None).ok()?;
        u.set_path("/");
        u.set_query(None);
        u.set_fragment(None);
        Some(u)
    };
    let all = if !typed.contains("://") {
        vec![root(&format!("https://{typed}")), root(&format!("http://{typed}")).filter(is_local_host)]
    } else {
        match root(typed) {
            Some(u) if u.scheme() == "http" && !is_local_host(&u) => {
                // By the text: a URL's scheme cannot be changed without losing a port that is its own.
                vec![root(&format!("https{}", &typed[4..]))]
            }
            u => vec![u],
        }
    };
    all.into_iter().flatten().collect()
}

/// What [`find`] learned of the address to keep.
pub struct Found {
    pub url: Url,
    /// Whether creating pastes needs the uploader password, or why sharing will not work there.
    pub checked: Result<bool, BitvaultError>,
}

/// The first of `candidates` that is a bitvault, or else the first that answers at all, or else the
/// first, with what went wrong there. `None` without candidates.
pub async fn find(candidates: Vec<Url>) -> Option<Found> {
    let mut best: Option<Found> = None;
    for url in candidates {
        let found = probe(url).await;
        match found.checked {
            Ok(_) | Err(BitvaultError::NoUnlisted | BitvaultError::NoExpiry) => return Some(found),
            Err(ref e) => {
                if best.as_ref().is_none_or(|b| e.answered() && !b.checked.as_ref().is_err_and(BitvaultError::answered))
                {
                    best = Some(found);
                }
            }
        }
    }
    best
}

/// Asks the server at `url`, and where it redirects on the same host.
async fn probe(url: Url) -> Found {
    match config(&url).await {
        Err(Refusal::Moved(to)) => match config(&to).await {
            Ok(needs) => Found { url: to, checked: Ok(needs) },
            Err(Refusal::Moved(_)) => {
                let checked = Err(BitvaultError::Redirect(host(&url), to.to_string()));
                Found { url, checked }
            }
            Err(Refusal::Failed(e)) => Found { url: to, checked: Err(e) },
        },
        Err(Refusal::Failed(e)) => Found { url, checked: Err(e) },
        Ok(needs) => Found { url, checked: Ok(needs) },
    }
}

enum Refusal {
    /// The start page of the same host under another scheme or port.
    Moved(Url),
    Failed(BitvaultError),
}

impl From<BitvaultError> for Refusal {
    fn from(e: BitvaultError) -> Self {
        Self::Failed(e)
    }
}

/// Whether the server at `base` takes what [`upload`] sends, and whether it wants a password.
async fn config(base: &Url) -> Result<bool, Refusal> {
    let at = at(base, "config");
    let res = client(CHECK_TIMEOUT)?.get(at.clone()).send().await.map_err(|e| failure(base, &e))?;
    if res.status().is_redirection() {
        let to =
            res.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()).and_then(|l| at.join(l).ok());
        let Some(to) = to else {
            return Err(status(base, res.status()).into());
        };
        let root = candidates(to.as_str()).into_iter().next();
        return Err(match root.filter(|r| r.host() == base.host() && r != base) {
            Some(root) => Refusal::Moved(root),
            None if to.host() == base.host() => BitvaultError::Unreadable(host(base)).into(),
            None => BitvaultError::Redirect(host(base), to.origin().ascii_serialization()).into(),
        });
    }
    if !res.status().is_success() {
        return Err(status(base, res.status()).into());
    }
    let c: Config = reply(base, res).await?;
    if !c.privacy_levels.iter().any(|p| p == PRIVACY) {
        return Err(BitvaultError::NoUnlisted.into());
    }
    if !c.expiry_choices.iter().any(|e| e == EXPIRY) {
        return Err(BitvaultError::NoExpiry.into());
    }
    Ok(c.uploader_password_required)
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
        .map_err(|_| BitvaultError::Client)?;
    // bitvault reads the options before the file.
    let form = Form::new().text("privacy", PRIVACY).text("expiry", EXPIRY).part("file", part);
    let mut req = client(UPLOAD_TIMEOUT)?.post(at(base, "pastes")).multipart(form);
    if let Some(p) = password {
        req = req.header("x-uploader-password", p.as_bytes());
    }
    let res = req.send().await.map_err(|e| failure(base, &e))?;
    match res.status() {
        s if s.is_success() => {}
        StatusCode::FORBIDDEN => return Err(BitvaultError::Password),
        StatusCode::PAYLOAD_TOO_LARGE => return Err(BitvaultError::TooLarge),
        s => return Err(status(base, s)),
    }
    let c: Created = reply(base, res).await?;
    // The phone opens whatever the code holds.
    Some(c.url).filter(|u| matches!(u.scheme(), "http" | "https")).ok_or_else(|| BitvaultError::Unreadable(host(base)))
}

#[cfg(test)]
mod tests {
    use super::candidates;

    #[test]
    fn what_the_owner_may_mean() {
        let of = |typed: &str| candidates(typed).iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(of("paste.example.org"), ["https://paste.example.org/"]);
        assert_eq!(of(" http://paste.example.org/a-b-c "), ["https://paste.example.org/"]);
        assert_eq!(of("HTTP://paste.example.org"), ["https://paste.example.org/"]);
        assert_eq!(of("https://u:p@paste.example.org:8443/api/v1?x#y"), ["https://paste.example.org:8443/"]);
        assert_eq!(of("nas:8080"), ["https://nas:8080/", "http://nas:8080/"]);
        assert_eq!(of("http://192.168.1.5:8080/list"), ["http://192.168.1.5:8080/"]);
        assert_eq!(of("ftp://paste.example.org"), ["ftp://paste.example.org/"], "refused with the reason when saved");
        assert!(of("not an address").is_empty());
        assert!(of("https://").is_empty());
    }
}
