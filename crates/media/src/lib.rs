// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Media plumbing for the player: fragmented MP4 parsing ([`fmp4`], [`cenc`]) and, on Windows,
//! PlayReady plus a protected Media Foundation source ([`win`]).
//!
//! `cenc.rs`, `fmp4.rs`, `win/playready.rs` and `win/protected_source.rs` are vendored unmodified
//! from snowlark (MPL-2.0); see NOTICE.md.

pub mod cenc;
pub mod fmp4;
#[cfg(windows)]
pub mod win;
