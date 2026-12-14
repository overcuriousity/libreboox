//! The overview's Notes line: the notebooks libreboox holds and each tablet's own count, a cue
//! that the notes are there. It has no page: libreboox shows no notes.

use crate::app::AppState;
use crate::error::Error;
use crate::notes::{self, Read};

/// `1 notebook`, `6 notebooks`.
fn notebooks(n: i64) -> String {
    if n == 1 { "1 notebook".into() } else { format!("{n} notebooks") }
}

/// `HH:MM UTC` on the day of `now`, else with the date.
fn as_of(at: i64, now: i64) -> String {
    if at.div_euclid(86_400) == now.div_euclid(86_400) { format!("{} UTC", super::hh_mm(at)) } else { super::utc(at) }
}

/// The line, and whether it is a problem: Sync Gateway cannot be read, or a tablet has counted
/// more notebooks than libreboox holds for over [`notes::BEHIND_SECS`].
pub(super) async fn line(st: &AppState) -> Result<(String, bool), Error> {
    let (held, _) = notes::held(&st.store).await?;
    let bytes = notes::stored_bytes(&st.store).await?;
    let now = st.store.now();
    let mut server = format!("{} on libreboox", notebooks(held));
    if bytes > 0 {
        server.push_str(&format!(" ({})", crate::web::status::size(bytes)));
    }
    let mut parts = Vec::new();
    let mut warning = false;
    if let Some(Read::Failed(why)) = st.notes.last() {
        warning = true;
        parts.push(why);
        server.push_str(" at the last count");
    }
    parts.push(server);
    let mut behind = false;
    for t in notes::tablets(&st.store).await? {
        let name = if t.model.is_empty() { "Unnamed device" } else { t.model.as_str() };
        let count = t.notebooks.map_or_else(|| "notebooks unknown".to_owned(), notebooks);
        parts.push(format!("tablet \"{name}\": {count} (as of {})", as_of(t.at, now)));
        behind |= t.notebooks.is_some_and(|n| n > held)
            && t.ahead_since.is_some_and(|since| now - since >= notes::BEHIND_SECS);
    }
    if behind {
        warning = true;
        parts.push("not all notes have synced yet".into());
    }
    Ok((parts.join(" · "), warning))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_notebook_is_singular() {
        assert_eq!(notebooks(1), "1 notebook");
        assert_eq!(notebooks(0), "0 notebooks");
        assert_eq!(notebooks(6), "6 notebooks");
    }

    #[test]
    fn a_count_from_another_day_shows_its_date() {
        let now = 1_800_000_000;
        assert!(as_of(now - 60, now).ends_with(" UTC") && !as_of(now - 60, now).contains('-'));
        assert!(as_of(now - 3 * 86_400, now).contains('-'));
    }
}
