//! Test helpers for requests to a server that stops responding.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

/// Accepts connections and keeps them open without ever replying.
pub(crate) struct SilentListener {
    /// `127.0.0.1:<port>`
    pub(crate) address: String,
    connections: Arc<AtomicUsize>,
}

impl SilentListener {
    pub(crate) async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind silent listener");
        let address = listener.local_addr().expect("silent listener address").to_string();
        let connections = Arc::new(AtomicUsize::new(0));
        let counter = connections.clone();
        tokio::spawn(async move {
            let mut open = Vec::new();
            loop {
                let (stream, _) = listener.accept().await.expect("accept connection");
                counter.fetch_add(1, Ordering::SeqCst);
                open.push(stream);
            }
        });

        Self { address, connections }
    }

    pub(crate) fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

/// Fails the test, rather than hanging it, if `future` never finishes.
pub(crate) async fn finishes<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(5), future).await.expect("finishes within 5 seconds")
}
