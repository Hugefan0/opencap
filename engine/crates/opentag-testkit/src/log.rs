//! What a test logged: the events of the thread it runs on, so for `#[tokio::test]` with its one thread those of all its tasks.

use std::io;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tracing_subscriber::fmt::MakeWriter;

use crate::lock;

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl io::Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        lock(&self.0).extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Buffer {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

/// The log from [`capture`] on, until this is dropped.
pub struct Log {
    buffer: Buffer,
    _guard: tracing::subscriber::DefaultGuard,
}

/// Keep what this thread logs at `info` and above.
pub fn capture() -> Log {
    let buffer = Buffer::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_max_level(tracing::Level::INFO)
        .with_writer(buffer.clone())
        .finish();
    Log { buffer, _guard: tracing::subscriber::set_default(subscriber) }
}

impl Log {
    /// The fields of every line with this event, in order.
    pub fn of(&self, event: &str) -> Vec<Value> {
        let lines = lock(&self.buffer.0).clone();
        let lines = lines.split(|b| *b == b'\n').filter_map(|line| serde_json::from_slice::<Value>(line).ok());
        lines.filter(|line| line["message"] == event).collect()
    }

    /// Everything as it was written, to look for what must not be there.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&lock(&self.buffer.0)).into_owned()
    }
}
