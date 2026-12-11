//! Library search over the `songs_fts` index.
//!
//! Song ids are assigned in tie-break order (shorter names first, then by name), and FTS5 walks
//! rowids in ascending order, so a query restricted to one ranking tier comes back already
//! sorted and stops after LIMIT rows. That gives two plans:
//!
//! - One term: three tier queries (name hit; artist hit and no name hit; album hit only), each
//!   asked only for the rows still missing. Common prefixes fill the first tier after reading a
//!   page of the index.
//! - Several terms: first the "every term in the name" tier (score 0), which usually fills the
//!   page on its own and is then the whole answer. Otherwise it holds every score-0 row, and the
//!   rest of the page comes from one walk over all matches in rowid order, scored by `amrank`
//!   (the sum of each term's best column, see `rank.rs`), skipping the score-0 rows. The walk
//!   keeps, per score, the first rows it meets (they are the best of that score), and stops as
//!   soon as it has enough score-1 rows to fill the page: nothing later can rank above them.
//!   Only queries whose other matches are mostly score 2 or worse walk to the end. The songs of
//!   the walk's page are then read in one statement.

use std::fmt::Write as _;

use anyhow::Result;
use rusqlite::{params, Connection};

use crate::fold::fold;
use crate::{row_to_song, to_i64, Song};

/// A query with more distinct terms than this returns nothing. Ignoring the extra terms instead
/// would return songs that miss one, and every term adds a phrase to each index walk.
pub const MAX_TERMS: usize = 32;

const TIER_SQL: &str = concat!(
    "SELECT ",
    song_columns_s!(),
    " FROM (SELECT rowid AS rid FROM songs_fts WHERE songs_fts MATCH ?1 ORDER BY rowid LIMIT ?2) AS f \
     CROSS JOIN songs AS s ON s.id = f.rid ORDER BY f.rid"
);

const SCORED_SQL: &str =
    "SELECT rowid, amrank(songs_fts) FROM songs_fts WHERE songs_fts MATCH ?1 ORDER BY rowid";

/// Songs by a JSON list of ids, in id order, with the id after the song columns.
const SONGS_BY_ID_SQL: &str = concat!(
    "SELECT ",
    song_columns!(),
    ", id FROM songs WHERE id IN (SELECT value FROM json_each(?1)) ORDER BY id"
);

pub fn search(conn: &Connection, query: &str, limit: usize) -> Result<Vec<Song>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let folded = fold(query);
    let mut terms: Vec<&str> = Vec::with_capacity(4);
    for term in folded.split(' ') {
        if !term.is_empty() && !terms.contains(&term) {
            if terms.len() == MAX_TERMS {
                return Ok(Vec::new());
            }
            terms.push(term);
        }
    }
    if terms.is_empty() {
        return Ok(Vec::new());
    }

    // Folded terms hold only letters and digits, so quoting them is always safe.
    let mut expr = String::with_capacity(32 * terms.len());
    let mut out = Vec::with_capacity(limit.min(512));
    if let [term] = terms[..] {
        for tier in 0..3 {
            expr.clear();
            let _ = match tier {
                0 => write!(expr, "{{name}} : \"{term}\"*"),
                1 => write!(expr, "{{artist}} : \"{term}\"* NOT {{name}} : \"{term}\"*"),
                _ => write!(expr, "{{album}} : \"{term}\"* NOT {{name artist}} : \"{term}\"*"),
            };
            tier_rows(conn, &expr, limit - out.len(), &mut out)?;
            if out.len() >= limit {
                break;
            }
        }
        return Ok(out);
    }

    for (i, term) in terms.iter().enumerate() {
        if i > 0 {
            expr.push_str(" AND ");
        }
        let _ = write!(expr, "{{name}} : \"{term}\"*");
    }
    tier_rows(conn, &expr, limit, &mut out)?;
    if out.len() >= limit {
        return Ok(out);
    }

    expr.clear();
    for (i, term) in terms.iter().enumerate() {
        if i > 0 {
            expr.push_str(" AND ");
        }
        let _ = write!(expr, "\"{term}\"*");
    }
    let ids = ranked_rest(conn, &expr, terms.len(), limit - out.len())?;
    push_in_order(conn, &ids, &mut out)?;
    Ok(out)
}

/// Appends up to `limit` songs of one tier, in rowid order.
fn tier_rows(conn: &Connection, expr: &str, limit: usize, out: &mut Vec<Song>) -> Result<()> {
    let mut stmt = conn.prepare_cached(TIER_SQL)?;
    for row in stmt.query_map(params![expr, to_i64(limit)], row_to_song)? {
        out.push(row?);
    }
    Ok(())
}

/// Appends the songs with these ids, in this order. One statement for all of them: a statement
/// per id costs several times more per row (each run reopens its cursor).
fn push_in_order(conn: &Connection, ids: &[i64], out: &mut Vec<Song>) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let mut list = String::with_capacity(ids.len() * 7 + 2);
    list.push('[');
    for (i, id) in ids.iter().enumerate() {
        if i > 0 {
            list.push(',');
        }
        let _ = write!(list, "{id}");
    }
    list.push(']');
    let mut fetched: Vec<(i64, Option<Song>)> = Vec::with_capacity(ids.len());
    let mut stmt = conn.prepare_cached(SONGS_BY_ID_SQL)?;
    let mut rows = stmt.query([&list])?;
    while let Some(row) = rows.next()? {
        fetched.push((row.get(14)?, Some(row_to_song(row)?)));
    }
    // `fetched` is in id order (ORDER BY id), so each id is a binary search away.
    for id in ids {
        if let Ok(i) = fetched.binary_search_by_key(id, |&(k, _)| k) {
            if let Some(song) = fetched[i].1.take() {
                out.push(song);
            }
        }
    }
    Ok(())
}

/// The ids of the best `need` matches of `expr` that score above 0, best first. The score-0
/// matches (the name tier) are already listed and are skipped here.
fn ranked_rest(conn: &Connection, expr: &str, terms: usize, need: usize) -> Result<Vec<i64>> {
    // Scores run from 0 to 2 per term (3 if a term matched no column, which AND rules out).
    let mut by_score: Vec<Vec<i64>> = vec![Vec::new(); 3 * terms + 1];
    let mut stmt = conn.prepare_cached(SCORED_SQL)?;
    let mut rows = stmt.query([expr])?;
    while let Some(row) = rows.next()? {
        let score = usize::try_from(row.get::<_, i64>(1)?).unwrap_or(0).min(3 * terms);
        if score == 0 {
            continue;
        }
        // Rows come in rowid order, so within one score the first `need` are the best.
        let bucket = &mut by_score[score];
        if bucket.len() < need {
            bucket.push(row.get(0)?);
        }
        // Score 1 is the best a row skipped above 0 can have, and every later row has a higher
        // rowid: none can rank above these `need`, so the page is settled.
        if by_score[1].len() >= need {
            break;
        }
    }
    let mut ids = Vec::with_capacity(need);
    for bucket in &by_score[1..] {
        let take = (need - ids.len()).min(bucket.len());
        ids.extend_from_slice(&bucket[..take]);
        if ids.len() == need {
            break;
        }
    }
    Ok(ids)
}
