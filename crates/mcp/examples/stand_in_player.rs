//! A stand-in for `prestissimo --headless`, for prestissimo-mcp's tests only (`tests/detached_player.rs`): it
//! ignores its arguments, writes its process id to the file named by `PRESTISSIMO_STAND_IN_PID_FILE`, and
//! stays alive for a while, as a player that prestissimo-mcp started does. It serves no pipe and plays
//! nothing. `cargo test` builds it next to the test binaries, under `examples`.

use std::path::PathBuf;
use std::time::Duration;

/// Long enough for any test, short enough that a stand-in a test failed to end goes by itself.
const LIFETIME: Duration = Duration::from_secs(30);

fn main() {
    if let Some(path) = std::env::var_os("PRESTISSIMO_STAND_IN_PID_FILE").map(PathBuf::from) {
        // Written aside and renamed, so the test never reads a half-written id.
        let partial = path.with_extension("partial");
        if std::fs::write(&partial, std::process::id().to_string()).is_ok() {
            let _ = std::fs::rename(&partial, &path);
        }
    }
    std::thread::sleep(LIFETIME);
}
