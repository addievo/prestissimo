//! What survives between runs (volume, the last view, whether Autoplay is on and whether the
//! sidebar shows) in `%APPDATA%\prestissimo\state.json`, and where prestissimo keeps its files.

use crate::app::View;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Saved {
    /// 0.0..=1.0
    pub volume: f64,
    pub view: View,
    /// Autoplay: when the queue runs out, music like its last song follows (on unless turned off).
    pub autoplay: bool,
    /// The sidebar shows on a wide enough terminal (on unless turned off with `b`).
    pub sidebar: bool,
}

impl Default for Saved {
    fn default() -> Self {
        Saved { volume: 0.5, view: View::Search, autoplay: true, sidebar: true }
    }
}

fn dir_from(var: &str) -> PathBuf {
    std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("prestissimo")
}

/// `%APPDATA%\prestissimo`: roaming settings.
pub fn config_dir() -> PathBuf {
    dir_from("APPDATA")
}

/// `%LOCALAPPDATA%\prestissimo`: logs and caches.
pub fn local_dir() -> PathBuf {
    dir_from("LOCALAPPDATA")
}

pub fn state_path() -> PathBuf {
    config_dir().join("state.json")
}

/// The saved state, or defaults when the file is missing or unreadable. A field the file does not
/// have (one written before it existed) keeps its default.
pub fn load(path: &Path) -> Saved {
    let mut saved = Saved::default();
    let Ok(text) = std::fs::read_to_string(path) else { return saved };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else { return saved };
    if let Some(v) = json.get("volume").and_then(|v| v.as_f64()).filter(|v| v.is_finite()) {
        saved.volume = v.clamp(0.0, 1.0);
    }
    if let Some(view) = json.get("view").and_then(|v| v.as_str()).and_then(View::from_name) {
        saved.view = view;
    }
    if let Some(on) = json.get("autoplay").and_then(|v| v.as_bool()) {
        saved.autoplay = on;
    }
    if let Some(on) = json.get("sidebar").and_then(|v| v.as_bool()) {
        saved.sidebar = on;
    }
    saved
}

/// Writes atomically (temp file, then rename) so a crash never leaves a torn file.
pub fn save(path: &Path, saved: &Saved) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let json = serde_json::json!({ "volume": saved.volume, "view": saved.view.name(), "autoplay": saved.autoplay, "sidebar": saved.sidebar });
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&json)?).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn round_trips_and_clamps_and_survives_garbage() {
        let dir = std::env::temp_dir().join(format!("prestissimo-state-test-{}", std::process::id()));
        let path = dir.join("state.json");
        assert_eq!(load(&path), Saved::default(), "missing file gives defaults");
        let s = Saved { volume: 0.35, view: View::Albums, autoplay: true, sidebar: true };
        let t = Instant::now();
        save(&path, &s).unwrap();
        assert_eq!(load(&path), s);
        assert!(t.elapsed() < Duration::from_millis(250), "save + load took {:?}", t.elapsed());
        std::fs::write(&path, r#"{"volume": 7.5, "view": "nonsense"}"#).unwrap();
        assert_eq!(load(&path), Saved { volume: 1.0, view: View::Search, autoplay: true, sidebar: true });
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load(&path), Saved::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn autoplay_round_trips_and_an_older_file_without_it_keeps_it_on() {
        let dir = std::env::temp_dir().join(format!("prestissimo-state-autoplay-test-{}", std::process::id()));
        let path = dir.join("state.json");
        let off = Saved { volume: 0.2, view: View::Queue, autoplay: false, sidebar: true };
        save(&path, &off).unwrap();
        assert_eq!(load(&path), off, "off survives a restart");
        let on = Saved { autoplay: true, ..off };
        save(&path, &on).unwrap();
        assert_eq!(load(&path), on);
        // A state file from before Autoplay existed: everything else reads as before, Autoplay is on.
        std::fs::write(&path, r#"{"volume": 0.8, "view": "albums"}"#).unwrap();
        assert_eq!(load(&path), Saved { volume: 0.8, view: View::Albums, autoplay: true, sidebar: true });
        // Not a boolean: the default.
        std::fs::write(&path, r#"{"volume": 0.8, "view": "albums", "autoplay": "no"}"#).unwrap();
        assert!(load(&path).autoplay);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_sidebar_choice_round_trips_and_an_older_file_without_it_shows_it() {
        let dir = std::env::temp_dir().join(format!("prestissimo-state-sidebar-test-{}", std::process::id()));
        let path = dir.join("state.json");
        let off = Saved { volume: 0.4, view: View::Home, autoplay: true, sidebar: false };
        save(&path, &off).unwrap();
        assert_eq!(load(&path), off, "off survives a restart, and so does Home");
        let on = Saved { sidebar: true, ..off };
        save(&path, &on).unwrap();
        assert_eq!(load(&path), on);
        // A state file from before the sidebar existed: everything else reads as before, it shows.
        std::fs::write(&path, r#"{"volume": 0.8, "view": "songs", "autoplay": false}"#).unwrap();
        assert_eq!(load(&path), Saved { volume: 0.8, view: View::Songs, autoplay: false, sidebar: true });
        // Not a boolean: the default.
        std::fs::write(&path, r#"{"sidebar": 0}"#).unwrap();
        assert!(load(&path).sidebar);
        // Every view's name reads back as that view.
        for v in View::EVERY {
            assert_eq!(View::from_name(v.name()), Some(v));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
