//! Managed hosts redirect stderr to disk. Only this worker waits on that
//! file; even the full-queue shutdown path must never write to protocol stdout.

use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread;

use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

enum Event {
    Line(Box<[u8]>),
    Stop,
}

#[derive(Clone)]
struct Writer {
    tx: SyncSender<Event>,
    losses: Arc<AtomicU64>,
}

impl Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self.tx.try_send(Event::Line(bytes.into())) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.losses.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "host diagnostics worker stopped",
                ));
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Run outside the host runtime so shutdown drains accepted lines only
/// after the last request and storage workers have stopped.
pub fn run(
    output: impl Write + Send,
    capacity: usize,
    filter: EnvFilter,
    host: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let (tx, rx) = mpsc::sync_channel(capacity);
    let losses = Arc::new(AtomicU64::new(0));
    let writer = Writer {
        tx: tx.clone(),
        losses: losses.clone(),
    };
    thread::scope(|scope| {
        let worker = thread::Builder::new()
            .name("tyde-host-diagnostics".into())
            .spawn_scoped(scope, move || drain(rx, output, losses))
            .map_err(|error| format!("failed to start host diagnostics: {error}"))?;
        // The global subscriber outlives the runtime, including during unwind.
        let stop = StopOnDrop(tx);
        let result = tracing_subscriber::registry()
            .with(filter)
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(move || writer.clone())
                    .with_target(true)
                    .with_thread_ids(true)
                    .with_thread_names(true)
                    .with_line_number(true),
            )
            .try_init()
            .map_err(|err| format!("failed to initialize tracing subscriber: {err}"))
            .and_then(|()| host());
        drop(stop);
        let flushed = worker
            .join()
            .map_err(|_| "host diagnostics worker panicked".to_owned())
            .and_then(|write| {
                write.map_err(|error| format!("host diagnostic output failed: {error}"))
            });
        match (result, flushed) {
            (Err(host), Err(log)) => Err(format!("{host}; {log}")),
            (result, Ok(())) | (Ok(()), result) => result,
        }
    })
}

struct StopOnDrop(SyncSender<Event>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(Event::Stop);
    }
}

fn drain(rx: Receiver<Event>, mut output: impl Write, losses: Arc<AtomicU64>) -> io::Result<()> {
    let mut reported = 0;
    let mut batch = Vec::new();
    while let Ok(first) = rx.recv() {
        let mut stop = false;
        batch.clear();
        for event in std::iter::once(first).chain(rx.try_iter()).take(64) {
            let Event::Line(line) = event else {
                stop = true;
                break;
            };
            batch.extend_from_slice(&line);
        }
        let total = losses.load(Ordering::Relaxed);
        if total != reported {
            writeln!(
                batch,
                "WARN tyde-server: host diagnostics dropped_lines={total}"
            )?;
        }
        output.write_all(&batch)?;
        output.flush()?;
        reported = total;
        if stop {
            break;
        }
    }
    Ok(())
}
