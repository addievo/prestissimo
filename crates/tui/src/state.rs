//! What survives between runs (volume, the last view, whether Autoplay is on and whether the
//! sidebar shows, and the choices made in Settings) in `%APPDATA%\prestissimo\state.json`, and
//! where prestissimo keeps its files.

use crate::app::View;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Saved {
    /// 0.0..=1.0
    pub volume: f64,
    pub view: View,
    /// Autoplay: when the queue runs out, music like its last song follows (on unless turned off).
    pub autoplay: bool,
    /// The sidebar shows on a wide enough terminal (on unless turned off with `b`).
    pub sidebar: bool,
    /// The lyrics pane is open when the player starts (Settings; off unless turned on).
    pub lyrics: bool,
    /// Explicit songs are left out of search results, pages, Autoplay and stations (Settings).
    pub hide_explicit: bool,
    /// The engine warms Windows' protected playback path as the player starts (Settings; on
    /// unless turned off).
    pub warm_up: bool,
    /// How often the library syncs again while the player runs (Settings; off by default).
    pub auto_sync: AutoSync,
    /// The screen the player starts on (Settings; Home by default, as the web app starts).
    pub open_on: OpenOn,
}

impl Default for Saved {
    fn default() -> Self {
        Saved {
            volume: 0.5,
            view: View::Search,
            autoplay: true,
            sidebar: true,
            lyrics: false,
            hide_explicit: false,
            warm_up: true,
            auto_sync: AutoSync::Off,
            open_on: OpenOn::Home,
        }
    }
}

impl Saved {
    /// The view the player starts on: the one Settings' "Open on" names, or the last one.
    pub fn start_view(&self) -> View {
        match self.open_on {
            OpenOn::Home => View::Home,
            OpenOn::Search => View::Search,
            OpenOn::Songs => View::Songs,
            OpenOn::Last => self.view,
        }
    }
}

/// How often the library syncs again while the player runs (Settings' "Auto sync every").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AutoSync {
    #[default]
    Off,
    Hour,
    SixHours,
    Day,
}

impl AutoSync {
    /// In the order Left and Right cycle through them.
    pub const ALL: [AutoSync; 4] = [AutoSync::Off, AutoSync::Hour, AutoSync::SixHours, AutoSync::Day];

    /// The persisted name.
    pub fn name(self) -> &'static str {
        match self {
            AutoSync::Off => "off",
            AutoSync::Hour => "1h",
            AutoSync::SixHours => "6h",
            AutoSync::Day => "24h",
        }
    }

    pub fn from_name(name: &str) -> Option<AutoSync> {
        AutoSync::ALL.into_iter().find(|a| a.name() == name)
    }

    /// What Settings shows.
    pub fn label(self) -> &'static str {
        match self {
            AutoSync::Off => "Off",
            AutoSync::Hour => "1 hour",
            AutoSync::SixHours => "6 hours",
            AutoSync::Day => "24 hours",
        }
    }

    /// The time between syncs; None when off.
    pub fn every(self) -> Option<Duration> {
        let hours = match self {
            AutoSync::Off => return None,
            AutoSync::Hour => 1,
            AutoSync::SixHours => 6,
            AutoSync::Day => 24,
        };
        Some(Duration::from_secs(hours * 3600))
    }
}

/// The screen the player starts on (Settings' "Open on").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OpenOn {
    #[default]
    Home,
    Search,
    Songs,
    /// Wherever the player was when it last closed.
    Last,
}

impl OpenOn {
    /// In the order Left and Right cycle through them.
    pub const ALL: [OpenOn; 4] = [OpenOn::Home, OpenOn::Search, OpenOn::Songs, OpenOn::Last];

    /// The persisted name.
    pub fn name(self) -> &'static str {
        match self {
            OpenOn::Home => "home",
            OpenOn::Search => "search",
            OpenOn::Songs => "songs",
            OpenOn::Last => "last",
        }
    }

    pub fn from_name(name: &str) -> Option<OpenOn> {
        OpenOn::ALL.into_iter().find(|o| o.name() == name)
    }

    /// What Settings shows.
    pub fn label(self) -> &'static str {
        match self {
            OpenOn::Home => "Home",
            OpenOn::Search => "Search",
            OpenOn::Songs => "Songs",
            OpenOn::Last => "Last screen",
        }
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
/// have (one written before it existed), or has in a form not understood, keeps its default.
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
    let flag = |key: &str| json.get(key).and_then(|v| v.as_bool());
    if let Some(on) = flag("autoplay") {
        saved.autoplay = on;
    }
    if let Some(on) = flag("sidebar") {
        saved.sidebar = on;
    }
    if let Some(on) = flag("lyrics") {
        saved.lyrics = on;
    }
    if let Some(on) = flag("hide_explicit") {
        saved.hide_explicit = on;
    }
    if let Some(on) = flag("warm_up") {
        saved.warm_up = on;
    }
    if let Some(every) = json.get("auto_sync").and_then(|v| v.as_str()).and_then(AutoSync::from_name) {
        saved.auto_sync = every;
    }
    if let Some(open_on) = json.get("open_on").and_then(|v| v.as_str()).and_then(OpenOn::from_name) {
        saved.open_on = open_on;
    }
    saved
}

/// Writes atomically (temp file, then rename) so a crash never leaves a torn file.
pub fn save(path: &Path, saved: &Saved) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let json = serde_json::json!({
        "volume": saved.volume,
        "view": saved.view.name(),
        "autoplay": saved.autoplay,
        "sidebar": saved.sidebar,
        "lyrics": saved.lyrics,
        "hide_explicit": saved.hide_explicit,
        "warm_up": saved.warm_up,
        "auto_sync": saved.auto_sync.name(),
        "open_on": saved.open_on.name(),
    });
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
        let s = Saved { volume: 0.35, view: View::Albums, ..Saved::default() };
        let t = Instant::now();
        save(&path, &s).unwrap();
        assert_eq!(load(&path), s);
        assert!(t.elapsed() < Duration::from_millis(250), "save + load took {:?}", t.elapsed());
        std::fs::write(&path, r#"{"volume": 7.5, "view": "nonsense"}"#).unwrap();
        assert_eq!(load(&path), Saved { volume: 1.0, view: View::Search, ..Saved::default() });
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load(&path), Saved::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn autoplay_round_trips_and_an_older_file_without_it_keeps_it_on() {
        let dir = std::env::temp_dir().join(format!("prestissimo-state-autoplay-test-{}", std::process::id()));
        let path = dir.join("state.json");
        let off = Saved { volume: 0.2, view: View::Queue, autoplay: false, ..Saved::default() };
        save(&path, &off).unwrap();
        assert_eq!(load(&path), off, "off survives a restart");
        let on = Saved { autoplay: true, ..off };
        save(&path, &on).unwrap();
        assert_eq!(load(&path), on);
        // A state file from before Autoplay existed: everything else reads as before, Autoplay is on.
        std::fs::write(&path, r#"{"volume": 0.8, "view": "albums"}"#).unwrap();
        assert_eq!(load(&path), Saved { volume: 0.8, view: View::Albums, ..Saved::default() });
        // Not a boolean: the default.
        std::fs::write(&path, r#"{"volume": 0.8, "view": "albums", "autoplay": "no"}"#).unwrap();
        assert!(load(&path).autoplay);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_sidebar_choice_round_trips_and_an_older_file_without_it_shows_it() {
        let dir = std::env::temp_dir().join(format!("prestissimo-state-sidebar-test-{}", std::process::id()));
        let path = dir.join("state.json");
        let off = Saved { volume: 0.4, view: View::Home, sidebar: false, ..Saved::default() };
        save(&path, &off).unwrap();
        assert_eq!(load(&path), off, "off survives a restart, and so does Home");
        let on = Saved { sidebar: true, ..off };
        save(&path, &on).unwrap();
        assert_eq!(load(&path), on);
        // A state file from before the sidebar existed: everything else reads as before, it shows.
        std::fs::write(&path, r#"{"volume": 0.8, "view": "songs", "autoplay": false}"#).unwrap();
        assert_eq!(load(&path), Saved { volume: 0.8, view: View::Songs, autoplay: false, ..Saved::default() });
        // Not a boolean: the default.
        std::fs::write(&path, r#"{"sidebar": 0}"#).unwrap();
        assert!(load(&path).sidebar);
        // Every view's name reads back as that view.
        for v in View::EVERY {
            assert_eq!(View::from_name(v.name()), Some(v));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_settings_choice_round_trips() {
        let dir = std::env::temp_dir().join(format!("prestissimo-state-settings-test-{}", std::process::id()));
        let path = dir.join("state.json");
        let base = Saved { volume: 0.3, view: View::Queue, ..Saved::default() };
        let mut cases = vec![
            Saved { lyrics: true, ..base },
            Saved { hide_explicit: true, ..base },
            Saved { warm_up: false, ..base },
            Saved { lyrics: true, hide_explicit: true, warm_up: false, autoplay: false, sidebar: false, ..base },
        ];
        cases.extend(AutoSync::ALL.map(|auto_sync| Saved { auto_sync, ..base }));
        cases.extend(OpenOn::ALL.map(|open_on| Saved { open_on, ..base }));
        for s in cases {
            save(&path, &s).unwrap();
            assert_eq!(load(&path), s, "{s:?} survives a restart");
        }
        // Every name reads back as itself, and nothing else reads as one.
        for a in AutoSync::ALL {
            assert_eq!(AutoSync::from_name(a.name()), Some(a));
        }
        for o in OpenOn::ALL {
            assert_eq!(OpenOn::from_name(o.name()), Some(o));
        }
        assert_eq!(AutoSync::from_name("2h"), None);
        assert_eq!(OpenOn::from_name("queue"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_older_file_without_the_settings_fields_loads_with_their_defaults() {
        let dir = std::env::temp_dir().join(format!("prestissimo-state-old-test-{}", std::process::id()));
        let path = dir.join("state.json");
        std::fs::create_dir_all(&dir).unwrap();
        // Exactly what v0.2.0 wrote.
        std::fs::write(&path, "{\n  \"autoplay\": false,\n  \"sidebar\": false,\n  \"view\": \"playlists\",\n  \"volume\": 0.65\n}").unwrap();
        let s = load(&path);
        assert_eq!(s, Saved { volume: 0.65, view: View::Playlists, autoplay: false, sidebar: false, ..Saved::default() });
        assert!(!s.lyrics && !s.hide_explicit && s.warm_up);
        assert_eq!((s.auto_sync, s.open_on), (AutoSync::Off, OpenOn::Home));
        assert_eq!(s.start_view(), View::Home, "it starts on Home, as before");
        // Values of the wrong kind or unknown names keep the defaults too.
        std::fs::write(&path, r#"{"lyrics": "yes", "hide_explicit": 1, "warm_up": null, "auto_sync": "weekly", "open_on": 3}"#).unwrap();
        assert_eq!(load(&path), Saved::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_on_picks_the_start_view() {
        let s = Saved { view: View::Queue, ..Saved::default() };
        assert_eq!(Saved { open_on: OpenOn::Home, ..s }.start_view(), View::Home);
        assert_eq!(Saved { open_on: OpenOn::Search, ..s }.start_view(), View::Search);
        assert_eq!(Saved { open_on: OpenOn::Songs, ..s }.start_view(), View::Songs);
        assert_eq!(Saved { open_on: OpenOn::Last, ..s }.start_view(), View::Queue);
        assert_eq!(AutoSync::Off.every(), None);
        assert_eq!(AutoSync::SixHours.every(), Some(Duration::from_secs(6 * 3600)));
    }
}
