//! Library artist and playlist search by name: the artists and playlists whose name matches every
//! term of a query, with the folding and prefix rules of song search (`search.rs`): case and
//! diacritics do not matter ("beyonce" finds the accented name), every term is the start of a word
//! of the name ("ros" finds "Sigur Rós"), and punctuation-split words also match glued ("acdc").
//!
//! The library's artists are the names its songs and albums go under: a song's album artist when
//! it has one (a compilation's songs go under "Various Artists"), else its artist, and every
//! album's artist; names that fold the same are one artist, spelt as most of its songs spell it.
//!
//! Like album search, this holds the folded names in memory (artists and playlists are few next
//! to songs), built on the first search and again once the library changed: after a sync on this
//! connection, or (seen through `PRAGMA data_version`) after another connection committed one.
//!
//! Ranking: an exact name first, then shorter names, then the folded name.

use std::cell::{RefCell, RefMut};
use std::cmp::Ordering;
use std::collections::HashMap;

use anyhow::Result;
use rusqlite::Connection;

use crate::fold::{fold, fold_for_index};
use crate::search::MAX_TERMS;
use crate::{Artist, Playlist};

/// The names of one version of the library, ready to search.
pub(crate) struct NameIndex {
    data_version: i64,
    artists: Vec<(Artist, Entry)>,
    playlists: Vec<(Playlist, Entry)>,
}

struct Entry {
    /// The name's tokens as the song index holds a column ([`fold_for_index`]).
    tokens: String,
    /// The folded name (the exact-match test and the last tie-break).
    folded: String,
    chars: u32,
}

impl Entry {
    fn new(name: &str) -> Entry {
        let mut tokens = String::new();
        fold_for_index(name, &mut tokens);
        Entry { tokens, folded: fold(name), chars: u32::try_from(name.chars().count()).unwrap_or(u32::MAX) }
    }
}

impl NameIndex {
    fn build(conn: &Connection, data_version: i64) -> Result<NameIndex> {
        // Every name with how many songs (and albums) go under it.
        let mut stmt = conn.prepare_cached(
            "SELECT name, count(*) FROM ( \
               SELECT coalesce(nullif(trim(album_artist), ''), artist) AS name FROM songs \
               UNION ALL SELECT artist FROM albums) \
             WHERE trim(name) <> '' GROUP BY name",
        )?;
        let names = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<Vec<(String, i64)>>>()?;
        // One artist per folded name, spelt the most common way (the first such spelling in
        // name order on a tie).
        let mut by_folded: HashMap<String, (String, i64)> = HashMap::with_capacity(names.len());
        for (name, n) in names {
            let key = fold(&name);
            if key.is_empty() {
                continue;
            }
            match by_folded.get_mut(&key) {
                Some(best) if n > best.1 => *best = (name, n),
                Some(_) => {}
                None => {
                    by_folded.insert(key, (name, n));
                }
            }
        }
        let mut artists: Vec<(Artist, Entry)> = by_folded
            .into_values()
            .map(|(name, _)| {
                let e = Entry::new(&name);
                (Artist { name, ..Artist::default() }, e)
            })
            .collect();
        artists.sort_by(|a, b| a.1.folded.cmp(&b.1.folded));

        let mut stmt = conn.prepare_cached(
            "SELECT library_id, catalog_id, name, description, curator, artwork, track_count, \
             last_modified, can_edit FROM playlists ORDER BY id",
        )?;
        let playlists = stmt
            .query_map([], |r| {
                Ok(Playlist {
                    library_id: r.get(0)?,
                    catalog_id: r.get(1)?,
                    name: r.get(2)?,
                    description: r.get(3)?,
                    curator: r.get(4)?,
                    artwork: r.get(5)?,
                    track_count: r.get(6)?,
                    last_modified: r.get(7)?,
                    can_edit: r.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<Playlist>>>()?
            .into_iter()
            .map(|p| {
                let e = Entry::new(&p.name);
                (p, e)
            })
            .collect();
        Ok(NameIndex { data_version, artists, playlists })
    }
}

/// The cached index, built first when there is none or the library changed since it was built.
fn fresh<'c>(conn: &Connection, cache: &'c RefCell<Option<NameIndex>>) -> Result<RefMut<'c, Option<NameIndex>>> {
    let version: i64 = conn.prepare_cached("PRAGMA data_version")?.query_row([], |r| r.get(0))?;
    let mut slot = cache.borrow_mut();
    if slot.as_ref().is_none_or(|index| index.data_version != version) {
        *slot = None;
        *slot = Some(NameIndex::build(conn, version)?);
    }
    Ok(slot)
}

/// The distinct folded terms of a query; None when it has none, or more than song search takes.
fn terms(folded: &str) -> Option<Vec<&str>> {
    let mut terms: Vec<&str> = Vec::with_capacity(4);
    for term in folded.split(' ') {
        if !term.is_empty() && !terms.contains(&term) {
            if terms.len() == MAX_TERMS {
                return None;
            }
            terms.push(term);
        }
    }
    (!terms.is_empty()).then_some(terms)
}

/// Whether a token of `tokens` (folded, single spaces between tokens) starts with `term`.
fn has_prefix(tokens: &str, term: &str) -> bool {
    tokens.split(' ').any(|token| token.starts_with(term))
}

/// Up to `limit` entries of `list` whose name every term hits, best first (see the module docs).
fn best<T: Clone>(list: &[(T, Entry)], query: &str, limit: usize) -> Vec<T> {
    let folded = fold(query);
    let Some(terms) = terms(&folded) else { return Vec::new() };
    let mut hits: Vec<u32> = list
        .iter()
        .enumerate()
        .filter(|(_, (_, e))| terms.iter().all(|t| has_prefix(&e.tokens, t)))
        .map(|(i, _)| i as u32)
        .collect();
    let rank = |a: &u32, b: &u32| -> Ordering {
        let (x, y) = (&list[*a as usize].1, &list[*b as usize].1);
        (x.folded != folded).cmp(&(y.folded != folded)).then(x.chars.cmp(&y.chars)).then_with(|| x.folded.cmp(&y.folded)).then(a.cmp(b))
    };
    if hits.len() > limit {
        hits.select_nth_unstable_by(limit - 1, rank);
        hits.truncate(limit);
    }
    hits.sort_unstable_by(rank);
    hits.into_iter().map(|i| list[i as usize].0.clone()).collect()
}

/// Up to `limit` library artists matching every term of `query` (see the module docs).
pub(crate) fn artists(conn: &Connection, cache: &RefCell<Option<NameIndex>>, query: &str, limit: usize) -> Result<Vec<Artist>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let slot = fresh(conn, cache)?;
    Ok(slot.as_ref().map(|index| best(&index.artists, query, limit)).unwrap_or_default())
}

/// Up to `limit` library playlists matching every term of `query` (see the module docs).
pub(crate) fn playlists(conn: &Connection, cache: &RefCell<Option<NameIndex>>, query: &str, limit: usize) -> Result<Vec<Playlist>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let slot = fresh(conn, cache)?;
    Ok(slot.as_ref().map(|index| best(&index.playlists, query, limit)).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(names: &[&str]) -> Vec<(String, Entry)> {
        names.iter().map(|n| (n.to_string(), Entry::new(n))).collect()
    }

    #[test]
    fn every_term_must_start_a_word_of_the_name_case_and_accents_aside() {
        let list = entries(&["Beyonc\u{e9}", "Sigur R\u{f3}s", "AC/DC", "The Beatles", "Beat Happening", "Motörhead"]);
        assert_eq!(best(&list, "BEYONCE", 10), ["Beyonc\u{e9}"]);
        assert_eq!(best(&list, "ros", 10), ["Sigur R\u{f3}s"]);
        assert_eq!(best(&list, "acdc", 10), ["AC/DC"]);
        assert_eq!(best(&list, "ac dc", 10), ["AC/DC"]);
        assert_eq!(best(&list, "beat", 10), ["The Beatles", "Beat Happening"], "shorter names first");
        assert_eq!(best(&list, "the beatles", 10), ["The Beatles"]);
        assert_eq!(best(&list, "motorhead", 10), ["Motörhead"]);
        assert!(best(&list, "eatles", 10).is_empty(), "a term starts a word");
        assert!(best(&list, "  ", 10).is_empty());
        assert_eq!(best(&list, "beat", 1), ["The Beatles"]);
    }

    #[test]
    fn an_exact_name_comes_first() {
        let list = entries(&["Halo Benders", "Halo", "Halogen"]);
        assert_eq!(best(&list, "halo", 10), ["Halo", "Halogen", "Halo Benders"]);
        let list = entries(&["Air Supply", "Air"]);
        assert_eq!(best(&list, "air", 10), ["Air", "Air Supply"]);
    }

    #[test]
    fn too_many_terms_find_nothing() {
        let list = entries(&["A"]);
        let q: String = (0..=MAX_TERMS).map(|i| format!("t{i} ")).collect();
        assert!(best(&list, &q, 10).is_empty());
    }
}
