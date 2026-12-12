//! Library album search: the albums whose title or album artist matches every term of a query,
//! with the folding and prefix rules of song search (`search.rs`).
//!
//! Albums are few next to songs (a 50,000-song library holds a few thousand), so they get no
//! index of their own in the schema: a schema change empties every library and resyncs it.
//! Instead each album's title and artist tokens, folded exactly as the song index folds its
//! columns, are held in memory. They are built on the first album search and again once the
//! library changed: after a sync on this connection, or (seen through `PRAGMA data_version`)
//! after another connection committed one. A search scans them, which for thousands of albums
//! costs a fraction of a millisecond.
//!
//! Ranking follows song search: each term scores the best column it hit (title 0, artist 1),
//! lower totals first (so title matches come above artist-only ones), then shorter titles, then
//! the folded title and artist, then the browse order.
//!
//! The same index answers [`owned`]: which of some albums (Apple Music's, say) the library
//! already holds, by catalogue id or by folded title and artist, whatever a search shows.

use std::cell::{RefCell, RefMut};
use std::cmp::Ordering;
use std::collections::HashSet;

use anyhow::Result;
use rusqlite::Connection;

use crate::fold::{fold, fold_for_index};
use crate::search::MAX_TERMS;
use crate::{row_to_album, Album};

/// The albums of one version of the library, ready to search.
pub(crate) struct AlbumIndex {
    /// `PRAGMA data_version` when it was built: a commit by another connection changes it.
    data_version: i64,
    /// In browse order (album row id).
    albums: Vec<Album>,
    entries: Vec<Entry>,
    /// The albums' catalogue ids, and their folded titles and artists: what [`owned`] looks up.
    ids: HashSet<String>,
    keys: HashSet<(String, String)>,
}

struct Entry {
    /// The tokens of the title, then of the artist, as the song index holds a column
    /// ([`fold_for_index`]): folded words separated by single spaces.
    title: String,
    artist: String,
    /// Tie-breaks: the title's length in characters, then the folded title and artist.
    title_chars: u32,
    sort_title: String,
    sort_artist: String,
}

impl AlbumIndex {
    fn build(conn: &Connection, data_version: i64) -> Result<AlbumIndex> {
        let mut stmt = conn.prepare_cached(
            "SELECT catalog_id, library_id, name, artist, year, track_count, artwork, date_added \
             FROM albums ORDER BY id",
        )?;
        let albums = stmt.query_map([], row_to_album)?.collect::<rusqlite::Result<Vec<Album>>>()?;
        let entries = albums
            .iter()
            .map(|a| {
                let (mut title, mut artist) = (String::new(), String::new());
                fold_for_index(&a.name, &mut title);
                fold_for_index(&a.artist, &mut artist);
                Entry {
                    title,
                    artist,
                    title_chars: u32::try_from(a.name.chars().count()).unwrap_or(u32::MAX),
                    sort_title: fold(&a.name),
                    sort_artist: fold(&a.artist),
                }
            })
            .collect::<Vec<Entry>>();
        let ids = albums.iter().filter_map(|a| a.catalog_id.clone()).collect();
        let keys = entries.iter().map(|e| (e.sort_title.clone(), e.sort_artist.clone())).collect();
        Ok(AlbumIndex { data_version, albums, entries, ids, keys })
    }
}

/// The cached index, built first when there is none or the library changed since it was built.
fn fresh<'c>(conn: &Connection, cache: &'c RefCell<Option<AlbumIndex>>) -> Result<RefMut<'c, Option<AlbumIndex>>> {
    // Read before the albums, so an index is never newer than the version it is tagged with
    // claims (a commit in between only costs one more rebuild).
    let version: i64 = conn.prepare_cached("PRAGMA data_version")?.query_row([], |r| r.get(0))?;
    let mut slot = cache.borrow_mut();
    if slot.as_ref().is_none_or(|index| index.data_version != version) {
        *slot = None;
        *slot = Some(AlbumIndex::build(conn, version)?);
    }
    Ok(slot)
}

/// For each of `albums`, whether the library holds it: an album with the same catalogue id, or
/// with the same title and artist once folded (another copy of it, say one added from a CD).
/// `cache` as for [`search`].
pub(crate) fn owned(conn: &Connection, cache: &RefCell<Option<AlbumIndex>>, albums: &[Album]) -> Result<Vec<bool>> {
    if albums.is_empty() {
        return Ok(Vec::new());
    }
    let slot = fresh(conn, cache)?;
    let Some(index) = slot.as_ref() else { return Ok(vec![false; albums.len()]) };
    Ok(albums
        .iter()
        .map(|a| {
            a.catalog_id.as_deref().is_some_and(|id| index.ids.contains(id))
                || index.keys.contains(&(fold(&a.name), fold(&a.artist)))
        })
        .collect())
}

/// Up to `limit` library albums matching every term of `query` (see the module docs), best
/// first. `cache` holds the index between calls; it is rebuilt when the library changed.
pub(crate) fn search(
    conn: &Connection,
    cache: &RefCell<Option<AlbumIndex>>,
    query: &str,
    limit: usize,
) -> Result<Vec<Album>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let folded = fold(query);
    let mut terms: Vec<&str> = Vec::with_capacity(4);
    for term in folded.split(' ') {
        if !term.is_empty() && !terms.contains(&term) {
            // As song search: more distinct terms than it takes return nothing.
            if terms.len() == MAX_TERMS {
                return Ok(Vec::new());
            }
            terms.push(term);
        }
    }
    if terms.is_empty() {
        return Ok(Vec::new());
    }

    let slot = fresh(conn, cache)?;
    let Some(index) = slot.as_ref() else { return Ok(Vec::new()) };

    // (score, album) for every album that every term hits.
    let mut hits: Vec<(u32, u32)> = Vec::new();
    'albums: for (i, e) in index.entries.iter().enumerate() {
        let mut score = 0u32;
        for term in &terms {
            if has_prefix(&e.title, term) {
                continue;
            }
            if has_prefix(&e.artist, term) {
                score += 1;
                continue;
            }
            continue 'albums;
        }
        hits.push((score, i as u32));
    }
    let entries = &index.entries;
    let rank = |a: &(u32, u32), b: &(u32, u32)| -> Ordering {
        let (x, y) = (&entries[a.1 as usize], &entries[b.1 as usize]);
        a.0.cmp(&b.0)
            .then(x.title_chars.cmp(&y.title_chars))
            .then_with(|| x.sort_title.cmp(&y.sort_title))
            .then_with(|| x.sort_artist.cmp(&y.sort_artist))
            .then(a.1.cmp(&b.1))
    };
    if hits.len() > limit {
        hits.select_nth_unstable_by(limit - 1, rank);
        hits.truncate(limit);
    }
    hits.sort_unstable_by(rank);
    Ok(hits.into_iter().map(|(_, i)| index.albums[i as usize].clone()).collect())
}

/// Whether a token of `tokens` (folded, single spaces between tokens) starts with `term`: the
/// prefix rule of an FTS5 `"term"*` query.
fn has_prefix(tokens: &str, term: &str) -> bool {
    tokens.split(' ').any(|token| token.starts_with(term))
}

#[cfg(test)]
mod tests {
    use super::has_prefix;

    #[test]
    fn a_term_matches_the_start_of_any_token() {
        assert!(has_prefix("abbey road", "ro"));
        assert!(has_prefix("abbey road", "abbey"));
        assert!(!has_prefix("abbey road", "oad"));
        assert!(!has_prefix("abbey road", "roads"));
        assert!(!has_prefix("", "a"));
    }
}
