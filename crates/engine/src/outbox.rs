//! The engine's stdout, on a thread of its own, so a parent that stops reading can never stall
//! the control loop: [`Outbox::emit`] never blocks. Position updates are coalesced (only the
//! newest one waits to be written, and any other event drops it, so a stale position never
//! follows an `ended`); every other event is written, in order.

use prestissimo_protocol::{encode, Event};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Condvar, Mutex};

#[derive(Default)]
struct Pending {
    events: VecDeque<Event>,
    position: Option<Event>,
    closed: bool,
}

pub struct Outbox {
    shared: Arc<(Mutex<Pending>, Condvar)>,
    writer: Option<std::thread::JoinHandle<()>>,
}

impl Outbox {
    pub fn new<W: Write + Send + 'static>(mut out: W) -> Outbox {
        let shared: Arc<(Mutex<Pending>, Condvar)> = Arc::default();
        let s = shared.clone();
        let writer = std::thread::Builder::new()
            .name("stdout".into())
            .spawn(move || loop {
                let next = {
                    let (lock, cv) = &*s;
                    let mut p = lock.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if let Some(e) = p.events.pop_front() {
                            break Some(e);
                        }
                        if let Some(e) = p.position.take() {
                            break Some(e);
                        }
                        if p.closed {
                            break None;
                        }
                        p = cv.wait(p).unwrap_or_else(|e| e.into_inner());
                    }
                };
                let Some(ev) = next else { return };
                if writeln!(out, "{}", encode(&ev)).and_then(|_| out.flush()).is_err() {
                    return; // the reader went away
                }
            })
            .expect("spawning the stdout writer");
        Outbox { shared, writer: Some(writer) }
    }

    /// Queues an event for writing; never blocks on the reader.
    pub fn emit(&self, mut ev: Event) {
        if let Event::Error { message, .. } = &mut ev {
            if let Some(plain) = crate::player::plain_error(message) {
                eprintln!("{message}");
                *message = plain.to_string();
            }
        }
        let (lock, cv) = &*self.shared;
        let mut p = lock.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(ev, Event::Position { .. }) {
            p.position = Some(ev);
        } else {
            p.position = None;
            p.events.push_back(ev);
        }
        cv.notify_one();
    }

    /// Writes what is queued (up to `timeout`) and stops the writer: for a clean exit.
    pub fn close(mut self, timeout: std::time::Duration) {
        {
            let (lock, cv) = &*self.shared;
            lock.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
            cv.notify_one();
        }
        if let Some(w) = self.writer.take() {
            let deadline = std::time::Instant::now() + timeout;
            while !w.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if w.is_finished() {
                let _ = w.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A writer that blocks until opened, like a pipe nobody reads.
    #[derive(Clone, Default)]
    struct Gate {
        open: Arc<(Mutex<bool>, Condvar)>,
        out: Arc<Mutex<Vec<u8>>>,
    }
    impl Write for Gate {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let (lock, cv) = &*self.open;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
            self.out.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn position(t: f64) -> Event {
        Event::Position { catalog_id: "1".into(), position: t, duration: 200.0 }
    }

    #[test]
    fn a_reader_that_never_reads_cannot_block_emit_and_nothing_important_is_lost() {
        let gate = Gate::default();
        let outbox = Outbox::new(gate.clone());
        let started = Instant::now();
        outbox.emit(Event::Ready { startup_ms: 1 });
        for i in 0..10_000 {
            outbox.emit(position(i as f64 / 4.0));
            if i == 5_000 {
                outbox.emit(Event::Ended { catalog_id: "1".into() });
                outbox.emit(Event::Loading { catalog_id: "2".into() });
            }
        }
        let emit_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert!(emit_ms < 50.0, "10,002 emits against a stalled reader took {emit_ms:.1} ms (budget 50 ms)");

        // The reader comes back.
        *gate.open.0.lock().unwrap() = true;
        gate.open.1.notify_all();
        outbox.close(Duration::from_secs(2));
        let text = String::from_utf8(gate.out.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let important: Vec<&str> = lines.iter().copied().filter(|l| !l.contains("\"position\"")).collect();
        assert_eq!(important.len(), 3, "{lines:?}");
        assert!(important[0].contains("\"ready\"") && important[1].contains("\"ended\"") && important[2].contains("\"loading\""));
        let positions = lines.len() - important.len();
        assert!(positions <= 3, "positions are coalesced, got {positions}");
        // The newest position survives, and no position written before `ended` follows it.
        assert!(lines.last().unwrap().contains("2499.75"), "{:?}", lines.last());
    }

    #[test]
    fn a_reader_that_goes_away_ends_the_writer_quietly() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let outbox = Outbox::new(Broken);
        for i in 0..100 {
            outbox.emit(position(i as f64));
            outbox.emit(Event::Prefetched { catalog_id: i.to_string() });
        }
        outbox.close(Duration::from_secs(1)); // must not hang or panic
    }
}
