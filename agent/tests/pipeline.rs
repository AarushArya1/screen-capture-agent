//! End-to-end: scripted collectors → merger → redactor → SQLite buffer.
//! Synthetic data only.

use chrono::{DateTime, Duration, TimeZone, Utc};
use orcapo_agent::buffer::Buffer;
use orcapo_agent::capture::Capture;
use orcapo_agent::collectors::idle::ScriptedIdleSource;
use orcapo_agent::collectors::window::ScriptedWindowSource;
use orcapo_agent::merge::MergeConfig;
use orcapo_agent::redact::{RedactConfig, Redactor};
use orcapo_agent::schema::{AfkStatus, Event, EventData, Identity, WindowData};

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
    let mut cap = Capture::new(
        ScriptedWindowSource::new(windows),
        ScriptedIdleSource::new(idle),
        MergeConfig::default(),
        Redactor::new(&RedactConfig::default()),
        Buffer::open(&path).unwrap(),
    );
    for s in 0..290 {
        cap.tick(t0() + Duration::seconds(s));
    }
    cap.shutdown();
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
fn pause_records_nothing_until_resumed() {
    let mut cap = Capture::new(
        ScriptedWindowSource::new([win("Synthetic Editor", "a")]),
        ScriptedIdleSource::new([0.0]),
        MergeConfig::default(),
        Redactor::new(&RedactConfig::default()),
        Buffer::open_in_memory().unwrap(),
    );
    for s in 0..10 {
        cap.tick(t0() + Duration::seconds(s));
    }
    cap.pause();
    let after_pause = cap.buffer().count().unwrap();
    for s in 10..100 {
        cap.tick(t0() + Duration::seconds(s));
    }
    assert_eq!(cap.buffer().count().unwrap(), after_pause);
    cap.resume();
    for s in 100..110 {
        cap.tick(t0() + Duration::seconds(s));
    }
    cap.shutdown();
    let evs = cap
        .buffer()
        .events_between(t0(), t0() + Duration::hours(1))
        .unwrap();
    assert!(evs
        .iter()
        .all(|e| e.end() <= t0() + Duration::seconds(10)
            || e.timestamp >= t0() + Duration::seconds(100)));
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
    let cfg = RedactConfig {
        blocked_apps: vec!["Synthetic Vault".into()],
        ..RedactConfig::default()
    };
    let mut cap = Capture::new(
        ScriptedWindowSource::new(windows),
        ScriptedIdleSource::new([0.0]),
        MergeConfig::default(),
        Redactor::new(&cfg),
        Buffer::open_in_memory().unwrap(),
    );
    for s in 0..40 {
        cap.tick(t0() + Duration::seconds(s));
    }
    cap.shutdown();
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
    let mut cap = Capture::new(
        ScriptedWindowSource::new([win("Synthetic Editor", "a")]),
        ScriptedIdleSource::new([0.0]),
        MergeConfig::default(),
        Err(broken.into()),
        Buffer::open_in_memory().unwrap(),
    );
    for s in 0..20 {
        cap.tick(t0() + Duration::seconds(s));
    }
    cap.shutdown();
    assert_eq!(cap.buffer().count().unwrap(), 0);
    assert_eq!(
        cap.status().error.as_deref(),
        Some("Redaction unavailable; not recording")
    );
}
