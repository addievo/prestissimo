//! The `amrank(songs_fts)` FTS5 auxiliary function: for each phrase (one per search term) it
//! takes the best column the term matched in (name 0, artist 1, album 2) and sums them, so a
//! row whose terms all hit the name scores 0 and ranks first. It reads only the per-row column
//! lists FTS5 already decoded for the match (detail=column), never the row content, which keeps
//! ranking a large candidate set cheap.
//!
//! rusqlite has no safe wrapper for FTS5 extension functions, so this is the one place that
//! talks to the raw SQLite API.

use std::ffi::{c_int, c_void};
use std::ptr;

use anyhow::{bail, Result};
use rusqlite::{ffi, Connection};

/// Registers `amrank` on this connection. Must run before any statement that uses it is
/// prepared.
pub fn register(conn: &Connection) -> Result<()> {
    // SAFETY: the handle stays valid for the life of `conn`, which outlives this call; the
    // statement is finalized before returning; `api` is only dereferenced when SQLite filled it
    // in, and fts5_api objects live as long as the connection.
    unsafe {
        let db = conn.handle();
        let mut stmt: *mut ffi::sqlite3_stmt = ptr::null_mut();
        let rc = ffi::sqlite3_prepare_v2(
            db,
            c"SELECT fts5(?1)".as_ptr(),
            -1,
            &mut stmt,
            ptr::null_mut(),
        );
        if rc != ffi::SQLITE_OK || stmt.is_null() {
            ffi::sqlite3_finalize(stmt);
            // Preparing is the first statement to read the schema, so a malformed database
            // surfaces here: keep SQLite's code so `Library::open` can recognise it.
            let err = rusqlite::Error::SqliteFailure(ffi::Error::new(rc), None);
            return Err(anyhow::Error::new(err)
                .context("preparing the FTS5 API probe (no FTS5 in this SQLite?)"));
        }
        let mut api: *mut ffi::fts5_api = ptr::null_mut();
        let rc = ffi::sqlite3_bind_pointer(
            stmt,
            1,
            (&mut api as *mut *mut ffi::fts5_api).cast::<c_void>(),
            c"fts5_api_ptr".as_ptr(),
            None,
        );
        if rc == ffi::SQLITE_OK {
            ffi::sqlite3_step(stmt);
        }
        ffi::sqlite3_finalize(stmt);
        if api.is_null() || (*api).iVersion < 2 {
            bail!("could not reach the FTS5 extension API");
        }
        let Some(create) = (*api).xCreateFunction else {
            bail!("the FTS5 extension API has no xCreateFunction");
        };
        let rc = create(api, c"amrank".as_ptr(), ptr::null_mut(), Some(amrank), None);
        if rc != ffi::SQLITE_OK {
            bail!("registering the FTS5 rank function failed ({rc})");
        }
    }
    Ok(())
}

/// Column count of the FTS table; a term that matched no column (impossible for the AND queries
/// this is used with) scores as if it matched past the last one.
const NO_MATCH: c_int = 3;

unsafe extern "C" fn amrank(
    api: *const ffi::Fts5ExtensionApi,
    fts: *mut ffi::Fts5Context,
    ctx: *mut ffi::sqlite3_context,
    _n_args: c_int,
    _args: *mut *mut ffi::sqlite3_value,
) {
    // SAFETY: SQLite passes a valid API table and context for the duration of the call.
    unsafe {
        let api = &*api;
        let (Some(phrase_count), Some(first_column), Some(next_column)) =
            (api.xPhraseCount, api.xPhraseFirstColumn, api.xPhraseNextColumn)
        else {
            ffi::sqlite3_result_error_code(ctx, ffi::SQLITE_MISUSE);
            return;
        };
        let phrases = phrase_count(fts);
        let mut score: c_int = 0;
        for phrase in 0..phrases {
            let mut iter = ffi::Fts5PhraseIter { a: ptr::null(), b: ptr::null() };
            let mut col: c_int = -1;
            let rc = first_column(fts, phrase, &mut iter, &mut col);
            if rc != ffi::SQLITE_OK {
                ffi::sqlite3_result_error_code(ctx, rc);
                return;
            }
            let mut best = NO_MATCH;
            while col >= 0 {
                if col < best {
                    best = col;
                    if best == 0 {
                        break;
                    }
                }
                next_column(fts, &mut iter, &mut col);
            }
            score += best;
        }
        ffi::sqlite3_result_int(ctx, score);
    }
}
