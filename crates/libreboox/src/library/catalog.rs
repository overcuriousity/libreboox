//! The books catalog of Integrations → Library: every book libreboox publishes, newest first, 50
//! per page, filtered by a literal, case-insensitive substring of its name (`%`, `_` and `\` match
//! themselves), with where it came from and its state; or the hidden books. A book a listed folder
//! holds shows that folder, whatever else holds it.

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
    /// In listed WebDAV folders: the first one's name, how many more hold it, and whether it was
    /// uploaded too.
    Webdav { folder: String, more: usize, uploaded: bool },
    /// From a WebDAV folder no longer listed, kept by "Remove folder, keep books".
    Kept { folder: String },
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
    /// "In library", "Waiting", "Removing…", "Deleted on the tablet", "Not added: record already
    /// used on the tablet", "Deleted".
    pub state: String,
    pub created_at: i64,
    /// A Remove, Hide or check waits for it.
    pub removing: bool,
    /// The waiting Remove or Hide can still be undone.
    pub undoable: bool,
    /// The tablet took it out of its cloud library: "Publish again" is offered.
    pub tablet_deleted: bool,
}

/// What the Library page says about its books.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Summary {
    pub books: u64,
    pub from_tablet: u64,
    pub tablet_deleted: u64,
    pub hidden: u64,
}

/// `query` as a `LIKE` pattern matching it anywhere, literally: `%`, `_` and `\` are escaped with
/// `\`. A blank query matches everything.
pub fn like_pattern(query: &str) -> String {
    use crate::store::library::{fold, like_escape};
    format!("%{}%", like_escape(&fold(query.trim())))
}

/// The name without its extension.
pub fn title(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

fn state_words(state: &str, removing: bool, tablet_deleted: bool) -> &'static str {
    if removing {
        return "Removing…";
    }
    if tablet_deleted {
        return "Deleted on the tablet";
    }
    match state {
        "published" => "In library",
        "blocked" => "Not added: record already used on the tablet",
        _ => "Waiting",
    }
}

/// A folder's shown name: its last path segment, or the account's label for the account's root.
pub fn folder_name(lib: &LibrarySettings, labels: &[(String, String)], account: &str, path: &str) -> String {
    match dir_of(lib, account, path) {
        Some(d) => match d.path.rsplit('/').find(|p| !p.is_empty()) {
            Some(last) => last.to_owned(),
            None => labels.iter().find(|(id, _)| id == account).map_or_else(|| account.to_owned(), |(_, l)| l.clone()),
        },
        // No listed folder holds it any more: the folder it was found in.
        None => path.rsplit_once('/').map_or("", |(dir, _)| dir).rsplit('/').next().unwrap_or("").to_owned(),
    }
}

/// The names of the listed folders holding `book_id`, each once.
pub async fn holder_folders(st: &AppState, book_id: &str) -> Result<Vec<String>, Error> {
    let settings = st.settings.current();
    let labels: Vec<(String, String)> = settings.nextcloud.iter().map(|a| (a.id.clone(), a.label.clone())).collect();
    let mut folders: Vec<String> = Vec::new();
    for f in crate::library::removal::listed_holders(st, book_id).await? {
        let name = folder_name(&settings.library, &labels, &f.account, &f.path);
        if !folders.contains(&name) {
            folders.push(name);
        }
    }
    Ok(folders)
}

/// The counts the Library page shows above the upload.
pub async fn summary(st: &AppState) -> Result<Summary, Error> {
    let all = st.store.catalog_count("%").await?;
    let journalled = st.store.library_book_count().await?;
    let n = |v: i64| u64::try_from(v).unwrap_or(0);
    Ok(Summary {
        books: n(all),
        from_tablet: n(all - journalled),
        tablet_deleted: n(st.store.tablet_deleted_count().await?),
        hidden: n(st.store.hidden_count("%").await?),
    })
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
                source: Source::Kept { folder: String::new() },
                state: "Deleted".to_owned(),
                created_at: h.hidden_at,
                removing: false,
                undoable: false,
                tablet_deleted: false,
            })
            .collect();
        return Ok((rows, u64::try_from(total).unwrap_or(0)));
    }
    let settings = st.settings.current();
    let labels: Vec<(String, String)> = settings.nextcloud.iter().map(|a| (a.id.clone(), a.label.clone())).collect();
    let total = st.store.catalog_count(&pattern).await?;
    let mut rows = Vec::new();
    for b in st.store.catalog(&pattern, limit, offset).await? {
        let source = if b.source == SOURCE_TABLET {
            Source::Tablet
        } else {
            let mut folders = holder_folders(st, &b.book_id).await?;
            if !folders.is_empty() {
                Source::Webdav { more: folders.len() - 1, folder: folders.swap_remove(0), uploaded: b.uploaded }
            } else if b.source == SOURCE_UPLOAD {
                Source::Upload
            } else {
                Source::Kept { folder: folder_name(&settings.library, &labels, &b.account, &b.path) }
            }
        };
        rows.push(CatalogRow {
            title: title(&b.name).to_owned(),
            state: state_words(&b.state, b.removing, b.tablet_deleted).to_owned(),
            book_id: b.book_id,
            name: b.name,
            size: b.size,
            source,
            created_at: b.created_at,
            removing: b.removing,
            undoable: b.undoable,
            tablet_deleted: b.tablet_deleted,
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
