//! Event schema (CAPTURE_AGENT_CONTEXT.md §6).
//!
//! Events have the same shape as ActivityWatch events (`timestamp`, `duration`,
//! `data`) plus tenant fields, so the existing reconstruction pipeline can read
//! them unchanged.

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Current wire schema version. Bump for any breaking change (§6.2).
pub const SCHEMA_VERSION: u32 = 1;

/// Agent version reported in every event and batch.
pub const AGENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Payload of an event; the variant decides the `source` field on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", content = "data", rename_all = "lowercase")]
pub enum EventData {
    Window(WindowData),
    Web(WebData),
    Afk(AfkData),
    /// The employee paused capture; timestamp and duration cover the pause.
    Pause(PauseData),
}

impl EventData {
    pub fn source(&self) -> Source {
        match self {
            EventData::Window(_) => Source::Window,
            EventData::Web(_) => Source::Web,
            EventData::Afk(_) => Source::Afk,
            EventData::Pause(_) => Source::Pause,
        }
    }

    /// The `data` object alone, as stored in the buffer.
    pub fn data_json(&self) -> serde_json::Value {
        match self {
            EventData::Window(d) => serde_json::to_value(d),
            EventData::Web(d) => serde_json::to_value(d),
            EventData::Afk(d) => serde_json::to_value(d),
            EventData::Pause(d) => serde_json::to_value(d),
        }
        .expect("event data always serializes")
    }

    /// Rebuild from a `source` string and its `data` object.
    pub fn from_parts(source: &str, data: serde_json::Value) -> Result<Self, SchemaError> {
        let obj = serde_json::json!({ "source": source, "data": data });
        serde_json::from_value(obj).map_err(|e| SchemaError::Invalid(e.to_string()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Window,
    Web,
    Afk,
    Pause,
}

impl Source {
    pub fn as_str(&self) -> &'static str {
        match self {
            Source::Window => "window",
            Source::Web => "web",
            Source::Afk => "afk",
            Source::Pause => "pause",
        }
    }
}

/// `source: "window"` — equivalent of `aw-watcher-window`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowData {
    pub app: String,
    pub title: String,
}

/// `source: "web"` — equivalent of `aw-watcher-web-chrome`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebData {
    pub url: String,
    pub title: String,
    pub incognito: bool,
    pub audible: bool,
    #[serde(rename = "tabCount")]
    pub tab_count: u32,
    pub browser: String,
}

/// `source: "afk"` — equivalent of `aw-watcher-afk`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AfkData {
    pub status: AfkStatus,
}

/// `source: "pause"` — no ActivityWatch equivalent. Carries no data (§7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PauseData {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AfkStatus {
    #[serde(rename = "afk")]
    Afk,
    #[serde(rename = "not-afk")]
    NotAfk,
}

/// An event as produced on the device, before tenant fields are attached.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalEvent {
    pub timestamp: DateTime<Utc>,
    /// Seconds, ≥ 0.
    pub duration: f64,
    pub data: EventData,
    /// True once the on-device redactor (§8.2) has run on this event.
    pub redacted: bool,
}

impl LocalEvent {
    pub fn end(&self) -> DateTime<Utc> {
        self.timestamp + chrono::Duration::milliseconds((self.duration * 1000.0).round() as i64)
    }
}

/// Identity attached to every uploaded event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub tenant_id: String,
    pub device_id: String,
    pub user_id: String,
}

/// One event on the wire (§6.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub schema_version: u32,
    pub tenant_id: String,
    pub device_id: String,
    pub user_id: String,
    #[serde(flatten)]
    pub data: EventData,
    #[serde(with = "utc_millis")]
    pub timestamp: DateTime<Utc>,
    pub duration: f64,
    pub redacted: bool,
    pub agent_version: String,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum SchemaError {
    #[error("invalid event: {0}")]
    Invalid(String),
}

impl Event {
    pub fn from_local(ev: &LocalEvent, id: &Identity) -> Self {
        Event {
            schema_version: SCHEMA_VERSION,
            tenant_id: id.tenant_id.clone(),
            device_id: id.device_id.clone(),
            user_id: id.user_id.clone(),
            data: ev.data.clone(),
            timestamp: ev.timestamp,
            duration: ev.duration,
            redacted: ev.redacted,
            agent_version: AGENT_VERSION.to_string(),
        }
    }

    /// Check the field rules in §6.2.
    pub fn validate(&self) -> Result<(), SchemaError> {
        let bad = |m: &str| Err(SchemaError::Invalid(m.to_string()));
        if self.schema_version != SCHEMA_VERSION {
            return bad("unsupported schema_version");
        }
        if self.tenant_id.is_empty() || self.device_id.is_empty() || self.user_id.is_empty() {
            return bad("tenant_id, device_id and user_id are required");
        }
        if !self.duration.is_finite() || self.duration < 0.0 {
            return bad("duration must be a finite number of seconds >= 0");
        }
        if self.agent_version.is_empty() {
            return bad("agent_version is required");
        }
        Ok(())
    }
}

/// Format a timestamp as UTC ISO 8601 with milliseconds and `Z` (§6.2).
pub fn format_ts(ts: &DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Parse a timestamp; only UTC (`Z`) timestamps are accepted.
pub fn parse_ts(s: &str) -> Result<DateTime<Utc>, SchemaError> {
    if !s.ends_with('Z') {
        return Err(SchemaError::Invalid(format!(
            "timestamp must be UTC with Z: {s}"
        )));
    }
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|e| SchemaError::Invalid(format!("bad timestamp {s}: {e}")))
}

mod utc_millis {
    use super::*;

    pub fn serialize<S: Serializer>(ts: &DateTime<Utc>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format_ts(ts))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<DateTime<Utc>, D::Error> {
        let s = String::deserialize(d)?;
        parse_ts(&s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn ident() -> Identity {
        Identity {
            tenant_id: "tenant-test".into(),
            device_id: "d-0000".into(),
            user_id: "u-0000".into(),
        }
    }

    fn window_event() -> LocalEvent {
        LocalEvent {
            timestamp: Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap()
                + chrono::Duration::milliseconds(6),
            duration: 22.0,
            data: EventData::Window(WindowData {
                app: "Synthetic Editor".into(),
                title: "notes.txt".into(),
            }),
            redacted: true,
        }
    }

    #[test]
    fn serializes_to_activitywatch_shape() {
        let ev = Event::from_local(&window_event(), &ident());
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["source"], "window");
        assert_eq!(v["timestamp"], "2026-01-02T03:04:05.006Z");
        assert_eq!(v["duration"], 22.0);
        assert_eq!(v["data"]["app"], "Synthetic Editor");
        assert_eq!(v["data"]["title"], "notes.txt");
        assert_eq!(v["schema_version"], 1);
        assert_eq!(v["redacted"], true);
    }

    #[test]
    fn roundtrips_all_sources() {
        let datas = [
            window_event().data,
            EventData::Web(WebData {
                url: "https://example.com/path".into(),
                title: "Example".into(),
                incognito: false,
                audible: true,
                tab_count: 3,
                browser: "chrome".into(),
            }),
            EventData::Afk(AfkData {
                status: AfkStatus::NotAfk,
            }),
            EventData::Pause(PauseData {}),
        ];
        for data in datas {
            let local = LocalEvent {
                data,
                ..window_event()
            };
            let ev = Event::from_local(&local, &ident());
            let s = serde_json::to_string(&ev).unwrap();
            let back: Event = serde_json::from_str(&s).unwrap();
            assert_eq!(back, ev);
            back.validate().unwrap();
        }
    }

    #[test]
    fn web_uses_camel_case_tab_count_and_afk_uses_dash() {
        let web = EventData::Web(WebData {
            url: "https://example.com/".into(),
            title: "t".into(),
            incognito: false,
            audible: false,
            tab_count: 2,
            browser: "edge".into(),
        });
        assert_eq!(web.data_json()["tabCount"], 2);
        let afk = EventData::Afk(AfkData {
            status: AfkStatus::NotAfk,
        });
        assert_eq!(afk.data_json()["status"], "not-afk");
    }

    #[test]
    fn rejects_non_utc_and_bad_durations() {
        assert!(parse_ts("2026-01-02T03:04:05.000-08:00").is_err());
        assert!(parse_ts("2026-01-02T03:04:05.000Z").is_ok());
        let mut ev = Event::from_local(&window_event(), &ident());
        ev.duration = -1.0;
        assert!(ev.validate().is_err());
        ev.duration = f64::NAN;
        assert!(ev.validate().is_err());
    }

    #[test]
    fn rejects_missing_ids_and_unknown_data_fields() {
        let mut ev = Event::from_local(&window_event(), &ident());
        ev.device_id.clear();
        assert!(ev.validate().is_err());
        let bad = serde_json::json!({"app": "x", "title": "y", "extra": 1});
        assert!(EventData::from_parts("window", bad).is_err());
    }

    #[test]
    fn data_parts_roundtrip() {
        let d = window_event().data;
        let back = EventData::from_parts(d.source().as_str(), d.data_json()).unwrap();
        assert_eq!(back, d);
    }

    #[test]
    fn pause_has_empty_data_and_rejects_fields() {
        let p = EventData::Pause(PauseData {});
        assert_eq!(p.source().as_str(), "pause");
        assert_eq!(p.data_json(), serde_json::json!({}));
        assert!(EventData::from_parts("pause", serde_json::json!({"reason": "x"})).is_err());
    }
}
