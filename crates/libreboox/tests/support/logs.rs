//! Log capture: `capture()` installs a `tracing` subscriber (every level, no colours) as the default
//! for the current thread until the returned `LogCapture` is dropped.
//!
//! `#[tokio::test]` runs on one thread, so tasks spawned by the test (servers, clients) log into the
//! capture too. A multi-thread runtime would miss logs from its worker threads.
//!
//! Tests run on parallel threads. With only one dispatcher registered, tracing-core computes a
//! callsite's interest from whichever thread hits it first, so a callsite first reached on a thread
//! without a capture would be switched off for every thread. `capture` therefore keeps a second,
//! inert dispatcher registered, which makes tracing ask every live dispatcher.

use std::io;
use std::sync::{Arc, Mutex, OnceLock};

use tracing::subscriber::{DefaultGuard, NoSubscriber};
use tracing::{Dispatch, Level};
use tracing_subscriber::fmt::MakeWriter;

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl io::Write for Buffer {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Buffer {
    type Writer = Buffer;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Holds the capture; dropping it restores the previous default subscriber.
pub struct LogCapture {
    buf: Buffer,
    _guard: DefaultGuard,
}

impl LogCapture {
    /// Everything logged so far, one formatted line per event.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.buf.0.lock().unwrap()).into_owned()
    }
}

pub fn capture() -> LogCapture {
    static ANCHOR: OnceLock<Dispatch> = OnceLock::new();
    ANCHOR.get_or_init(|| {
        let d = Dispatch::new(NoSubscriber::default());
        // Registers `d` for good (the static keeps it alive); it need not stay the default.
        drop(tracing::dispatcher::set_default(&d));
        d
    });
    let buf = Buffer::default();
    let sub = tracing_subscriber::fmt().with_writer(buf.clone()).with_max_level(Level::TRACE).with_ansi(false).finish();
    LogCapture { buf, _guard: tracing::subscriber::set_default(sub) }
}
