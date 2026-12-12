//! Test helper for "music never outlives the app": starts the engine through ProcessEngine (as
//! Prestissimo does), plays a song at volume 0, prints "playing" once audio runs, then waits to
//! be killed. Point PRESTISSIMO_ENGINE at prestissimo-engine.exe.
use prestissimo_protocol::{Command, Event};
use prestissimo_tui::{EngineLink, ProcessEngine};
use std::time::Duration;

fn main() {
    let song = std::env::args().nth(1).unwrap_or_else(|| "1493678774".into());
    let mut engine = ProcessEngine::new().expect("starting the engine link");
    engine.send(Command::SetVolume { volume: 0.0 }).expect("volume");
    engine.send(Command::Play { catalog_id: song, position: None }).expect("play");
    let mut told = false;
    loop {
        std::thread::sleep(Duration::from_millis(50));
        while let Some(event) = engine.try_recv() {
            if matches!(event, Event::Playing { .. }) && !told {
                println!("playing");
                told = true;
            }
        }
    }
}
