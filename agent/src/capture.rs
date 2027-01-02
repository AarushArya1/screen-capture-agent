//! Capture loop: collect → merge → policy filter → redact → buffer (§5,
//! "Order of processing").
//!
//! - Browser tab state from the extension is combined with the foreground
//!   window before merging (collectors/browser.rs), so `web` events take the
//!   same path as window events and private windows are dropped early.
//! - Outside work hours, or when the admin has turned capture off, nothing is
//!   polled or stored and the tray says why.
//! - Pausing records nothing until resumed, then stores one `pause` marker
//!   covering the gap (§7). If the policy sets `max_pause_minutes`, capture
//!   resumes on its own when that time is up.
//!
//! Fail closed (§12): if the policy can't be loaded, the redactor can't be
//! built, or the redactor panics on an event, nothing is stored and the tray
//! shows an error.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use crate::buffer::Buffer;
use crate::collectors::browser::combine;
use crate::collectors::browser_ipc::{BrowserSource, NoBrowser};
use crate::collectors::{IdleSource, WindowSource};
use crate::merge::{Merger, Poll};
use crate::policy::{DeviceZone, Inactive, Policy, PolicyError};
use crate::redact::{Outcome, RedactError, Redactor, RuleCounts};
use crate::schema::{EventData, LocalEvent, PauseData};

pub const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// How often to re-check the title permission, in polls.
const PERMISSION_CHECK_EVERY: u64 = 30;
/// Events kept in memory if the buffer cannot be written, before dropping.
const MAX_UNSAVED: usize = 10_000;

/// Error texts shown in the tray. Those ending in "not recording" are shown
/// as they are; others get a "Not recording: " prefix.
pub const ERR_POLICY: &str = "Policy unavailable; not recording";
pub const ERR_REDACTION: &str = "Redaction unavailable; not recording";
const ERR_IDLE: &str = "Idle time unavailable";
const ERR_BUFFER: &str = "Cannot write local buffer";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub paused: bool,
    /// When a paused capture resumes on its own (`max_pause_minutes`).
    pub paused_until: Option<DateTime<Utc>>,
    /// Why nothing is recorded although capture is running and not paused.
    pub inactive: Option<Inactive>,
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
    /// Tab state from the browser extension; `NoBrowser` until attached.
    browser: Box<dyn BrowserSource>,
    merger: Merger,
    /// `None` if it could not be loaded: then nothing is recorded.
    policy: Option<Policy>,
    /// `None` if it failed to build: then nothing is recorded.
    redactor: Option<Redactor>,
    zone: DeviceZone,
    buffer: Buffer,
    unsaved: Vec<LocalEvent>,
    status: Status,
    /// Start of the current pause.
    paused_at: Option<DateTime<Utc>>,
    polls: u64,
}

impl<W: WindowSource, I: IdleSource> Capture<W, I> {
    /// A capture loop for `policy`, in the device's local time zone.
    pub fn new(window: W, idle: I, policy: Result<Policy, PolicyError>, buffer: Buffer) -> Self {
        let mut status = Status::default();
        let policy = match policy {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::error!(error = %e, "policy unavailable; not recording");
                status.error = Some(ERR_POLICY.into());
                None
            }
        };
        let merge = policy
            .as_ref()
            .map(Policy::merge_config)
            .unwrap_or_default();
        let redactor = policy.as_ref().map(|p| Redactor::new(&p.redact_config()));
        let mut cap = Capture {
            window,
            idle,
            browser: Box::new(NoBrowser),
            merger: Merger::new(merge),
            policy,
            redactor: None,
            zone: DeviceZone::Local,
            buffer,
            unsaved: Vec::new(),
            status,
            paused_at: None,
            polls: 0,
        };
        if let Some(r) = redactor {
            cap = cap.with_redactor(r);
        }
        cap
    }

    /// Combine the foreground window with tab state from `browser`.
    pub fn with_browser(mut self, browser: impl BrowserSource + 'static) -> Self {
        self.browser = Box::new(browser);
        self
    }

    /// Place work hours in `zone` instead of the OS time zone (tests).
    pub fn with_zone(mut self, zone: DeviceZone) -> Self {
        self.zone = zone;
        self
    }

    /// Replace the redactor (tests of the fail-closed path).
    pub fn with_redactor(mut self, redactor: Result<Redactor, RedactError>) -> Self {
        self.redactor = match redactor {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::error!(error = %e, "redactor unavailable; not recording");
                self.status.error = Some(ERR_REDACTION.into());
                None
            }
        };
        self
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
        if self.policy.is_none() || self.redactor.is_none() {
            return; // Fail closed; the error is already in the status.
        }
        if let Some(started) = self.paused_at {
            match self.policy.as_ref().and_then(Policy::max_pause) {
                Some(max) if now >= started + max => {
                    tracing::info!("maximum pause reached; resuming");
                    self.resume(started + max);
                }
                _ => return,
            }
        }

        let inactive = self
            .policy
            .as_ref()
            .and_then(|p| p.inactive_at(now, &self.zone));
        if inactive.is_some() {
            if self.status.inactive.is_none() {
                tracing::info!(reason = ?inactive, "not recording");
                // If the laptop slept past the end of work hours, the sleep
                // is away time; the policy filter cuts it at the boundary.
                let evs = self.merger.close_all_at(now);
                self.store(evs);
            }
            self.status.inactive = inactive;
            return;
        }
        self.status.inactive = None;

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
                self.status.error = Some(ERR_IDLE.into());
                let evs = self.merger.close_all();
                self.store(evs);
                return;
            }
        };
        if self.status.error.as_deref() == Some(ERR_IDLE) {
            self.status.error = None;
        }
        // Browser rules (PROTOCOL.md): add a `web` event for a visible tab;
        // drop or blank the browser's window event for private windows.
        let tabs = self.browser.tabs();
        let (window, web) = combine(self.window.active_window(), &tabs);
        let evs = self.merger.on_poll(Poll {
            at: now,
            idle_seconds,
            window,
            web,
        });
        self.store(evs);
    }

    pub fn pause(&mut self, now: DateTime<Utc>) {
        if self.paused_at.is_some() {
            return;
        }
        let evs = self.merger.close_all();
        self.store(evs);
        self.paused_at = Some(now);
        self.status.paused = true;
        self.status.paused_until = self
            .policy
            .as_ref()
            .and_then(Policy::max_pause)
            .map(|m| now + m);
        tracing::info!("capture paused");
    }

    /// End a pause at `now` and store its marker.
    pub fn resume(&mut self, now: DateTime<Utc>) {
        if let Some(started) = self.paused_at.take() {
            let marker = LocalEvent {
                timestamp: started,
                duration: ((now - started).num_milliseconds().max(0) as f64) / 1000.0,
                data: EventData::Pause(PauseData {}),
                redacted: false,
            };
            self.store(vec![marker]);
        }
        self.status.paused = false;
        self.status.paused_until = None;
        tracing::info!("capture resumed");
    }

    /// Close open events (and a running pause) and persist them.
    pub fn shutdown(&mut self, now: DateTime<Utc>) {
        if self.paused_at.is_some() {
            self.resume(now);
        }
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

    /// Policy filter, then redactor, then buffer.
    fn store(&mut self, evs: Vec<LocalEvent>) {
        let (Some(policy), Some(redactor)) = (self.policy.as_ref(), self.redactor.as_mut()) else {
            // Fail closed: without policy and redactor nothing may reach disk.
            return;
        };
        for piece in evs.into_iter().flat_map(|e| policy.filter(e, &self.zone)) {
            let out =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| redactor.redact(piece)));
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
                if self.status.error.as_deref() == Some(ERR_BUFFER) {
                    self.status.error = None;
                }
            }
            Err(e) => {
                tracing::error!(error = %e, pending = self.unsaved.len(), "buffer write failed");
                self.status.error = Some(ERR_BUFFER.into());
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
            Ok(Command::Pause) => capture.pause(Utc::now()),
            Ok(Command::Resume) => capture.resume(Utc::now()),
            Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                // Don't publish: on quit the UI thread is waiting for this
                // thread, and a tray update would wait for the UI thread
                // (the 2026-12-29 quit hang).
                capture.shutdown(Utc::now());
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
    use crate::policy::Day;
    use crate::schema::WindowData;

    /// Records at any hour, so tests on the real clock are not affected by
    /// when they run.
    fn always() -> Policy {
        let mut p = Policy::default();
        p.work_hours.start = "00:00".into();
        p.work_hours.end = "00:00".into();
        p.work_hours.days = vec![
            Day::Mon,
            Day::Tue,
            Day::Wed,
            Day::Thu,
            Day::Fri,
            Day::Sat,
            Day::Sun,
        ];
        p
    }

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
            Ok(always()),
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
