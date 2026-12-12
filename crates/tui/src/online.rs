//! Apple Music catalogue search off the UI thread (CATALOGUE SEARCH track builds it).

use crate::inbox::Notifier;
use std::sync::mpsc::{self, Sender};

/// Starts the catalogue search worker; send it queries, answers arrive through `notifier`.
pub fn start(notifier: Notifier) -> Sender<String> {
    let _ = notifier;
    let (tx, _rx) = mpsc::channel();
    tx
}
