//! Test helper that collects log output.

use std::{
    io,
    sync::{Arc, Mutex},
};

use tracing::{Level, Subscriber, subscriber::DefaultGuard};

/// Collects what is logged while it is the writer of a subscriber.
#[derive(Clone, Default)]
pub(crate) struct Log(Arc<Mutex<Vec<u8>>>);

impl io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Log {
    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

/// Collects what this thread logs until the guard is dropped.
pub(crate) fn capture_log() -> (Log, DefaultGuard) {
    capture_log_at(Level::INFO)
}

/// Like `capture_log`, with messages up to `level`.
pub(crate) fn capture_log_at(level: Level) -> (Log, DefaultGuard) {
    let log = Log::default();
    let guard = tracing::subscriber::set_default(subscriber(&log, level));
    (log, guard)
}

/// Like `capture_log`, for all threads and the rest of the process. Server
/// functions run on threads of their own, which `capture_log` misses.
///
/// This works once per process, which is enough because nextest runs every test
/// in its own.
pub(crate) fn capture_log_all_threads() -> Log {
    let log = Log::default();
    tracing::subscriber::set_global_default(subscriber(&log, Level::INFO)).unwrap();
    log
}

fn subscriber(log: &Log, level: Level) -> impl Subscriber + Send + Sync + use<> {
    let writer = log.clone();
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish()
}
