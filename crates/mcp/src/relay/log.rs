//! prestissimo-relay's log, `%LOCALAPPDATA%\prestissimo\relay.log`: one line per event (linked, dropped and
//! why, retrying when), never a message body, a tool argument or a secret. When it passes
//! [`MAX_BYTES`] it becomes `relay.log.1` (replacing the older one) and a new log starts, so the
//! two never take more than twice that.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// The most one log file holds before it is rotated.
pub const MAX_BYTES: u64 = 256 * 1024;

pub struct Log {
    path: Option<PathBuf>,
    max_bytes: u64,
    lock: Mutex<()>,
}

impl Log {
    /// A log at `path` (its folder is created on the first line).
    pub fn new(path: PathBuf) -> Log {
        Log::with_limit(path, MAX_BYTES)
    }

    pub fn with_limit(path: PathBuf, max_bytes: u64) -> Log {
        Log { path: Some(path), max_bytes, lock: Mutex::new(()) }
    }

    /// A log that writes nothing.
    pub fn off() -> Log {
        Log { path: None, max_bytes: MAX_BYTES, lock: Mutex::new(()) }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Writes one line, stamped with the UTC time. Failing to log never stops the relay.
    pub fn line(&self, event: &str) {
        let Some(path) = &self.path else { return };
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        // One event, one line, whatever it holds.
        let event: String = event.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        let text = format!("{} {event}\r\n", utc_now());
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        if fs::metadata(path).is_ok_and(|m| m.len() + text.len() as u64 > self.max_bytes) {
            let older = rotated(path);
            let _ = fs::remove_file(&older);
            let _ = fs::rename(path, &older);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = f.write_all(text.as_bytes());
        }
    }
}

/// `relay.log.1` next to `relay.log`.
pub fn rotated(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".1");
    path.with_file_name(name)
}

/// `%LOCALAPPDATA%\prestissimo\relay.log`.
pub fn default_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()).map(|l| PathBuf::from(l).join("prestissimo").join("relay.log"))
}

/// "2026-12-12 01:02:03Z".
pub fn utc_now() -> String {
    utc_stamp(SystemTime::now())
}

pub fn utc_stamp(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil from days (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("prestissimo-relay-log-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn stamps_are_utc() {
        assert_eq!(utc_stamp(UNIX_EPOCH + Duration::from_secs(1_797_033_600 + 3_723)), "2026-12-12 01:02:03Z");
        assert_eq!(utc_stamp(UNIX_EPOCH), "1970-01-01 00:00:00Z");
    }

    #[test]
    fn lines_are_one_line_each_and_the_log_rotates_within_its_limit() {
        let _budget = crate::budget_lock();
        let dir = temp_dir("rotate");
        let path = dir.join("relay.log");
        let log = Log::with_limit(path.clone(), 4096);
        log.line("linked to x.workers.dev");
        log.line("two\nlines");
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.contains("two lines"));

        // Largest plausible run: a week of reconnects every minute, about 10,000 lines. Each
        // line opens, appends and closes the file (so a deleted or rotated log never sticks),
        // which Windows Defender scans; what matters is that no line stalls the link.
        let t = Instant::now();
        let mut each: Vec<Duration> = (0..10_000)
            .map(|i| {
                let t = Instant::now();
                log.line(&format!("link dropped: connection reset ({i}); retrying in 60.0 s"));
                t.elapsed()
            })
            .collect();
        let took = t.elapsed();
        each.sort();
        let p99 = each[each.len() * 99 / 100];
        eprintln!("10,000 log lines: {took:?}, p99 {p99:?} per line");
        assert!(p99 < Duration::from_millis(50), "a log line p99 {p99:?}");
        assert!(took < Duration::from_secs(60), "10,000 log lines took {took:?}");
        let size = fs::metadata(&path).unwrap().len();
        let older = fs::metadata(rotated(&path)).unwrap().len();
        assert!(size <= 4096 && older <= 4096, "{size} and {older}");
        assert!(fs::read_to_string(&path).unwrap().contains("(9999)"), "the newest line is in the current log");
        let names = fs::read_dir(&dir).unwrap().count();
        assert_eq!(names, 2, "only relay.log and relay.log.1");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_off_log_writes_nothing() {
        let log = Log::off();
        log.line("nothing");
        assert!(log.path().is_none());
    }
}
