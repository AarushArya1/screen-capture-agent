//! Capture loop: collect → merge → buffer (§5, "Order of processing").
//!
//! Phase 2 inserts the policy filter and redactor between merge and buffer.
//! Until then, events are stored with `redacted: false` and nothing is
//! uploaded.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use crate::buffer::Buffer;
use crate::collectors::{IdleSource, WindowSource};
use crate::merge::{MergeConfig, Merger, Poll};
use crate::schema::LocalEvent;

pub const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// How often to re-check the title permission, in polls.
const PERMISSION_CHECK_EVERY: u64 = 30;
/// Events kept in memory if the buffer cannot be written, before dropping.
const MAX_UNSAVED: usize = 10_000;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub paused: bool,
    /// `Some(false)`: titles cannot be read; the tray should prompt a fix.
    pub titles_permitted: Option<bool>,
    /// Last error shown to the employee, if any. Never contains titles/URLs.
    pub error: Option<String>,
    pub events_stored: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Pause,
    Resume,
    Shutdown,
}

pub struct Capture<W: WindowSource, I: IdleSource> {
    window: W,
    idle: I,
    merger: Merger,
    buffer: Buffer,
    unsaved: Vec<LocalEvent>,
    status: Status,
    polls: u64,
}

impl<W: WindowSource, I: IdleSource> Capture<W, I> {
    pub fn new(window: W, idle: I, cfg: MergeConfig, buffer: Buffer) -> Self {
        Capture {
            window,
            idle,
            merger: Merger::new(cfg),
            buffer,
            unsaved: Vec::new(),
            status: Status::default(),
            polls: 0,
        }
    }

    pub fn status(&self) -> &Status {
        &self.status
    }

    pub fn buffer(&self) -> &Buffer {
        &self.buffer
    }

    /// One poll at `now`.
    pub fn tick(&mut self, now: DateTime<Utc>) {
        if self.status.paused {
            return;
        }
        if self.polls.is_multiple_of(PERMISSION_CHECK_EVERY) {
            self.status.titles_permitted = self.window.titles_permitted();
        }
        self.polls += 1;

        // Fail closed: without idle state we cannot gate activity, so record
        // nothing rather than overcount.
        let idle_seconds = match self.idle.idle_seconds() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "idle source failed; not recording");
                self.status.error = Some("Idle time unavailable".into());
                let evs = self.merger.close_all();
                self.store(evs);
                return;
            }
        };
        if self.status.error.as_deref() == Some("Idle time unavailable") {
            self.status.error = None;
        }
        let window = self.window.active_window();
        let evs = self.merger.on_poll(Poll {
            at: now,
            idle_seconds,
            window,
        });
        self.store(evs);
    }

    pub fn pause(&mut self) {
        let evs = self.merger.close_all();
        self.store(evs);
        self.status.paused = true;
        tracing::info!("capture paused");
    }

    pub fn resume(&mut self) {
        self.status.paused = false;
        tracing::info!("capture resumed");
    }

    /// Close open events and persist them (quit, shutdown).
    pub fn shutdown(&mut self) {
        let evs = self.merger.close_all();
        self.store(evs);
        tracing::info!(unsaved = self.unsaved.len(), "capture stopped");
    }

    fn store(&mut self, evs: Vec<LocalEvent>) {
        self.unsaved.extend(evs);
        if self.unsaved.is_empty() {
            return;
        }
        match self.buffer.append(&self.unsaved) {
            Ok(()) => {
                self.status.events_stored += self.unsaved.len() as u64;
                tracing::debug!(count = self.unsaved.len(), "events buffered");
                self.unsaved.clear();
                if self.status.error.as_deref() == Some("Cannot write local buffer") {
                    self.status.error = None;
                }
            }
            Err(e) => {
                tracing::error!(error = %e, pending = self.unsaved.len(), "buffer write failed");
                self.status.error = Some("Cannot write local buffer".into());
                if self.unsaved.len() > MAX_UNSAVED {
                    let excess = self.unsaved.len() - MAX_UNSAVED;
                    self.unsaved.drain(..excess);
                    tracing::error!(dropped = excess, "dropped oldest unsaved events");
                }
            }
        }
    }
}

/// Handle to a running capture thread.
pub struct CaptureHandle {
    pub commands: Sender<Command>,
    pub status: Arc<Mutex<Status>>,
    pub thread: JoinHandle<()>,
}

/// Run the capture loop on its own thread. `on_status` is called whenever the
/// status changes (e.g. to update the tray).
pub fn spawn<W, I>(
    mut capture: Capture<W, I>,
    on_status: impl Fn(&Status) + Send + 'static,
) -> std::io::Result<CaptureHandle>
where
    W: WindowSource + 'static,
    I: IdleSource + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    let status = Arc::new(Mutex::new(capture.status().clone()));
    let shared = Arc::clone(&status);
    let thread = std::thread::Builder::new()
        .name("capture".into())
        .spawn(move || {
            run_loop(&mut capture, &rx, |s| {
                let mut cur = shared.lock().unwrap_or_else(|p| p.into_inner());
                if *cur != *s {
                    *cur = s.clone();
                    on_status(s);
                }
            })
        })?;
    Ok(CaptureHandle {
        commands: tx,
        status,
        thread,
    })
}

fn run_loop<W: WindowSource, I: IdleSource>(
    capture: &mut Capture<W, I>,
    rx: &Receiver<Command>,
    publish: impl Fn(&Status),
) {
    let mut next = Instant::now();
    loop {
        let wait = next.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok(Command::Pause) => capture.pause(),
            Ok(Command::Resume) => capture.resume(),
            Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                capture.shutdown();
                publish(capture.status());
                return;
            }
            Err(RecvTimeoutError::Timeout) => {
                capture.tick(Utc::now());
                next += POLL_INTERVAL;
                // After sleep or a long stall, don't try to catch up.
                if next < Instant::now() {
                    next = Instant::now() + POLL_INTERVAL;
                }
            }
        }
        publish(capture.status());
    }
}
