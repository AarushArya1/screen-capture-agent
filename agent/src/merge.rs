//! Heartbeat merger (CAPTURE_AGENT_CONTEXT.md §6.3).
//!
//! Turns 1-second polls into events. Three streams are tracked:
//! - `window`: foreground app + title, gated by idle state, with flicker removal;
//! - `web`: the browser's active tab while a browser is in front, handled
//!   exactly like `window` (gated by idle, closed on switches and gaps);
//! - `afk`: `afk` / `not-afk` status.
//!
//! A gap of at least `SLEEP_GAP_MIN_S` between polls (the laptop slept, or
//! the agent could not run) is stored as away time, from the last input to
//! the first poll after the gap, as ActivityWatch records sleep. Shorter
//! stalls just break the current events.
//!
//! Events are only released once they can no longer change. A window event
//! that ends after the last input time is held back, because if the user turns
//! out to be idle it gets truncated to the last input time.

use chrono::{DateTime, Duration, Utc};

use crate::schema::{AfkData, AfkStatus, EventData, LocalEvent, WebData, WindowData};

/// Gaps between polls at least this long count as away time (seconds).
pub const SLEEP_GAP_MIN_S: f64 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MergeConfig {
    /// Polls further apart than this break the current event (seconds).
    pub merge_window_s: f64,
    /// Closed events shorter than this are dropped when they sit between two
    /// identical events (seconds).
    pub min_duration_s: f64,
    /// No input for this long means the user is away (seconds).
    pub idle_threshold_s: f64,
}

impl Default for MergeConfig {
    fn default() -> Self {
        MergeConfig {
            merge_window_s: 2.0,
            min_duration_s: 1.0,
            idle_threshold_s: 180.0,
        }
    }
}

/// One sample from the collectors.
#[derive(Debug, Clone, PartialEq)]
pub struct Poll {
    pub at: DateTime<Utc>,
    /// Seconds since the last keyboard/mouse input.
    pub idle_seconds: f64,
    /// Foreground window, or `None` if there is none (locked screen, error).
    pub window: Option<WindowData>,
    /// Active browser tab, only while a browser is in front and its extension
    /// reports a visible, non-private tab (collectors/browser.rs).
    pub web: Option<WebData>,
}

#[derive(Debug, Clone)]
struct Open {
    start: DateTime<Utc>,
    last_seen: DateTime<Utc>,
    data: EventData,
}

fn secs(d: Duration) -> f64 {
    d.num_milliseconds() as f64 / 1000.0
}

fn dur(s: f64) -> Duration {
    Duration::milliseconds((s * 1000.0).round() as i64)
}

fn closed(start: DateTime<Utc>, end: DateTime<Utc>, data: EventData) -> LocalEvent {
    let end = end.max(start);
    LocalEvent {
        timestamp: start,
        duration: secs(end - start),
        data,
        redacted: false,
    }
}

#[derive(Debug, Default)]
struct WindowStream {
    open: Option<Open>,
    /// Closed events not yet released, oldest first.
    held: Vec<LocalEvent>,
}

impl WindowStream {
    fn close_open(&mut self, at: DateTime<Utc>) {
        if let Some(o) = self.open.take() {
            self.held.push(closed(o.start, at, o.data));
        }
    }

    /// Record that `data` is in the foreground at `at`. `start` is used if a
    /// new event has to be opened.
    fn heartbeat(&mut self, data: EventData, at: DateTime<Utc>, start: DateTime<Utc>, min_s: f64) {
        if let Some(o) = &mut self.open {
            if o.data == data {
                o.last_seen = at;
                return;
            }
        }
        // Switching (or starting): the previous event ends at the switch.
        self.close_open(at);
        // Flicker: [P, X] where X is short and P matches the new data, all
        // contiguous → drop X and reopen P.
        let n = self.held.len();
        if n >= 2 {
            let (p, x) = (&self.held[n - 2], &self.held[n - 1]);
            if x.duration < min_s && p.data == data && p.end() == x.timestamp && x.end() == at {
                self.held.pop();
                let p = self.held.pop().expect("checked len");
                self.open = Some(Open {
                    start: p.timestamp,
                    last_seen: at,
                    data,
                });
                return;
            }
        }
        self.open = Some(Open {
            start: start.min(at),
            last_seen: at,
            data,
        });
    }

    /// Cut everything at `cut`: drop events starting at/after it, shorten the
    /// rest. Closes the open event.
    fn truncate_and_close(&mut self, cut: DateTime<Utc>) {
        if let Some(o) = self.open.take() {
            self.held
                .push(closed(o.start, o.last_seen.max(cut), o.data));
        }
        self.held.retain(|e| e.timestamp < cut);
        for e in &mut self.held {
            if e.end() > cut {
                e.duration = secs(cut - e.timestamp);
            }
        }
    }

    /// Release held events that are final. The newest held event is kept as a
    /// possible flicker anchor unless `all` is set.
    fn release(&mut self, horizon: DateTime<Utc>, all: bool, out: &mut Vec<LocalEvent>) {
        let keep_last = usize::from(!all && self.open.is_some());
        let mut n = 0;
        while n + keep_last < self.held.len() && (all || self.held[n].end() <= horizon) {
            n += 1;
        }
        out.extend(self.held.drain(..n).filter(|e| e.duration > 0.0));
    }
}

/// Stateful merger. Feed it polls in time order; it returns finished events.
#[derive(Debug)]
pub struct Merger {
    cfg: MergeConfig,
    window: WindowStream,
    web: WindowStream,
    afk: Option<Open>,
    last_poll: Option<DateTime<Utc>>,
    last_input: Option<DateTime<Utc>>,
    session_start: Option<DateTime<Utc>>,
}

impl Merger {
    pub fn new(cfg: MergeConfig) -> Self {
        Merger {
            cfg,
            window: WindowStream::default(),
            web: WindowStream::default(),
            afk: None,
            last_poll: None,
            last_input: None,
            session_start: None,
        }
    }

    pub fn config(&self) -> MergeConfig {
        self.cfg
    }

    pub fn on_poll(&mut self, p: Poll) -> Vec<LocalEvent> {
        let mut out = Vec::new();

        // Discontinuity: sleep, a stalled process, or the clock moved.
        if let Some(lp) = self.last_poll {
            let gap = secs(p.at - lp);
            if !(0.0..=self.cfg.merge_window_s).contains(&gap) {
                out.extend(self.close_all_at(p.at));
            }
        }
        let session_start = *self.session_start.get_or_insert(p.at);
        self.last_poll = Some(p.at);

        let idle = if p.idle_seconds.is_finite() {
            p.idle_seconds.max(0.0)
        } else {
            0.0
        };
        // Time of the last input, never earlier than what we have observed.
        let input = (p.at - dur(idle)).max(session_start);
        self.last_input = Some(input);
        let status = if idle >= self.cfg.idle_threshold_s {
            AfkStatus::Afk
        } else {
            AfkStatus::NotAfk
        };

        // AFK stream.
        let afk_data = EventData::Afk(AfkData { status });
        let mut resumed_at = None;
        match &mut self.afk {
            Some(o) if o.data == afk_data => o.last_seen = p.at,
            Some(o) => {
                let boundary = input.clamp(o.start, p.at);
                let ev = closed(o.start, boundary, o.data.clone());
                if ev.duration > 0.0 {
                    out.push(ev);
                }
                self.afk = Some(Open {
                    start: boundary,
                    last_seen: p.at,
                    data: afk_data,
                });
                match status {
                    AfkStatus::Afk => {
                        for st in [&mut self.window, &mut self.web] {
                            st.truncate_and_close(boundary);
                            st.release(boundary, true, &mut out);
                        }
                    }
                    AfkStatus::NotAfk => resumed_at = Some(boundary),
                }
            }
            None => {
                self.afk = Some(Open {
                    start: p.at,
                    last_seen: p.at,
                    data: afk_data,
                })
            }
        }

        // Window and web streams, only while the user is active.
        if status == AfkStatus::NotAfk {
            let start = resumed_at.unwrap_or(p.at);
            let min = self.cfg.min_duration_s;
            let polls = [
                (&mut self.window, p.window.map(EventData::Window)),
                (&mut self.web, p.web.map(EventData::Web)),
            ];
            for (st, data) in polls {
                match data {
                    Some(d) => st.heartbeat(d, p.at, start, min),
                    None => st.close_open(p.at),
                }
                st.release(input, false, &mut out);
            }
        }
        out
    }

    /// Close every open event at the last known active time: on lock,
    /// pause or shutdown.
    pub fn close_all(&mut self) -> Vec<LocalEvent> {
        self.close_all_until(None)
    }

    /// Like `close_all`, at `now`: if no poll has been seen for at least
    /// `SLEEP_GAP_MIN_S` (the laptop slept), the time up to `now` is stored
    /// as away. Used after a gap between polls, and when capture stops for
    /// work hours on the first poll after waking.
    pub fn close_all_at(&mut self, now: DateTime<Utc>) -> Vec<LocalEvent> {
        let slept = self
            .last_poll
            .is_some_and(|lp| secs(now - lp) >= SLEEP_GAP_MIN_S);
        self.close_all_until(slept.then_some(now))
    }

    fn close_all_until(&mut self, away_until: Option<DateTime<Utc>>) -> Vec<LocalEvent> {
        let mut out = Vec::new();
        let (Some(lp), Some(input)) = (self.last_poll, self.last_input) else {
            return out;
        };
        for st in [&mut self.window, &mut self.web] {
            st.truncate_and_close(input);
            st.release(input, true, &mut out);
        }
        if let Some(o) = self.afk.take() {
            let away = matches!(
                o.data,
                EventData::Afk(AfkData {
                    status: AfkStatus::Afk
                })
            );
            // Away stays away until the last poll (or through a sleep);
            // active ends at last input, and a sleep after it is away.
            let mut evs = if away {
                vec![closed(o.start, away_until.unwrap_or(lp), o.data)]
            } else {
                vec![closed(o.start, input, o.data)]
            };
            if let (false, Some(until)) = (away, away_until) {
                evs.push(closed(
                    input,
                    until,
                    EventData::Afk(AfkData {
                        status: AfkStatus::Afk,
                    }),
                ));
            }
            out.extend(evs.into_iter().filter(|e| e.duration > 0.0));
        }
        self.last_poll = None;
        self.last_input = None;
        self.session_start = None;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 4, 17, 0, 0).unwrap()
    }

    fn w(app: &str, title: &str) -> Option<WindowData> {
        Some(WindowData {
            app: app.into(),
            title: title.into(),
        })
    }

    fn poll(sec: i64, idle: f64, window: Option<WindowData>) -> Poll {
        Poll {
            at: t0() + Duration::seconds(sec),
            idle_seconds: idle,
            window,
            web: None,
        }
    }

    fn windows(evs: &[LocalEvent]) -> Vec<(String, i64, f64)> {
        evs.iter()
            .filter_map(|e| match &e.data {
                EventData::Window(d) => Some((
                    d.app.clone(),
                    (e.timestamp - t0()).num_seconds(),
                    e.duration,
                )),
                _ => None,
            })
            .collect()
    }

    fn afks(evs: &[LocalEvent]) -> Vec<(AfkStatus, i64, f64)> {
        evs.iter()
            .filter_map(|e| match &e.data {
                EventData::Afk(d) => {
                    Some((d.status, (e.timestamp - t0()).num_seconds(), e.duration))
                }
                _ => None,
            })
            .collect()
    }

    /// Feed a script of (second, idle, window) polls, then close everything.
    fn run(script: &[(i64, f64, Option<WindowData>)]) -> Vec<LocalEvent> {
        let mut m = Merger::new(MergeConfig::default());
        let mut out = Vec::new();
        for (s, idle, win) in script {
            out.extend(m.on_poll(poll(*s, *idle, win.clone())));
        }
        out.extend(m.close_all());
        out
    }

    #[test]
    fn identical_polls_merge_into_one_event() {
        let script: Vec<_> = (0..=10).map(|s| (s, 0.0, w("Editor", "a.txt"))).collect();
        let out = run(&script);
        assert_eq!(windows(&out), vec![("Editor".into(), 0, 10.0)]);
        assert_eq!(afks(&out), vec![(AfkStatus::NotAfk, 0, 10.0)]);
    }

    #[test]
    fn switch_closes_event_at_switch_time() {
        let mut script: Vec<_> = (0..5).map(|s| (s, 0.0, w("Editor", "a"))).collect();
        script.extend((5..=8).map(|s| (s, 0.0, w("Browser", "b"))));
        let out = run(&script);
        assert_eq!(
            windows(&out),
            vec![("Editor".into(), 0, 5.0), ("Browser".into(), 5, 3.0)]
        );
    }

    #[test]
    fn title_change_is_a_new_event() {
        let out = run(&[
            (0, 0.0, w("Editor", "a")),
            (1, 0.0, w("Editor", "a")),
            (2, 0.0, w("Editor", "b")),
            (3, 0.0, w("Editor", "b")),
        ]);
        assert_eq!(windows(&out).len(), 2);
    }

    #[test]
    fn events_are_not_released_before_they_are_final() {
        let mut m = Merger::new(MergeConfig::default());
        for s in 0..5 {
            let out = m.on_poll(poll(s, 0.0, w("Editor", "a")));
            assert!(windows(&out).is_empty(), "open event must not be emitted");
        }
    }

    #[test]
    fn flicker_between_identical_events_is_dropped() {
        // Editor 0-10, Browser for a sub-second blip, Editor again. Polls at
        // half-second resolution to produce a 0.5 s event.
        let mut m = Merger::new(MergeConfig::default());
        let mut out = Vec::new();
        let at = |ms: i64| t0() + Duration::milliseconds(ms);
        for ms in (0..=10_000).step_by(500) {
            out.extend(m.on_poll(Poll {
                at: at(ms),
                idle_seconds: 0.0,
                window: w("Editor", "a"),
                web: None,
            }));
        }
        out.extend(m.on_poll(Poll {
            at: at(10_500),
            idle_seconds: 0.0,
            window: w("Browser", "b"),
            web: None,
        }));
        for ms in (11_000..=15_000).step_by(500) {
            out.extend(m.on_poll(Poll {
                at: at(ms),
                idle_seconds: 0.0,
                window: w("Editor", "a"),
                web: None,
            }));
        }
        out.extend(m.close_all());
        assert_eq!(windows(&out), vec![("Editor".into(), 0, 15.0)]);
    }

    #[test]
    fn short_switch_to_a_different_app_is_kept() {
        let mut m = Merger::new(MergeConfig::default());
        let mut out = Vec::new();
        let at = |ms: i64| t0() + Duration::milliseconds(ms);
        for ms in (0..=3_000).step_by(500) {
            out.extend(m.on_poll(Poll {
                at: at(ms),
                idle_seconds: 0.0,
                window: w("Editor", "a"),
                web: None,
            }));
        }
        out.extend(m.on_poll(Poll {
            at: at(3_500),
            idle_seconds: 0.0,
            window: w("Browser", "b"),
            web: None,
        }));
        for ms in (4_000..=6_000).step_by(500) {
            out.extend(m.on_poll(Poll {
                at: at(ms),
                idle_seconds: 0.0,
                window: w("Terminal", "c"),
                web: None,
            }));
        }
        out.extend(m.close_all());
        let apps: Vec<_> = windows(&out).into_iter().map(|(a, _, _)| a).collect();
        assert_eq!(apps, vec!["Editor", "Browser", "Terminal"]);
    }

    #[test]
    fn idle_closes_window_event_at_last_input() {
        // Active input until t=10, then no input. Threshold 180 s: at t=190
        // idle reaches 180 and the user becomes afk as of t=10.
        let mut script = Vec::new();
        for s in 0..=10 {
            script.push((s, 0.0, w("Editor", "a")));
        }
        for s in 11..=200 {
            script.push((s, (s - 10) as f64, w("Editor", "a")));
        }
        let out = run(&script);
        assert_eq!(windows(&out), vec![("Editor".into(), 0, 10.0)]);
        assert_eq!(
            afks(&out),
            vec![(AfkStatus::NotAfk, 0, 10.0), (AfkStatus::Afk, 10, 190.0)]
        );
    }

    #[test]
    fn window_switch_while_idle_is_truncated() {
        // A notification steals focus at t=60 while the user is already idle
        // since t=10. Nothing after t=10 may count as window activity.
        let mut script = Vec::new();
        for s in 0..=10 {
            script.push((s, 0.0, w("Editor", "a")));
        }
        for s in 11..=200 {
            let win = if s < 60 {
                w("Editor", "a")
            } else {
                w("Popup", "p")
            };
            script.push((s, (s - 10) as f64, win));
        }
        let out = run(&script);
        assert_eq!(windows(&out), vec![("Editor".into(), 0, 10.0)]);
    }

    #[test]
    fn return_from_afk_starts_new_events_at_first_input() {
        let mut script = Vec::new();
        for s in 0..=200 {
            script.push((s, s as f64, w("Editor", "a"))); // idle since t=0
        }
        // Input resumes at t=200.5 (seen at 201 with 0.5 s idle).
        for s in 201..=210 {
            script.push((s, if s == 201 { 0.5 } else { 0.0 }, w("Browser", "b")));
        }
        let out = run(&script);
        // Idle from the first poll: the only not-afk span starts at 200.5.
        let a = afks(&out);
        assert_eq!(a.len(), 2, "{a:?}");
        assert_eq!(a[0].0, AfkStatus::Afk);
        assert_eq!(a[1].0, AfkStatus::NotAfk);
        let win = windows(&out);
        assert_eq!(win.len(), 1);
        assert_eq!(win[0].0, "Browser");
        assert!(
            (win[0].2 - 9.5).abs() < 1e-9,
            "window starts at resume: {:?}",
            win
        );
    }

    #[test]
    fn sleep_gap_closes_events_at_last_poll() {
        let mut script: Vec<_> = (0..=5).map(|s| (s, 0.0, w("Editor", "a"))).collect();
        // Laptop sleeps for an hour; wakes on the same window.
        script.extend((3605..=3610).map(|s| (s, 0.0, w("Editor", "a"))));
        let out = run(&script);
        assert_eq!(
            windows(&out),
            vec![("Editor".into(), 0, 5.0), ("Editor".into(), 3605, 5.0)]
        );
        // The sleep itself is away time, as ActivityWatch records it
        // (Gate 1 run, 2027-01-01).
        let a = afks(&out);
        assert_eq!(
            a,
            vec![
                (AfkStatus::NotAfk, 0, 5.0),
                (AfkStatus::Afk, 5, 3600.0),
                (AfkStatus::NotAfk, 3605, 5.0)
            ]
        );
    }

    #[test]
    fn sleep_gap_away_starts_at_last_input() {
        // Reading for 30 s with no input, then the lid closes for 10 minutes.
        let mut script: Vec<_> = (0..=10).map(|s| (s, 0.0, w("Editor", "a"))).collect();
        script.extend((11..=40).map(|s| (s, (s - 10) as f64, w("Editor", "a"))));
        script.extend((640..=645).map(|s| (s, 0.0, w("Editor", "a"))));
        let out = run(&script);
        assert_eq!(
            afks(&out),
            vec![
                (AfkStatus::NotAfk, 0, 10.0),
                (AfkStatus::Afk, 10, 630.0),
                (AfkStatus::NotAfk, 640, 5.0)
            ]
        );
    }

    #[test]
    fn sleep_while_already_away_extends_the_away_event() {
        let mut script: Vec<_> = (0..=10).map(|s| (s, 0.0, w("Editor", "a"))).collect();
        // Away from second 10 (idle passes 180 s at second 190).
        script.extend((11..=200).map(|s| (s, (s - 10) as f64, w("Editor", "a"))));
        // Lid closes at 200, opens at 3600.
        script.extend((3600..=3605).map(|s| (s, 0.0, w("Editor", "a"))));
        let out = run(&script);
        assert_eq!(
            afks(&out),
            vec![
                (AfkStatus::NotAfk, 0, 10.0),
                (AfkStatus::Afk, 10, 3590.0),
                (AfkStatus::NotAfk, 3600, 5.0)
            ]
        );
    }

    #[test]
    fn short_stall_is_not_away() {
        let mut script: Vec<_> = (0..=5).map(|s| (s, 0.0, w("Editor", "a"))).collect();
        script.extend((9..=12).map(|s| (s, 0.0, w("Editor", "a"))));
        let out = run(&script);
        assert!(afks(&out).iter().all(|a| a.0 == AfkStatus::NotAfk));
    }

    #[test]
    fn close_all_at_counts_a_sleep_before_it_as_away() {
        let mut m = Merger::new(MergeConfig::default());
        for s in 0..=5 {
            m.on_poll(poll(s, 0.0, w("Editor", "a")));
        }
        let out = m.close_all_at(t0() + Duration::seconds(3600));
        assert!(afks(&out).contains(&(AfkStatus::Afk, 5, 3595.0)));

        // No gap before it: nothing extra.
        let mut m = Merger::new(MergeConfig::default());
        for s in 0..=5 {
            m.on_poll(poll(s, 0.0, w("Editor", "a")));
        }
        let out = m.close_all_at(t0() + Duration::seconds(6));
        assert_eq!(afks(&out), vec![(AfkStatus::NotAfk, 0, 5.0)]);
    }

    #[test]
    fn clock_moving_backwards_is_a_discontinuity() {
        let mut script: Vec<_> = (100..=105).map(|s| (s, 0.0, w("Editor", "a"))).collect();
        script.extend((0..=3).map(|s| (s, 0.0, w("Editor", "a"))));
        let out = run(&script);
        assert_eq!(windows(&out).len(), 2);
        assert!(out.iter().all(|e| e.duration >= 0.0));
        assert!(afks(&out).iter().all(|a| a.0 == AfkStatus::NotAfk));
    }

    #[test]
    fn close_all_ends_at_last_input_not_last_poll() {
        // Reading (no input) for 60 s, then the lid closes.
        let mut script: Vec<_> = (0..=10).map(|s| (s, 0.0, w("Editor", "a"))).collect();
        script.extend((11..=70).map(|s| (s, (s - 10) as f64, w("Editor", "a"))));
        let out = run(&script);
        assert_eq!(windows(&out), vec![("Editor".into(), 0, 10.0)]);
    }

    #[test]
    fn missing_window_closes_event() {
        let out = run(&[
            (0, 0.0, w("Editor", "a")),
            (1, 0.0, w("Editor", "a")),
            (2, 0.0, w("Editor", "a")),
            (3, 0.0, None),
            (4, 0.0, None),
            (5, 0.0, w("Editor", "a")),
            (6, 0.0, w("Editor", "a")),
        ]);
        assert_eq!(
            windows(&out),
            vec![("Editor".into(), 0, 3.0), ("Editor".into(), 5, 1.0)]
        );
    }

    fn web(url: &str) -> Option<WebData> {
        Some(WebData {
            url: url.into(),
            title: "t".into(),
            incognito: false,
            audible: false,
            tab_count: 1,
            browser: "chrome".into(),
        })
    }

    fn webs(evs: &[LocalEvent]) -> Vec<(String, i64, f64)> {
        let mut v: Vec<_> = evs
            .iter()
            .filter_map(|e| match &e.data {
                EventData::Web(d) => Some((
                    d.url.clone(),
                    (e.timestamp - t0()).num_seconds(),
                    e.duration,
                )),
                _ => None,
            })
            .collect();
        v.sort_by_key(|x| x.1);
        v
    }

    /// (second, idle, web) polls with Chrome in front, then close everything.
    fn run_web(script: &[(i64, f64, Option<WebData>)]) -> Vec<LocalEvent> {
        let mut m = Merger::new(MergeConfig::default());
        let mut out = Vec::new();
        for (s, idle, wb) in script {
            let mut p = poll(*s, *idle, w("Google Chrome", "t"));
            p.web = wb.clone();
            out.extend(m.on_poll(p));
        }
        out.extend(m.close_all());
        out
    }

    #[test]
    fn web_polls_merge_and_split_on_url_change() {
        let out = run_web(&[
            (0, 0.0, web("https://a.example/")),
            (1, 0.0, web("https://a.example/")),
            (2, 0.0, web("https://a.example/")),
            (3, 0.0, web("https://b.example/")),
            (4, 0.0, web("https://b.example/")),
            (5, 0.0, web("https://b.example/")),
        ]);
        assert_eq!(
            webs(&out),
            vec![
                ("https://a.example/".into(), 0, 3.0),
                ("https://b.example/".into(), 3, 2.0)
            ]
        );
        // The window stream is unaffected.
        assert_eq!(windows(&out), vec![("Google Chrome".into(), 0, 5.0)]);
    }

    #[test]
    fn web_event_ends_when_the_browser_leaves_the_front() {
        let out = run_web(&[
            (0, 0.0, web("https://a.example/")),
            (1, 0.0, web("https://a.example/")),
            (2, 0.0, web("https://a.example/")),
            (3, 0.0, None),
            (4, 0.0, None),
        ]);
        assert_eq!(webs(&out), vec![("https://a.example/".into(), 0, 3.0)]);
    }

    #[test]
    fn idle_closes_web_event_at_last_input() {
        let mut script = Vec::new();
        for s in 0..=200 {
            let idle = if s <= 10 { 0.0 } else { (s - 10) as f64 };
            script.push((s, idle, web("https://a.example/")));
        }
        let out = run_web(&script);
        assert_eq!(webs(&out), vec![("https://a.example/".into(), 0, 10.0)]);
    }

    #[test]
    fn sleep_gap_closes_web_event() {
        let out = run_web(&[
            (0, 0.0, web("https://a.example/")),
            (1, 0.0, web("https://a.example/")),
            (2, 0.0, web("https://a.example/")),
            (600, 0.0, web("https://a.example/")),
            (601, 0.0, web("https://a.example/")),
        ]);
        assert_eq!(
            webs(&out),
            vec![
                ("https://a.example/".into(), 0, 2.0),
                ("https://a.example/".into(), 600, 1.0)
            ]
        );
    }

    #[test]
    fn output_is_never_overlapping_within_window_stream() {
        // Pseudo-random synthetic switching, deterministic.
        let apps = ["A", "B", "C"];
        let mut seed: u64 = 42;
        let mut script = Vec::new();
        for s in 0..2000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let app = apps[((seed >> 33) % 3) as usize];
            let idle = if (500..800).contains(&s) {
                (s - 499) as f64
            } else {
                0.0
            };
            script.push((s, idle, w(app, "t")));
        }
        let out = run(&script);
        let mut win: Vec<_> = out
            .iter()
            .filter(|e| matches!(e.data, EventData::Window(_)))
            .collect();
        win.sort_by_key(|e| e.timestamp);
        for pair in win.windows(2) {
            assert!(pair[0].end() <= pair[1].timestamp, "{:?}", pair);
        }
        assert!(win.iter().all(|e| e.duration > 0.0));
    }
}
