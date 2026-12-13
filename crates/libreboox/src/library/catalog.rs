//! The books catalog of Integrations → Library: every book libreboox publishes, newest first, 50
//! per page, filtered by a literal, case-insensitive substring of its name (`%`, `_` and `\` match
//! themselves), with where it came from and its state; or the hidden books.

use crate::app::AppState;
use crate::error::Error;
use crate::settings::{LibrarySettings, dir_of};
use crate::store::library::{SOURCE_TABLET, SOURCE_UPLOAD};

/// Books on one page.
pub const PAGE_SIZE: u32 = 50;

/// Where a book came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Uploaded in the web app.
    Upload,
    /// Uploaded by a tablet ("upload to cloud").
    Tablet,
    /// From WebDAV folders: the first one's name and how many more hold it.
    Webdav { folder: String, more: usize },
}

/// One row of the catalog. For a hidden book, `book_id` is its SHA-256 (what shows it again).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogRow {
    pub book_id: String,
    /// The name without its extension.
    pub title: String,
    pub name: String,
    pub size: i64,
    pub source: Source,
    /// "In library", "Waiting", "Removing…", "Not added: record already used on the tablet",
    /// "Hidden".
    pub state: String,
    pub created_at: i64,
    /// Remove (or Hide) is offered. A tablet's book is Download only until the tablet test
    /// confirms the record shape (spec, "Open for the tablet test").
    pub can_remove: bool,
}

/// `query` as a `LIKE` pattern matching it anywhere, literally: `%`, `_` and `\` are escaped with
/// `\`. A blank query matches everything.
pub fn like_pattern(query: &str) -> String {
    let mut p = String::with_capacity(query.len() + 2);
    p.push('%');
    for c in query.trim().chars() {
        if matches!(c, '%' | '_' | '\\') {
            p.push('\\');
        }
        p.push(c);
    }
    p.push('%');
    p
}

/// The name without its extension.
pub fn title(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

fn state_words(state: &str, removing: bool) -> &'static str {
    if removing {
        return "Removing…";
    }
    match state {
        "published" => "In library",
        "blocked" => "Not added: record already used on the tablet",
        _ => "Waiting",
    }
}

/// A folder's shown name: its last path segment, or the account's label for the account's root.
fn folder_name(lib: &LibrarySettings, labels: &[(String, String)], account: &str, path: &str) -> String {
    match dir_of(lib, account, path) {
        Some(d) => match d.path.rsplit('/').find(|p| !p.is_empty()) {
            Some(last) => last.to_owned(),
            None => labels.iter().find(|(id, _)| id == account).map_or_else(|| account.to_owned(), |(_, l)| l.clone()),
        },
        // No listed folder holds it any more: the folder it was found in.
        None => path.rsplit_once('/').map_or("", |(dir, _)| dir).rsplit('/').next().unwrap_or("").to_owned(),
    }
}

/// Page `page` (from 1) of the books whose name contains `query`, and how many match in all.
/// With `hidden`, the hidden books instead.
pub async fn page(st: &AppState, query: &str, page: u32, hidden: bool) -> Result<(Vec<CatalogRow>, u64), Error> {
    let pattern = like_pattern(query);
    let limit = i64::from(PAGE_SIZE);
    let offset = i64::from(page.max(1) - 1) * limit;
    if hidden {
        let total = st.store.hidden_count(&pattern).await?;
        let rows = st
            .store
            .hidden(&pattern, limit, offset)
            .await?
            .into_iter()
            .map(|h| CatalogRow {
                title: title(&h.name).to_owned(),
                book_id: h.sha256,
                name: h.name,
                size: 0,
                source: Source::Webdav { folder: String::new(), more: 0 },
                state: "Hidden".to_owned(),
                created_at: h.hidden_at,
                can_remove: false,
            })
            .collect();
        return Ok((rows, u64::try_from(total).unwrap_or(0)));
    }
    let settings = st.settings.current();
    let labels: Vec<(String, String)> = settings.nextcloud.iter().map(|a| (a.id.clone(), a.label.clone())).collect();
    let total = st.store.catalog_count(&pattern).await?;
    let mut rows = Vec::new();
    for b in st.store.catalog(&pattern, limit, offset).await? {
        let source = match b.source.as_str() {
            SOURCE_UPLOAD => Source::Upload,
            SOURCE_TABLET => Source::Tablet,
            _ => {
                let mut folders: Vec<String> = Vec::new();
                for f in st.store.copies_of(&b.book_id).await? {
                    let name = folder_name(&settings.library, &labels, &f.account, &f.path);
                    if !folders.contains(&name) {
                        folders.push(name);
                    }
                }
                if folders.is_empty() {
                    folders.push(folder_name(&settings.library, &labels, &b.account, &b.path));
                }
                Source::Webdav { more: folders.len() - 1, folder: folders.swap_remove(0) }
            }
        };
        rows.push(CatalogRow {
            title: title(&b.name).to_owned(),
            state: state_words(&b.state, b.removing).to_owned(),
            can_remove: source != Source::Tablet && !b.removing,
            book_id: b.book_id,
            name: b.name,
            size: b.size,
            source,
            created_at: b.created_at,
        });
    }
    Ok((rows, u64::try_from(total).unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::like_pattern;

    #[test]
    fn like_pattern_is_literal() {
        assert_eq!(like_pattern("100%"), "%100\\%%");
        assert_eq!(like_pattern("a_b"), "%a\\_b%");
        assert_eq!(like_pattern("c:\\x"), "%c:\\\\x%");
        assert_eq!(like_pattern("  "), "%%");
    }
}
