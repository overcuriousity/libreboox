//! A small WebDAV client for one Nextcloud account: check, list a folder, stat a file, stream a
//! file, and write a file back with `If-Match` (write-back folders only; see `library::writeback`).
//!
//! Outbound only to the account's own origin (a redirect elsewhere is an error; a PUT follows no
//! redirect at all). Credentials are passed to reqwest's `basic_auth` and appear in no error text,
//! `Debug` output or log line.

use std::path::Path;
use std::time::Duration;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use reqwest::{Method, StatusCode, redirect};
use time::OffsetDateTime;
use url::Url;

use crate::settings::NextcloudAccount;

/// Secret-table id of an account's app password.
pub fn secret_id(account_id: &str) -> String {
    format!("nextcloud:{account_id}")
}

/// Everything but RFC 3986 unreserved characters is escaped inside a path segment.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
/// Cap on a PROPFIND body (64 MiB, room for a large flat folder); a larger answer is `Parse`.
const MAX_BODY: usize = 64 * 1024 * 1024;
/// `check` is interactive (the owner waits on the Integrations page), so it gives up sooner than a listing.
const CHECK_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_REDIRECTS: usize = 5;

/// Never carries the password, an Authorization header, or URL user info.
#[derive(Debug, thiserror::Error)]
pub enum WebdavError {
    #[error("The WebDAV server refused the user name or password.")]
    Auth,
    #[error("The WebDAV server refused the request.")]
    Forbidden,
    #[error("The WebDAV server has no such file or folder.")]
    NotFound,
    #[error("The WebDAV server answered with status {0}.")]
    Status(u16),
    #[error("The WebDAV server did not answer in time.")]
    Timeout,
    #[error("The WebDAV server could not be reached.")]
    Unreachable,
    #[error("The WebDAV server redirected to another address or too many times; not followed.")]
    Redirect,
    #[error("The WebDAV server sent a listing that could not be read.")]
    Parse,
    #[error("The folder or file name is not valid.")]
    BadPath,
    #[error("The file to upload could not be read.")]
    Local,
}

/// What a [`Webdav::put_if_match`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutOutcome {
    /// Written; the new ETag when the answer carried one (`ETag`, else `OC-ETag`).
    Written(Option<String>),
    /// 412: the file is no longer the one with that ETag; nothing was written.
    PreconditionFailed,
}

impl From<reqwest::Error> for WebdavError {
    fn from(e: reqwest::Error) -> Self {
        if e.is_timeout() {
            Self::Timeout
        } else if e.is_redirect() {
            Self::Redirect
        } else {
            Self::Unreachable
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFile {
    /// Relative to the account root, decoded, no leading slash.
    pub path: String,
    pub name: String,
    pub size: u64,
    pub etag: Option<String>,
    pub modified: Option<OffsetDateTime>,
}

#[derive(Clone)]
pub struct Webdav {
    /// Total timeout 30 s: PROPFIND.
    short: reqwest::Client,
    /// No total timeout, 30 s idle: file bodies.
    stream: reqwest::Client,
    /// As `stream`, but follows no redirect: uploads.
    upload: reqwest::Client,
    base: Url,
    user: String,
    password: String,
}

impl std::fmt::Debug for Webdav {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Webdav").field("host", &self.base.host_str()).field("user", &self.user).finish_non_exhaustive()
    }
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme() && a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default()
}

fn policy(origin: Url) -> redirect::Policy {
    redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS || !same_origin(attempt.url(), &origin) {
            attempt.error("redirect refused")
        } else {
            attempt.follow()
        }
    })
}

impl Webdav {
    pub fn new(account: &NextcloudAccount, password: &str) -> Result<Self, WebdavError> {
        let mut base = account.url.clone();
        // User info in the URL is never used: credentials come from the account fields.
        let _ = base.set_username("");
        let _ = base.set_password(None);
        base.set_query(None);
        base.set_fragment(None);
        if !base.path().ends_with('/') {
            let p = format!("{}/", base.path());
            base.set_path(&p);
        }
        let build = |total: Option<Duration>, read: Option<Duration>| build_with(policy(base.clone()), total, read);
        Ok(Self {
            short: build(Some(Duration::from_secs(30)), None)?,
            stream: build(None, Some(Duration::from_secs(30)))?,
            upload: build_with(redirect::Policy::none(), None, Some(Duration::from_secs(30)))?,
            base,
            user: account.user.clone(),
            password: password.to_owned(),
        })
    }
}

fn build_with(
    redirect: redirect::Policy,
    total: Option<Duration>,
    read: Option<Duration>,
) -> Result<reqwest::Client, WebdavError> {
    let mut b = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .redirect(redirect)
        .no_proxy()
        .user_agent("libreboox");
    if let Some(t) = total {
        b = b.timeout(t);
    }
    if let Some(r) = read {
        b = b.read_timeout(r);
    }
    b.build().map_err(|_| WebdavError::Unreachable)
}

impl Webdav {
    /// `rel` is relative to the account root and decoded; every segment is escaped.
    fn url_for(&self, rel: &str, dir: bool) -> Result<Url, WebdavError> {
        let mut out = self.base.path().to_owned();
        let segs: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
        if segs.iter().any(|s| *s == ".." || *s == "." || s.contains('\0')) {
            return Err(WebdavError::BadPath);
        }
        out.push_str(&segs.iter().map(|s| utf8_percent_encode(s, SEGMENT).to_string()).collect::<Vec<_>>().join("/"));
        if dir && !segs.is_empty() {
            out.push('/');
        }
        let mut u = self.base.clone();
        u.set_path(&out);
        Ok(u)
    }

    fn propfind(&self, url: Url, depth: &str) -> Result<reqwest::RequestBuilder, WebdavError> {
        let method = Method::from_bytes(b"PROPFIND").map_err(|_| WebdavError::Unreachable)?;
        Ok(self.short.request(method, url).basic_auth(&self.user, Some(&self.password)).header("Depth", depth))
    }

    fn status(code: StatusCode) -> Result<(), WebdavError> {
        match code.as_u16() {
            200..=299 => Ok(()),
            401 => Err(WebdavError::Auth),
            403 => Err(WebdavError::Forbidden),
            404 => Err(WebdavError::NotFound),
            c => Err(WebdavError::Status(c)),
        }
    }

    /// PROPFIND Depth 0 on the account URL.
    pub async fn check(&self) -> Result<(), WebdavError> {
        // A probe: a server that accepts but never answers is reported within CHECK_TIMEOUT.
        let resp = self.propfind(self.base.clone(), "0")?.timeout(CHECK_TIMEOUT).send().await?;
        Self::status(resp.status())
    }

    /// Files (not folders) directly in `dir`, which is relative to the account URL.
    pub async fn list(&self, dir: &str) -> Result<Vec<RemoteFile>, WebdavError> {
        Ok(self.list_entries(dir).await?.0)
    }

    /// Files directly in `dir`, and the paths of the folders directly in it (relative to the
    /// account root like [`RemoteFile::path`], no trailing slash).
    pub async fn list_entries(&self, dir: &str) -> Result<(Vec<RemoteFile>, Vec<String>), WebdavError> {
        let url = self.url_for(dir, true)?;
        let mut resp = self.propfind(url.clone(), "1")?.body(PROPFIND_BODY).send().await?;
        Self::status(resp.status())?;
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            if body.len() + chunk.len() > MAX_BODY {
                return Err(WebdavError::Parse);
            }
            body.extend_from_slice(&chunk);
        }
        let text = std::str::from_utf8(&body).map_err(|_| WebdavError::Parse)?;
        let base_path = decode(self.base.path());
        parse_listing(text, &decode(url.path()), &base_path, self.base.host_str())
    }

    /// One file's listing entry: PROPFIND at Depth 0.
    pub async fn stat(&self, path: &str) -> Result<RemoteFile, WebdavError> {
        let url = self.url_for(path, false)?;
        let parent = path.trim_matches('/').rsplit_once('/').map_or("", |(p, _)| p);
        let dir = self.url_for(parent, true)?;
        let mut resp = self.propfind(url, "0")?.body(PROPFIND_BODY).send().await?;
        Self::status(resp.status())?;
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            if body.len() + chunk.len() > MAX_BODY {
                return Err(WebdavError::Parse);
            }
            body.extend_from_slice(&chunk);
        }
        let text = std::str::from_utf8(&body).map_err(|_| WebdavError::Parse)?;
        let (files, _) = parse_listing(text, &decode(dir.path()), &decode(self.base.path()), self.base.host_str())?;
        let want = path.trim_matches('/');
        files.into_iter().find(|f| f.path == want).ok_or(WebdavError::Parse)
    }

    /// Replaces the file at `path` with `file`'s bytes (streamed), only if the server's ETag is
    /// still `etag` (`If-Match`). Follows no redirect; gives up after 60 s plus 1 s per MiB.
    pub async fn put_if_match(&self, path: &str, file: &Path, etag: &str) -> Result<PutOutcome, WebdavError> {
        let url = self.url_for(path, false)?;
        let etag = reqwest::header::HeaderValue::from_str(etag).map_err(|_| WebdavError::Parse)?;
        let f = tokio::fs::File::open(file).await.map_err(|_| WebdavError::Local)?;
        let len = f.metadata().await.map_err(|_| WebdavError::Local)?.len();
        let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(f));
        let resp = self
            .upload
            .put(url)
            .basic_auth(&self.user, Some(&self.password))
            .header(reqwest::header::IF_MATCH, etag)
            .header(reqwest::header::CONTENT_LENGTH, len)
            .header(reqwest::header::CONTENT_TYPE, "application/pdf")
            .timeout(Duration::from_secs(60 + len / (1 << 20)))
            .body(body)
            .send()
            .await?;
        match resp.status().as_u16() {
            412 => Ok(PutOutcome::PreconditionFailed),
            300..=399 => Err(WebdavError::Redirect),
            _ => {
                Self::status(resp.status())?;
                let h = resp.headers();
                let etag = [reqwest::header::ETAG.as_str(), "oc-etag"]
                    .iter()
                    .find_map(|n| h.get(*n).and_then(|v| v.to_str().ok()).map(str::trim).filter(|v| !v.is_empty()))
                    .map(str::to_owned);
                Ok(PutOutcome::Written(etag))
            }
        }
    }

    /// A file's bytes, streamed; the caller reads the body.
    pub async fn get(&self, path: &str) -> Result<reqwest::Response, WebdavError> {
        let url = self.url_for(path, false)?;
        let resp = self.stream.get(url).basic_auth(&self.user, Some(&self.password)).send().await?;
        Self::status(resp.status())?;
        Ok(resp)
    }
}

const PROPFIND_BODY: &str = r#"<?xml version="1.0"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:getcontentlength/><d:getetag/><d:getlastmodified/></d:prop></d:propfind>"#;

fn decode(s: &str) -> String {
    percent_decode_str(s).decode_utf8_lossy().into_owned()
}

fn parse_listing(
    xml: &str,
    dir_path: &str,
    base_path: &str,
    host: Option<&str>,
) -> Result<(Vec<RemoteFile>, Vec<String>), WebdavError> {
    const DAV: &str = "DAV:";
    let doc = roxmltree::Document::parse(xml).map_err(|_| WebdavError::Parse)?;
    let is = |n: &roxmltree::Node, name: &str| {
        n.is_element() && n.tag_name().name() == name && n.tag_name().namespace() == Some(DAV)
    };
    let root = doc.root_element();
    if !is(&root, "multistatus") {
        return Err(WebdavError::Parse);
    }
    let mut out = Vec::new();
    let mut dirs = Vec::new();
    for resp in root.children().filter(|n| is(n, "response")) {
        let Some(href) = resp.children().find(|n| is(n, "href")).and_then(|n| n.text()) else { continue };
        let href = href.trim();
        let raw_path = if href.starts_with("http://") || href.starts_with("https://") {
            let u = Url::parse(href).map_err(|_| WebdavError::Parse)?;
            if u.host_str() != host {
                continue; // an entry for another host is not ours
            }
            u.path().to_owned()
        } else {
            href.to_owned()
        };
        // Names become local cache file names later, so anything odd is skipped. A `/` in a name
        // (`%2F`) is skipped on purpose: Nextcloud forbids it.
        let Ok(full) = percent_decode_str(&raw_path).decode_utf8() else { continue };
        let full = full.into_owned();
        let Some(name) = full.strip_prefix(dir_path) else { continue };
        // A folder's href ends in `/`; only a collection may.
        let (name, slash) = name.strip_suffix('/').map_or((name, false), |n| (n, true));
        if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.chars().any(char::is_control) {
            continue; // the folder itself, or nested deeper
        }
        let mut props: Vec<roxmltree::Node> = Vec::new();
        for ps in resp.children().filter(|n| is(n, "propstat")) {
            let ok = ps.children().find(|n| is(n, "status")).and_then(|n| n.text()).is_some_and(|t| t.contains(" 200"));
            if ok {
                props.extend(ps.children().filter(|n| is(n, "prop")).flat_map(|p| p.children()));
            }
        }
        let text = |name: &str| props.iter().find(|n| is(n, name)).and_then(|n| n.text()).map(|t| t.trim().to_owned());
        let rel = full.strip_prefix(base_path).unwrap_or(&full).trim_matches('/').to_owned();
        if props.iter().any(|n| is(n, "resourcetype") && n.children().any(|c| is(&c, "collection"))) {
            dirs.push(rel);
            continue;
        }
        if slash {
            continue;
        }
        out.push(RemoteFile {
            path: rel,
            name: name.to_owned(),
            size: text("getcontentlength").and_then(|t| t.parse().ok()).unwrap_or(0),
            etag: text("getetag").filter(|t| !t.is_empty()),
            modified: text("getlastmodified")
                .and_then(|t| httpdate::parse_http_date(&t).ok())
                .map(OffsetDateTime::from),
        });
    }
    Ok((out, dirs))
}
