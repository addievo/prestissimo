// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Stand-in for snowlark's out-of-process PlayReady service: only the tracing switch the
//! vendored protected source asks about. Set `PRESTISSIMO_MEDIA_TRACE=1` to trace.

pub(crate) fn tracing() -> bool {
    std::env::var_os("PRESTISSIMO_MEDIA_TRACE").is_some()
}
