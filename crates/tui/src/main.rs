//! `am`: the amtui terminal player.
//!
//! For now the library is a generated demo (`AM_DEMO=1`, or the `demo` feature); the real
//! `am_library` catalogue is wired in at integration. Playback always uses the real engine.

/// Songs in the demo library.
const DEMO_SONGS: usize = 50_000;

fn main() -> anyhow::Result<()> {
    let engine = am_tui::ProcessEngine::new()?;
    let demo = cfg!(feature = "demo") || std::env::var_os("AM_DEMO").is_some_and(|v| v == "1");
    if demo {
        return am_tui::run(am_tui::FakeCatalog::demo(DEMO_SONGS), engine);
    }
    let path = am_tui::state::state_path();
    let mut app = am_tui::App::new(am_tui::FakeCatalog::empty(), engine, am_tui::state::load(&path));
    app.set_status("The library is not connected yet: run with AM_DEMO=1 for a demo library");
    am_tui::run_app(app, &path)
}
