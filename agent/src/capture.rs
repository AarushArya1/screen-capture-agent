//! Capture loop: collect → merge → redact → buffer (§5, "Order of
//! processing"). The policy filter (work hours) lands between merge and
//! redact in a later step; blocked apps/domains and incognito are already
//! handled by the redactor (§8.2 rules 1–2).
//!
//! Fail closed (§12): if the redactor could not be built, or it panics on an
//! event, nothing is stored and the tray shows an error.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use crate::buffer::Buffer;
use crate::collectors::{IdleSource, WindowSource};
use crate::merge::{MergeConfig, Merger, Poll};
use crate::redact::{Outcome, RedactError, Redactor, RuleCounts};
use crate::schema::LocalEvent;

pub const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// How often to re-check the title permission, in polls.
const PERMISSION_CHECK_EVERY: u64 = 30;
/// Events kept in memory if the buffer cannot be written, before dropping.
const MAX_UNSAVED: usize = 10_000;

const ERR_REDACTION: &str = "Redaction unavailable; not recording";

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
    /// `None` if it failed to build: then nothing is recorded.
    redactor: Option<Redactor>,
    buffer: Buffer,
    unsaved: Vec<LocalEvent>,
    status: Status,
    polls: u64,
}

impl<W: WindowSource, I: IdleSource> Capture<W, I> {
    pub fn new(
        window: W,
        idle: I,
        cfg: MergeConfig,
        redactor: Result<Redactor, RedactError>,
        buffer: Buffer,
    ) -> Self {
        let mut status = Status::default();
        let redactor = match redactor {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::error!(error = %e, "redactor unavailable; not recording");
                status.error = Some(ERR_REDACTION.into());
                None
            }
        };
        Capture {
            window,
            idle,
            merger: Merger::new(cfg),
            redactor,
            buffer,
            unsaved: Vec::new(),
            status,
            polls: 0,
        }
    }

    /// Redaction counts per rule (counts only, never values).
    pub fn redaction_counts(&self) -> RuleCounts {
        self.redactor
            .as_ref()
            .map(|r| r.counts().clone())
            .unwrap_or_default()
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
        let counts: Vec<String> = self
            .redaction_counts()
            .iter()
            .map(|(r, n)| format!("{}={n}", r.as_str()))
            .collect();
        tracing::info!(
            unsaved = self.unsaved.len(),
            redactions = %counts.join(","),
            "capture stopped"
        );
    }

    fn store(&mut self, evs: Vec<LocalEvent>) {
        let Some(redactor) = self.redactor.as_mut() else {
            // Fail closed: without a redactor nothing may reach disk.
            return;
        };
        for ev in evs {
            let out =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| redactor.redact(ev)));
            match out {
                Ok(Outcome::Keep(e)) => self.unsaved.push(e),
                Ok(Outcome::Drop(_)) => {}
                Err(_) => {
                    // The panic message could quote event data; don't log it.
                    tracing::error!("redactor panicked; event dropped");
                    self.status.error = Some(ERR_REDACTION.into());
                }
            }
        }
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

impl CaptureHandle {
    /// Ask the capture thread to save open events and stop, waiting at most
    /// `timeout`. Returns false if it did not finish in time; the caller
    /// should then exit anyway rather than hang.
    pub fn stop(self, timeout: Duration) -> bool {
        let _ = self.commands.send(Command::Shutdown);
        let deadline = Instant::now() + timeout;
        while !self.thread.is_finished() {
            if Instant::now() >= deadline {
                tracing::error!("capture thread did not stop in time; exiting anyway");
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.thread.join();
        true
    }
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
                // Don't publish: on quit the UI thread is waiting for this
                // thread, and a tray update would wait for the UI thread
                // (the 2026-12-29 quit hang).
                capture.shutdown();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collectors::idle::ScriptedIdleSource;
    use crate::collectors::window::ScriptedWindowSource;
    use crate::redact::{RedactConfig, Redactor};
    use crate::schema::WindowData;

    /// Regression for the quit hang: the status callback stands in for a
    /// tray update that needs the UI thread, and the test thread plays the
    /// UI thread blocked in the exit handler. Shutdown must still finish.
    #[test]
    fn shutdown_does_not_wait_on_the_status_callback() {
        let capture = Capture::new(
            ScriptedWindowSource::new([Some(WindowData {
                app: "Synthetic Editor".into(),
                title: "notes".into(),
            })]),
            ScriptedIdleSource::new([0.0]),
            MergeConfig::default(),
            Redactor::new(&RedactConfig::default()),
            Buffer::open_in_memory().unwrap(),
        );
        let ui = Arc::new(Mutex::new(()));
        let ui_cb = Arc::clone(&ui);
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let handle = spawn(capture, move |s: &Status| {
            let _ = seen_tx.send(s.paused);
            drop(ui_cb.lock().unwrap());
        })
        .unwrap();
        let wait = |want: bool| loop {
            let paused = seen_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("status published");
            if paused == want {
                break;
            }
        };
        // Pause and resume so the callback is known to run, then let two polls
        // build an event: closing it on shutdown changes the status, which
        // is what used to trigger the blocking tray update.
        handle.commands.send(Command::Pause).unwrap();
        wait(true);
        handle.commands.send(Command::Resume).unwrap();
        wait(false);
        std::thread::sleep(POLL_INTERVAL * 2 + Duration::from_millis(300));

        let busy_ui = ui.lock().unwrap();
        assert!(
            handle.stop(Duration::from_secs(3)),
            "capture thread hung on shutdown"
        );
        drop(busy_ui);
    }

    #[test]
    fn stop_reports_a_thread_that_does_not_finish() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let handle = CaptureHandle {
            commands: tx,
            status: Arc::new(Mutex::new(Status::default())),
            thread: std::thread::spawn(|| std::thread::sleep(Duration::from_secs(2))),
        };
        assert!(!handle.stop(Duration::from_millis(100)));
    }
}
