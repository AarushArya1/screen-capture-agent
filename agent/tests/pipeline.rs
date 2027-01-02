//! End-to-end: scripted collectors → merger → policy filter → redactor →
//! SQLite buffer.
//! Synthetic data only.

use chrono::FixedOffset;
use chrono::{DateTime, Duration, TimeZone, Utc};
use orcapo_agent::buffer::Buffer;
use orcapo_agent::capture::{Capture, ERR_POLICY, ERR_REDACTION};
use orcapo_agent::collectors::idle::ScriptedIdleSource;
use orcapo_agent::collectors::window::ScriptedWindowSource;
use orcapo_agent::policy::{DeviceZone, Inactive, Policy};
use orcapo_agent::schema::{AfkStatus, Event, EventData, Identity, LocalEvent, WindowData};

type Cap = Capture<ScriptedWindowSource, ScriptedIdleSource>;

fn utc() -> DeviceZone {
    DeviceZone::Fixed(FixedOffset::east_opt(0).unwrap())
}

/// A capture loop on scripted sources, with work hours placed in UTC.
fn capture(
    windows: impl IntoIterator<Item = Option<WindowData>>,
    idle: impl IntoIterator<Item = f64>,
    policy: Policy,
    buffer: Buffer,
) -> Cap {
    Capture::new(
        ScriptedWindowSource::new(windows),
        ScriptedIdleSource::new(idle),
        Ok(policy),
        buffer,
    )
    .with_zone(utc())
}

fn stored(cap: &Cap) -> Vec<LocalEvent> {
    cap.buffer()
        .events_between(t0() - Duration::days(7), t0() + Duration::days(7))
        .unwrap()
}

/// Monday 2026-06-01 16:00 UTC: inside the default work hours.
fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 1, 16, 0, 0).unwrap()
}

fn win(app: &str, title: &str) -> Option<WindowData> {
    Some(WindowData {
        app: app.into(),
        title: title.into(),
    })
}

#[test]
fn scripted_session_is_merged_and_buffered() {
    // 60 s in an editor, 30 s in a browser, then 200 s with no input.
    let mut windows = Vec::new();
    let mut idle = Vec::new();
    for s in 0..290 {
        windows.push(if s < 60 {
            win("Synthetic Editor", "draft.md")
        } else {
            win("Synthetic Browser", "Docs")
        });
        idle.push(if s < 90 { 0.0 } else { (s - 89) as f64 });
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("buffer.sqlite3");
    let mut cap = capture(
        windows,
        idle,
        Policy::default(),
        Buffer::open(&path).unwrap(),
    );
    for s in 0..290 {
        cap.tick(t0() + Duration::seconds(s));
    }
    cap.shutdown(t0() + Duration::seconds(290));
    assert!(cap.status().error.is_none());

    let buffer = Buffer::open(&path).unwrap();
    let events = buffer
        .events_between(t0(), t0() + Duration::hours(1))
        .unwrap();
    let summary: Vec<(String, i64, f64)> = events
        .iter()
        .map(|e| {
            let label = match &e.data {
                EventData::Window(w) => w.app.clone(),
                EventData::Afk(a) if a.status == AfkStatus::Afk => "afk".into(),
                EventData::Afk(_) => "not-afk".into(),
                EventData::Web(_) => "web".into(),
                EventData::Pause(_) => "pause".into(),
            };
            (label, (e.timestamp - t0()).num_seconds(), e.duration)
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("not-afk".into(), 0, 89.0),
            ("Synthetic Editor".into(), 0, 60.0),
            ("Synthetic Browser".into(), 60, 29.0),
            ("afk".into(), 89, 200.0),
        ]
    );

    // Every stored event validates against the wire schema with UTC timestamps.
    let id = Identity {
        tenant_id: "tenant-test".into(),
        device_id: buffer.device_id().unwrap(),
        user_id: "u-test".into(),
    };
    for e in &events {
        let wire = Event::from_local(e, &id);
        wire.validate().unwrap();
        let json = serde_json::to_value(&wire).unwrap();
        assert!(json["timestamp"].as_str().unwrap().ends_with('Z'));
        assert!(e.redacted, "every stored event must have been redacted");
    }
}

#[test]
fn pause_records_nothing_until_resumed_then_stores_a_marker() {
    let mut cap = capture(
        [win("Synthetic Editor", "a")],
        [0.0],
        Policy::default(),
        Buffer::open_in_memory().unwrap(),
    );
    for s in 0..10 {
        cap.tick(t0() + Duration::seconds(s));
    }
    cap.pause(t0() + Duration::seconds(10));
    assert!(cap.status().paused);
    assert_eq!(cap.status().paused_until, None);
    let after_pause = cap.buffer().count().unwrap();
    for s in 10..100 {
        cap.tick(t0() + Duration::seconds(s));
    }
    assert_eq!(cap.buffer().count().unwrap(), after_pause);
    cap.resume(t0() + Duration::seconds(100));
    for s in 100..110 {
        cap.tick(t0() + Duration::seconds(s));
    }
    cap.shutdown(t0() + Duration::seconds(110));

    let evs = stored(&cap);
    let pauses: Vec<_> = evs
        .iter()
        .filter(|e| matches!(e.data, EventData::Pause(_)))
        .collect();
    assert_eq!(pauses.len(), 1);
    assert_eq!(pauses[0].timestamp, t0() + Duration::seconds(10));
    assert_eq!(pauses[0].duration, 90.0);
    assert!(pauses[0].redacted);
    assert!(evs
        .iter()
        .filter(|e| !matches!(e.data, EventData::Pause(_)))
        .all(|e| e.end() <= t0() + Duration::seconds(10)
            || e.timestamp >= t0() + Duration::seconds(100)));
}

#[test]
fn a_pause_ends_on_its_own_after_max_pause_minutes() {
    let policy = Policy {
        max_pause_minutes: Some(1),
        ..Policy::default()
    };
    let mut cap = capture(
        [win("Synthetic Editor", "a")],
        [0.0],
        policy,
        Buffer::open_in_memory().unwrap(),
    );
    cap.tick(t0());
    cap.pause(t0() + Duration::seconds(5));
    assert_eq!(
        cap.status().paused_until,
        Some(t0() + Duration::seconds(65))
    );
    cap.tick(t0() + Duration::seconds(64));
    assert!(cap.status().paused);
    cap.tick(t0() + Duration::seconds(66));
    assert!(!cap.status().paused);
    assert_eq!(cap.status().paused_until, None);

    let marker = stored(&cap)
        .into_iter()
        .find(|e| matches!(e.data, EventData::Pause(_)))
        .expect("pause marker stored");
    assert_eq!(
        (marker.timestamp, marker.duration),
        (t0() + Duration::seconds(5), 60.0)
    );
}

#[test]
fn shutdown_while_paused_stores_the_marker() {
    let mut cap = capture(
        [win("Synthetic Editor", "a")],
        [0.0],
        Policy::default(),
        Buffer::open_in_memory().unwrap(),
    );
    cap.pause(t0());
    cap.shutdown(t0() + Duration::seconds(30));
    let evs = stored(&cap);
    assert_eq!(evs.len(), 1);
    assert!(matches!(evs[0].data, EventData::Pause(_)));
    assert_eq!(evs[0].duration, 30.0);
}

#[test]
fn nothing_is_recorded_outside_work_hours() {
    // Monday 18:58:00 to 19:02:00 UTC, then Tuesday 08:00.
    let start = Utc.with_ymd_and_hms(2026, 6, 1, 18, 58, 0).unwrap();
    let mut cap = capture(
        [win("Synthetic Editor", "a")],
        [0.0],
        Policy::default(),
        Buffer::open_in_memory().unwrap(),
    );
    for s in 0..240 {
        cap.tick(start + Duration::seconds(s));
    }
    assert_eq!(cap.status().inactive, Some(Inactive::OutsideWorkHours));
    let evening = stored(&cap);
    assert!(!evening.is_empty());
    let seven_pm = Utc.with_ymd_and_hms(2026, 6, 1, 19, 0, 0).unwrap();
    assert!(evening.iter().all(|e| e.end() <= seven_pm));

    let morning = Utc.with_ymd_and_hms(2026, 6, 2, 8, 0, 0).unwrap();
    for s in 0..10 {
        cap.tick(morning + Duration::seconds(s));
    }
    assert_eq!(cap.status().inactive, None);
    cap.shutdown(morning + Duration::seconds(10));
    assert!(stored(&cap)
        .iter()
        .any(|e| e.timestamp >= morning && matches!(e.data, EventData::Window(_))));
}

fn afk_spans(evs: &[LocalEvent]) -> Vec<(AfkStatus, DateTime<Utc>, DateTime<Utc>)> {
    let mut v: Vec<_> = evs
        .iter()
        .filter_map(|e| match &e.data {
            EventData::Afk(a) => Some((a.status, e.timestamp, e.end())),
            _ => None,
        })
        .collect();
    v.sort_by_key(|x| x.1);
    v
}

#[test]
fn a_sleep_during_work_hours_is_stored_as_away() {
    let mut cap = capture(
        [win("Synthetic Editor", "a")],
        [0.0],
        Policy::default(),
        Buffer::open_in_memory().unwrap(),
    );
    for s in 0..60 {
        cap.tick(t0() + Duration::seconds(s));
    }
    // Lid closed for 20 minutes: no ticks.
    for s in 1260..1320 {
        cap.tick(t0() + Duration::seconds(s));
    }
    cap.shutdown(t0() + Duration::seconds(1320));
    let away: Vec<_> = afk_spans(&stored(&cap))
        .into_iter()
        .filter(|a| a.0 == AfkStatus::Afk)
        .collect();
    assert_eq!(
        away,
        vec![(
            AfkStatus::Afk,
            t0() + Duration::seconds(59),
            t0() + Duration::seconds(1260)
        )]
    );
}

#[test]
fn a_sleep_past_the_end_of_work_hours_is_away_until_then() {
    // Lid closes at 18:52 and opens at 21:52: away 18:52-19:00 only.
    let close = Utc.with_ymd_and_hms(2026, 6, 1, 18, 50, 0).unwrap();
    let mut cap = capture(
        [win("Synthetic Editor", "a")],
        [0.0],
        Policy::default(),
        Buffer::open_in_memory().unwrap(),
    );
    for s in 0..=120 {
        cap.tick(close + Duration::seconds(s));
    }
    let wake = Utc.with_ymd_and_hms(2026, 6, 1, 21, 52, 0).unwrap();
    for s in 0..5 {
        cap.tick(wake + Duration::seconds(s));
    }
    assert_eq!(cap.status().inactive, Some(Inactive::OutsideWorkHours));
    cap.shutdown(wake + Duration::seconds(5));
    let seven_pm = Utc.with_ymd_and_hms(2026, 6, 1, 19, 0, 0).unwrap();
    let evs = stored(&cap);
    assert!(evs.iter().all(|e| e.end() <= seven_pm));
    assert_eq!(
        afk_spans(&evs).last(),
        Some(&(AfkStatus::Afk, close + Duration::seconds(120), seven_pm))
    );
}

#[test]
fn nothing_is_recorded_when_capture_is_turned_off() {
    let policy = Policy {
        capture_enabled: false,
        ..Policy::default()
    };
    let mut cap = capture(
        [win("Synthetic Editor", "a")],
        [0.0],
        policy,
        Buffer::open_in_memory().unwrap(),
    );
    for s in 0..20 {
        cap.tick(t0() + Duration::seconds(s));
    }
    cap.pause(t0() + Duration::seconds(20));
    cap.shutdown(t0() + Duration::seconds(30));
    assert_eq!(cap.buffer().count().unwrap(), 0);
    assert_eq!(cap.status().inactive, Some(Inactive::DisabledByPolicy));
}

#[test]
fn the_policy_idle_threshold_is_used() {
    let policy = Policy {
        idle_threshold_seconds: 60,
        ..Policy::default()
    };
    // Input stops after 10 s.
    let idle: Vec<f64> = (0..100)
        .map(|s| if s < 10 { 0.0 } else { (s - 9) as f64 })
        .collect();
    let mut cap = capture(
        [win("Synthetic Editor", "a")],
        idle,
        policy,
        Buffer::open_in_memory().unwrap(),
    );
    for s in 0..100 {
        cap.tick(t0() + Duration::seconds(s));
    }
    cap.shutdown(t0() + Duration::seconds(100));
    let away = stored(&cap)
        .into_iter()
        .find(|e| matches!(&e.data, EventData::Afk(a) if a.status == AfkStatus::Afk))
        .expect("an away event");
    assert_eq!(away.timestamp, t0() + Duration::seconds(9));
}

#[test]
fn records_nothing_if_the_cached_policy_is_corrupt() {
    let mut cap = Capture::new(
        ScriptedWindowSource::new([win("Synthetic Editor", "a")]),
        ScriptedIdleSource::new([0.0]),
        Policy::from_json("{not json"),
        Buffer::open_in_memory().unwrap(),
    )
    .with_zone(utc());
    for s in 0..20 {
        cap.tick(t0() + Duration::seconds(s));
    }
    cap.pause(t0() + Duration::seconds(20));
    cap.shutdown(t0() + Duration::seconds(30));
    assert_eq!(cap.buffer().count().unwrap(), 0);
    assert_eq!(cap.status().error.as_deref(), Some(ERR_POLICY));
}

#[test]
fn only_redacted_data_reaches_the_buffer() {
    // 10 s each: a mail title with a planted email, a title-only app, a
    // blocked app, then a title with a planted phone number.
    let mut windows = Vec::new();
    for s in 0..40 {
        windows.push(match s / 10 {
            0 => win("Synthetic Mail", "Inbox (12) - planted.person@example.com"),
            1 => win("Messages", "Planted Contact Name"),
            2 => win("Synthetic Vault", "Planted vault entry"),
            _ => win("Synthetic Phone", "Call +1 415 555 0134"),
        });
    }
    let policy = Policy {
        blocked_apps: vec!["Synthetic Vault".into()],
        ..Policy::default()
    };
    let mut cap = capture(windows, [0.0], policy, Buffer::open_in_memory().unwrap());
    for s in 0..40 {
        cap.tick(t0() + Duration::seconds(s));
    }
    cap.shutdown(t0() + Duration::seconds(40));
    assert!(cap.status().error.is_none());

    let evs = cap
        .buffer()
        .events_between(t0(), t0() + Duration::hours(1))
        .unwrap();
    let windows: Vec<(String, String)> = evs
        .iter()
        .filter_map(|e| match &e.data {
            EventData::Window(w) => Some((w.app.clone(), w.title.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        windows,
        vec![
            ("Synthetic Mail".into(), "Inbox - <EMAIL>".into()),
            ("Messages".into(), "<REDACTED_TITLE>".into()),
            ("Synthetic Phone".into(), "Call <PHONE>".into()),
        ]
    );
    assert!(evs.iter().all(|e| e.redacted));
    let dump = format!("{evs:?}");
    for planted in ["planted.person", "Planted Contact", "Planted vault", "415"] {
        assert!(!dump.contains(planted), "{planted} reached the buffer");
    }
    let counts = cap.redaction_counts();
    use orcapo_agent::redact::Rule;
    assert_eq!(counts.get(Rule::BlockedApp), 1);
    assert_eq!(counts.get(Rule::TitleOnly), 1);
}

#[test]
fn records_nothing_if_the_redactor_is_unavailable() {
    // Built at run time so the deliberately invalid pattern is not linted.
    let pattern = String::from("(");
    let broken = regex::Regex::new(&pattern).unwrap_err();
    let mut cap = capture(
        [win("Synthetic Editor", "a")],
        [0.0],
        Policy::default(),
        Buffer::open_in_memory().unwrap(),
    )
    .with_redactor(Err(broken.into()));
    for s in 0..20 {
        cap.tick(t0() + Duration::seconds(s));
    }
    cap.pause(t0() + Duration::seconds(20));
    cap.shutdown(t0() + Duration::seconds(30));
    assert_eq!(cap.buffer().count().unwrap(), 0);
    assert_eq!(cap.status().error.as_deref(), Some(ERR_REDACTION));
}
