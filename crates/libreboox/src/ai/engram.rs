//! The owner's engram (Integrations → AI, engram), for the tablet's chat and reading assistant:
//! search for `{notes}`, `POST /api/v1/ask` for an `engram_ask` prompt and `POST /api/v1/capture`
//! for an `engram_keep` prompt (engram's `docs/api.md`).
//!
//! Built like [`super::client`]: the same HTTP stack (no redirects, no proxy), the token as
//! `Authorization: Bearer`, never in an error, `Debug` output or log line; errors and log lines
//! name no URL. Nothing here exists for the tablet while engram is not set up.

use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use url::Url;

use super::client::{AiClient, AiError, checked, logged, read_capped};
use crate::app::AppState;
use crate::error::Error;
use crate::settings::ENGRAM_TOKEN;

/// Hits a `{notes}` search asks for.
pub const NOTES_HITS: usize = 6;
/// The excerpts `{notes}` fills in, in characters at most.
pub const NOTES_CHARS: usize = 6000;
/// Related notes listed after a keep.
const RELATED: usize = 3;
/// A related note's snippet, in characters at most.
const SNIPPET_CHARS: usize = 80;

/// The tablet's message when `{notes}` could not be filled in (owner decision d, 2026-12-19:
/// refuse rather than answer without the notes).
pub const MSG_NOTES_FAILED: &str = "Your notes could not be searched.";
/// The tablet's message when engram did not answer an `engram_ask` or `engram_keep` prompt.
pub const MSG_ENGRAM_FAILED: &str = "engram did not answer.";
/// The tablet's message for an engram prompt while engram is not set up.
pub const MSG_ENGRAM_NOT_SET_UP: &str = "engram is not set up in libreboox.";

/// engram's address and token.
#[derive(Clone)]
pub struct Engram {
    base: Url,
    token: String,
}

impl std::fmt::Debug for Engram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engram").field("base", &self.base.as_str()).finish_non_exhaustive()
    }
}

impl Engram {
    /// User info, query and fragment are dropped.
    pub fn new(mut base: Url, token: String) -> Self {
        let _ = base.set_username("");
        let _ = base.set_password(None);
        base.set_query(None);
        base.set_fragment(None);
        if !base.path().ends_with('/') {
            let p = format!("{}/", base.path());
            base.set_path(&p);
        }
        Self { base, token }
    }

    fn url(&self, rel: &str) -> Result<Url, AiError> {
        self.base.join(rel).map_err(|_| AiError::Unreachable)
    }
}

/// engram as set up, with its token; `None` while it is not set up or has no token.
pub async fn connection(st: &AppState) -> Result<Option<Engram>, Error> {
    let Some(conn) = st.settings.current().ai.engram.clone() else { return Ok(None) };
    Ok(st.store.secret(ENGRAM_TOKEN).await?.filter(|t| !t.is_empty()).map(|t| Engram::new(conn.url, t)))
}

/// A search row, as far as libreboox reads it.
#[derive(Clone, Deserialize)]
pub struct Hit {
    #[serde(default)]
    pub corpus_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub text: String,
}

impl std::fmt::Debug for Hit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hit").field("text_len", &self.text.len()).finish_non_exhaustive()
    }
}

impl Hit {
    /// The title, or the text's opening when there is none.
    fn label(&self) -> String {
        match self.title.as_deref().map(str::trim) {
            Some(t) if !t.is_empty() => t.to_owned(),
            _ => clip(&self.text, SNIPPET_CHARS),
        }
    }
}

#[derive(Deserialize)]
struct List {
    #[serde(default)]
    items: Vec<Hit>,
}

/// engram's answer from the notes.
#[derive(Deserialize)]
pub struct Answer {
    #[serde(default)]
    pub answer: String,
    #[serde(default)]
    pub citations: Vec<Hit>,
    #[serde(default)]
    pub abstained: bool,
}

/// What a capture stored.
#[derive(Deserialize)]
pub struct Kept {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub duplicate: bool,
}

impl AiClient {
    fn engram_request(&self, e: &Engram, method: Method, rel: &str) -> Result<reqwest::RequestBuilder, AiError> {
        let (http, _) = self.parts();
        Ok(http.ok_or(AiError::Unreachable)?.request(method, e.url(rel)?).bearer_auth(&e.token))
    }

    async fn engram_json<T: serde::de::DeserializeOwned>(
        &self,
        op: &'static str,
        rb: reqwest::RequestBuilder,
        within: std::time::Duration,
    ) -> Result<T, AiError> {
        let call = async {
            let resp = checked(rb.send().await?)?;
            serde_json::from_slice(&read_capped(resp).await?).map_err(|_| AiError::Parse)
        };
        match tokio::time::timeout(within, call).await {
            Err(_) => Err(logged(op, AiError::Timeout)),
            Ok(r) => r.map_err(|e| logged(op, e)),
        }
    }

    /// `GET /api/v1/search`: the best `limit` hits for `q`.
    pub async fn engram_search(&self, e: &Engram, q: &str, limit: usize) -> Result<Vec<Hit>, AiError> {
        let rb = self
            .engram_request(e, Method::GET, "api/v1/search")
            .map_err(|x| logged("engram_search", x))?
            .query(&[("q", q), ("limit", &limit.to_string())]);
        let list: List = self.engram_json("engram_search", rb, self.parts().1.idle).await?;
        Ok(list.items)
    }

    /// `POST /api/v1/ask`: an answer from the notes, in one piece (within `Timings::total`).
    pub async fn engram_ask(&self, e: &Engram, q: &str) -> Result<Answer, AiError> {
        let rb = self.engram_request(e, Method::POST, "api/v1/ask").map_err(|x| logged("engram_ask", x))?;
        self.engram_json("engram_ask", rb.json(&json!({ "q": q })), self.parts().1.total).await
    }

    /// `POST /api/v1/capture` with `text` as `text/plain`.
    pub async fn engram_capture(&self, e: &Engram, text: &str) -> Result<Kept, AiError> {
        let rb = self.engram_request(e, Method::POST, "api/v1/capture").map_err(|x| logged("engram_capture", x))?;
        let rb = rb.header(reqwest::header::CONTENT_TYPE, "text/plain; charset=utf-8").body(text.to_owned());
        self.engram_json("engram_capture", rb, self.parts().1.idle).await
    }

    /// `GET /api/v1/status`: engram answers and takes the token (the AI page's Test).
    pub async fn engram_status(&self, e: &Engram) -> Result<(), AiError> {
        let rb = self.engram_request(e, Method::GET, "api/v1/status").map_err(|x| logged("engram_status", x))?;
        self.engram_json::<serde_json::Value>("engram_status", rb, self.parts().1.check).await.map(|_| ())
    }
}

/// `{notes}`: numbered excerpts, title then text, at most [`NOTES_CHARS`] in all; a hit that would
/// pass the limit is cut, the rest left out.
pub fn excerpts(hits: &[Hit]) -> String {
    let mut out = String::new();
    for (i, h) in hits.iter().enumerate() {
        let piece = format!("{}[{}] {}\n{}", if out.is_empty() { "" } else { "\n\n" }, i + 1, h.label(), h.text.trim());
        let room = NOTES_CHARS.saturating_sub(out.chars().count());
        if room == 0 {
            break;
        }
        out.extend(piece.chars().take(room));
    }
    out
}

/// What the tablet shows for engram's answer: the answer, then its sources' titles once each.
/// An abstention is shown as engram says it, without sources.
pub fn ask_reply(a: &Answer) -> String {
    let mut out = a.answer.trim().to_owned();
    if a.abstained {
        return out;
    }
    let mut seen: Vec<String> = Vec::new();
    for c in &a.citations {
        let l = c.label();
        if !l.is_empty() && !seen.contains(&l) {
            seen.push(l);
        }
    }
    if !seen.is_empty() {
        out.push_str("\n\nSources:");
        for l in seen {
            out.push_str("\n- ");
            out.push_str(&l);
        }
    }
    out
}

/// What the tablet shows after a keep: kept (or already there), then up to [`RELATED`] related
/// notes, leaving out the one just kept.
pub fn keep_reply(k: &Kept, related: &[Hit]) -> String {
    let mut out = if k.duplicate { "Already in engram." } else { "Kept in engram." }.to_owned();
    let rows: Vec<&Hit> = related.iter().filter(|h| h.corpus_id != k.id).take(RELATED).collect();
    if !rows.is_empty() {
        out.push_str("\n\nRelated:");
        for h in rows {
            out.push_str(&format!("\n- {}: {}", h.label(), clip(&h.text, SNIPPET_CHARS)));
        }
    }
    out
}

/// The text kept from a book: a provenance line when the book is known, then the text.
pub fn with_provenance(book: &str, author: &str, text: &str) -> String {
    let (book, author) = (book.trim(), author.trim());
    let line = match (book.is_empty(), author.is_empty()) {
        (true, _) => return text.trim().to_owned(),
        (false, true) => format!("From \"{book}\""),
        (false, false) => format!("From \"{book}\" by {author}"),
    };
    format!("{line}\n\n{}", text.trim())
}

/// Keeps `text` and finds what it relates to; the reply the tablet shows. A failed search after a
/// stored capture only leaves out the related notes.
pub async fn keep(client: &AiClient, e: &Engram, text: &str) -> Result<String, AiError> {
    let kept = client.engram_capture(e, text).await?;
    let related = client.engram_search(e, text, RELATED + 1).await.unwrap_or_default();
    Ok(keep_reply(&kept, &related))
}

/// Asks engram; the reply the tablet shows.
pub async fn ask(client: &AiClient, e: &Engram, q: &str) -> Result<String, AiError> {
    Ok(ask_reply(&client.engram_ask(e, q).await?))
}

/// `text`'s first `n` characters, whitespace folded, with `…` when cut.
fn clip(text: &str, n: usize) -> String {
    let folded = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.chars().count() <= n {
        return folded;
    }
    let mut s: String = folded.chars().take(n).collect();
    s.push('…');
    s
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn hit(corpus: &str, title: Option<&str>, text: &str) -> Hit {
        Hit { corpus_id: corpus.into(), title: title.map(Into::into), text: text.into() }
    }

    #[test]
    fn excerpts_are_numbered_and_capped() {
        let hits = vec![hit("a", Some("T1"), " one "), hit("b", None, "two words")];
        assert_eq!(excerpts(&hits), "[1] T1\none\n\n[2] two words\ntwo words");
        let long = vec![hit("a", Some("T"), &"x".repeat(NOTES_CHARS)), hit("b", Some("U"), "never")];
        let e = excerpts(&long);
        assert_eq!(e.chars().count(), NOTES_CHARS);
        assert!(!e.contains("never"));
    }

    #[test]
    fn provenance_names_what_is_known() {
        assert_eq!(with_provenance("Book", "Ann", " t "), "From \"Book\" by Ann\n\nt");
        assert_eq!(with_provenance("Book", "", "t"), "From \"Book\"\n\nt");
        assert_eq!(with_provenance("", "Ann", "t"), "t");
    }

    #[test]
    fn the_token_never_shows_in_debug() {
        let e = Engram::new(Url::parse("https://u:p@notes.lan/x?q=1#f").unwrap(), "et-secret".into());
        let d = format!("{e:?}");
        assert!(!d.contains("et-secret") && !d.contains("u:p"), "{d}");
        assert_eq!(e.url("api/v1/status").unwrap().as_str(), "https://notes.lan/x/api/v1/status");
    }
}
