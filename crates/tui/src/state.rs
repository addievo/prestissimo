//! What survives between runs (volume and the last view) in `%APPDATA%\prestissimo\state.json`, and
//! where prestissimo keeps its files.

use crate::app::View;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Saved {
    /// 0.0..=1.0
    pub volume: f64,
    pub view: View,
}

impl Default for Saved {
    fn default() -> Self {
        Saved { volume: 0.5, view: View::Search }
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

/// The saved state, or defaults when the file is missing or unreadable.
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
    saved
}

/// Writes atomically (temp file, then rename) so a crash never leaves a torn file.
pub fn save(path: &Path, saved: &Saved) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let json = serde_json::json!({ "volume": saved.volume, "view": saved.view.name() });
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
        let s = Saved { volume: 0.35, view: View::Albums };
        let t = Instant::now();
        save(&path, &s).unwrap();
        assert_eq!(load(&path), s);
        assert!(t.elapsed() < Duration::from_millis(250), "save + load took {:?}", t.elapsed());
        std::fs::write(&path, r#"{"volume": 7.5, "view": "nonsense"}"#).unwrap();
        assert_eq!(load(&path), Saved { volume: 1.0, view: View::Search });
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load(&path), Saved::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
