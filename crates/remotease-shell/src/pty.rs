//! PTY session: one spawned CLI behind a `portable-pty` master, with a
//! broadcast stream for output and a blocking-writer channel for input.
//!
//! The PTY reader and the child's `wait` run on dedicated std threads —
//! both are blocking primitives, and the global constraint forbids blocking
//! calls on the tokio runtime. PTY writes likewise go through
//! `spawn_blocking` ([`PtySession::write`]).

use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::broadcast;

use crate::ShellError;

/// One item on a shell's output stream: a chunk of PTY bytes, or the
/// child's exit.
#[derive(Debug, Clone)]
pub enum PtyEvent {
    Output(Vec<u8>),
    Exited,
}

type SharedChild = Arc<Mutex<Box<dyn portable_pty::Child + Send + Sync>>>;

/// Bytes of PTY output kept for late subscribers — a subscriber that
/// attaches after spawn (the WS bridge, which can only connect once the
/// shell's id has reached the browser) replays this tail first, so
/// startup output `early_exit`'s watch consumed still reaches the
/// terminal. Sized like a few screens of terminal output.
const HISTORY_CAP: usize = 256 * 1024;

/// A live PTY-backed CLI. `subscribe` streams [`PtyEvent`]s; `write` feeds
/// keystrokes; `kill` (or drop) terminates the child.
pub struct PtySession {
    output: broadcast::Sender<PtyEvent>,
    /// Tail of every emitted chunk since spawn, for
    /// [`PtySession::subscribe_with_history`]. The reader thread pushes
    /// and broadcasts under this one lock so a late subscriber gets
    /// each chunk exactly once — pre-subscribe via the history, the
    /// rest live.
    history: Arc<Mutex<Vec<u8>>>,
    /// Set by the reaper thread before it broadcasts `Exited`, so exit is
    /// observable even by a subscriber that attached after the broadcast.
    exited: Arc<AtomicBool>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    child: SharedChild,
    /// The master must outlive the session: dropping it closes the PTY.
    /// `MasterPty` is `Send` but not `Sync`, so it lives behind a Mutex to
    /// keep `PtySession` shareable across tasks — it also carries `resize`,
    /// so the UI's window size can reach the child.
    master: Mutex<Box<dyn MasterPty + Send>>,
    /// Reaper thread handle, joined on `kill` so a closed session never
    /// leaves an unreaped child.
    reaper: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl PtySession {
    /// Spawn `program` under a new PTY with `cwd` and `env` applied.
    /// `args` are appended to the command line in order.
    pub fn spawn(
        program: &Path,
        args: &[String],
        cwd: &Path,
        env: &[(String, String)],
    ) -> Result<PtySession, ShellError> {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| ShellError::Pty(format!("openpty: {e}")))?;

        let mut cmd = CommandBuilder::new(program);
        for a in args {
            cmd.arg(a);
        }
        cmd.cwd(cwd);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| ShellError::Pty(format!("spawn {}: {e}", program.display())))?;
        // The slave is the child's controlling terminal; the parent must
        // drop its handle or the reader never sees EOF.
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| ShellError::Pty(format!("pty reader: {e}")))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| ShellError::Pty(format!("pty writer: {e}")))?;

        let output = broadcast::channel(256).0;

        // Reader thread: pump PTY bytes into the broadcast channel until
        // EOF or a read error. A send with no active receivers drops the
        // chunk but must not kill the reader — subscribers that attach
        // later still need output, and an undrained master would
        // eventually block the child's own writes.
        let tx = output.clone();
        let history = Arc::new(Mutex::new(Vec::new()));
        let history_writer = Arc::clone(&history);
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        // Append + broadcast under one lock: a
                        // `subscribe_with_history` caller holding the
                        // lock snapshots everything emitted before its
                        // receiver existed and misses nothing after.
                        let mut h = history_writer.lock().expect("history lock poisoned");
                        h.extend_from_slice(&buf[..n]);
                        let overflow = h.len().saturating_sub(HISTORY_CAP);
                        if overflow > 0 {
                            h.drain(..overflow);
                        }
                        let _ = tx.send(PtyEvent::Output(buf[..n].to_vec()));
                    }
                }
            }
        });

        // Reaper thread: poll `try_wait` so `kill` can still take the child
        // lock, reap on exit (no zombies), then broadcast `Exited`.
        let child: SharedChild = Arc::new(Mutex::new(child));
        let exited = Arc::new(AtomicBool::new(false));
        let reaper = std::thread::spawn({
            let tx = output.clone();
            let child = Arc::clone(&child);
            let exited = Arc::clone(&exited);
            move || {
                loop {
                    let exited = match child.lock() {
                        Ok(mut c) => c.try_wait().map(|s| s.is_some()).unwrap_or(true),
                        Err(_) => true,
                    };
                    if exited {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                exited.store(true, Ordering::SeqCst);
                let _ = tx.send(PtyEvent::Exited);
            }
        });

        Ok(PtySession {
            output,
            history,
            exited,
            writer: Arc::new(Mutex::new(writer)),
            child,
            master: Mutex::new(pair.master),
            reaper: Mutex::new(Some(reaper)),
        })
    }

    /// Subscribe to output events emitted after this call.
    pub fn subscribe(&self) -> broadcast::Receiver<PtyEvent> {
        self.output.subscribe()
    }

    /// `(everything emitted so far, live stream)` — for subscribers that
    /// attach after the child may already have printed (the WS bridge
    /// can't connect until the browser has the shell id, seconds into a
    /// remote shell's startup). The snapshot and the receiver are taken
    /// under the history lock so every chunk arrives exactly once.
    pub fn subscribe_with_history(&self) -> (Vec<u8>, broadcast::Receiver<PtyEvent>) {
        let history = self.history.lock().expect("history lock poisoned");
        (history.clone(), self.output.subscribe())
    }

    /// Whether the child has exited. Unlike the `Exited` broadcast this
    /// can be checked after the fact — subscribers that attached late
    /// still see the terminal state.
    pub fn exited(&self) -> bool {
        self.exited.load(Ordering::SeqCst)
    }

    /// Test hook: inject an event as if the PTY produced it, so tests can
    /// place known events on the broadcast channel.
    #[doc(hidden)]
    pub fn emit(&self, event: PtyEvent) {
        let _ = self.output.send(event);
    }

    /// Write raw bytes (keystrokes) to the PTY.
    pub async fn write(&self, bytes: &[u8]) -> Result<(), ShellError> {
        let writer = Arc::clone(&self.writer);
        let bytes = bytes.to_vec();
        tokio::task::spawn_blocking(move || {
            writer
                .lock()
                .expect("writer lock poisoned")
                .write_all(&bytes)
        })
        .await
        .map_err(|e| ShellError::Pty(format!("writer task: {e}")))?
        .map_err(ShellError::Io)
    }

    /// Resize the PTY. The UI sends the xterm's fitted size on every
    /// window change; portable-pty forwards SIGWINCH to the child.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), ShellError> {
        self.master
            .lock()
            .expect("master lock poisoned")
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| ShellError::Pty(format!("pty resize: {e}")))
    }

    /// Kill the child and join the reaper. Idempotent.
    pub async fn kill(&self) {
        let child = Arc::clone(&self.child);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut c) = child.lock() {
                let _ = c.kill();
            }
        })
        .await;
        let reaper = self.reaper.lock().expect("reaper lock poisoned").take();
        if let Some(reaper) = reaper {
            let _ = tokio::task::spawn_blocking(move || reaper.join()).await;
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        // Last-resort cleanup when a session leaks without `close`: the
        // child must not outlive the platform. The kill runs off-thread —
        // a session dropped on the tokio runtime must not block it.
        let child = Arc::clone(&self.child);
        std::thread::spawn(move || {
            if let Ok(mut c) = child.lock() {
                let _ = c.kill();
            }
        });
    }
}
