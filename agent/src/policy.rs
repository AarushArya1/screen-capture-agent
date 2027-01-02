//! Tenant policy (CAPTURE_AGENT_CONTEXT.md §7) and the policy filter (§5,
//! component 3).
//!
//! The policy is set by the client admin, served by the ingest API and
//! cached in the local buffer. Until the uploader fetches it, the cached copy
//! (or, if none was ever stored, the §7 defaults) is used. A cached copy that
//! can't be read fails closed: nothing is recorded (§12).
//!
//! The filter keeps only the parts of an event that fall inside work hours,
//! in the device's local time, and drops everything when the admin has
//! turned capture off. Blocked apps/domains and incognito are handled by the
//! redactor (§8.2 rules 1–2); pause is handled by the capture loop.

use chrono::{
    DateTime, Datelike, Duration, FixedOffset, Local, LocalResult, NaiveDateTime, NaiveTime,
    TimeZone, Utc, Weekday,
};
use serde::{Deserialize, Serialize};

use crate::buffer::Buffer;
use crate::merge::MergeConfig;
use crate::redact::RedactConfig;
use crate::schema::LocalEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Day {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl Day {
    fn of(w: Weekday) -> Day {
        match w {
            Weekday::Mon => Day::Mon,
            Weekday::Tue => Day::Tue,
            Weekday::Wed => Day::Wed,
            Weekday::Thu => Day::Thu,
            Weekday::Fri => Day::Fri,
            Weekday::Sat => Day::Sat,
            Weekday::Sun => Day::Sun,
        }
    }
}

/// Local-time recording window. `end` at or before `start` means the window
/// runs past midnight into the next day (`00:00`–`00:00` is the whole day).
/// `days` lists the days on which a window starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct WorkHours {
    pub days: Vec<Day>,
    pub start: String,
    pub end: String,
}

impl Default for WorkHours {
    fn default() -> Self {
        WorkHours {
            days: vec![Day::Mon, Day::Tue, Day::Wed, Day::Thu, Day::Fri],
            start: "08:00".into(),
            end: "19:00".into(),
        }
    }
}

/// The §7 policy. Field names, defaults and limits match the ingest API's
/// `Policy` model; unknown fields are rejected on both sides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Policy {
    pub policy_version: u32,
    pub capture_enabled: bool,
    pub work_hours: WorkHours,
    pub blocked_apps: Vec<String>,
    pub blocked_domains: Vec<String>,
    pub title_only_apps: Vec<String>,
    pub url_param_allowlist: Vec<String>,
    pub idle_threshold_seconds: u32,
    pub upload_interval_seconds: u32,
    /// A pause ends on its own after this many minutes; `None`: no limit.
    pub max_pause_minutes: Option<u32>,
}

impl Default for Policy {
    fn default() -> Self {
        let redact = RedactConfig::default();
        Policy {
            policy_version: 1,
            capture_enabled: true,
            work_hours: WorkHours::default(),
            blocked_apps: redact.blocked_apps,
            blocked_domains: redact.blocked_domains,
            title_only_apps: redact.title_only_apps,
            url_param_allowlist: redact.url_param_allowlist,
            idle_threshold_seconds: 180,
            upload_interval_seconds: 300,
            max_pause_minutes: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error("policy does not match the expected format: {0}")]
    Parse(String),
    #[error("invalid policy: {0}")]
    Invalid(&'static str),
    #[error("cannot read the cached policy: {0}")]
    Storage(String),
}

/// Why the agent is not recording even though it is running and not paused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inactive {
    OutsideWorkHours,
    DisabledByPolicy,
}

/// Strict `HH:MM`, 00:00–23:59.
fn hhmm(s: &str) -> Option<NaiveTime> {
    let b = s.as_bytes();
    if b.len() != 5 || b[2] != b':' || !s.is_char_boundary(2) {
        return None;
    }
    let h: u32 = s[..2].parse().ok()?;
    let m: u32 = s[3..].parse().ok()?;
    if !b[..2].iter().chain(&b[3..]).all(u8::is_ascii_digit) {
        return None;
    }
    NaiveTime::from_hms_opt(h, m, 0)
}

impl Policy {
    pub fn from_json(s: &str) -> Result<Self, PolicyError> {
        let p: Policy = serde_json::from_str(s).map_err(|e| PolicyError::Parse(e.to_string()))?;
        p.validate()?;
        Ok(p)
    }

    /// The same limits the ingest API enforces.
    pub fn validate(&self) -> Result<(), PolicyError> {
        let bad = |m| Err(PolicyError::Invalid(m));
        if self.policy_version < 1 {
            return bad("policy_version must be >= 1");
        }
        if hhmm(&self.work_hours.start).is_none() || hhmm(&self.work_hours.end).is_none() {
            return bad("work_hours start and end must be HH:MM");
        }
        if !(30..=3600).contains(&self.idle_threshold_seconds) {
            return bad("idle_threshold_seconds must be 30-3600");
        }
        if !(30..=86_400).contains(&self.upload_interval_seconds) {
            return bad("upload_interval_seconds must be 30-86400");
        }
        if self
            .max_pause_minutes
            .is_some_and(|m| !(1..=1440).contains(&m))
        {
            return bad("max_pause_minutes must be 1-1440");
        }
        Ok(())
    }

    pub fn redact_config(&self) -> RedactConfig {
        RedactConfig {
            blocked_apps: self.blocked_apps.clone(),
            blocked_domains: self.blocked_domains.clone(),
            title_only_apps: self.title_only_apps.clone(),
            url_param_allowlist: self.url_param_allowlist.clone(),
        }
    }

    pub fn merge_config(&self) -> MergeConfig {
        MergeConfig {
            idle_threshold_s: f64::from(self.idle_threshold_seconds),
            ..MergeConfig::default()
        }
    }

    pub fn max_pause(&self) -> Option<Duration> {
        self.max_pause_minutes
            .map(|m| Duration::minutes(i64::from(m)))
    }

    /// The parts of `[start, end)` that may be recorded, oldest first.
    pub fn allowed(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        zone: &DeviceZone,
    ) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
        let mut out: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::new();
        if !self.capture_enabled || start >= end {
            return out;
        }
        // Validated on load; if not, fail closed.
        let (Some(ws_t), Some(we_t)) = (hhmm(&self.work_hours.start), hhmm(&self.work_hours.end))
        else {
            return out;
        };
        let overnight = we_t <= ws_t;
        // A window that started the day before may still be open at `start`.
        let mut day = zone.naive_local(start).date() - Duration::days(1);
        let last = zone.naive_local(end).date();
        while day <= last {
            if self.work_hours.days.contains(&Day::of(day.weekday())) {
                let ws = zone.local_to_utc(day.and_time(ws_t));
                let end_day = if overnight {
                    day + Duration::days(1)
                } else {
                    day
                };
                let we = zone.local_to_utc(end_day.and_time(we_t));
                let (a, b) = (ws.max(start), we.min(end));
                if a < b {
                    match out.last_mut() {
                        Some(prev) if prev.1 >= a => prev.1 = prev.1.max(b),
                        _ => out.push((a, b)),
                    }
                }
            }
            day += Duration::days(1);
        }
        out
    }

    /// This policy with work hours widened to every hour of every day.
    /// Everything else still applies: capture off, pause, redaction, block
    /// lists. Only used by developer builds (`--features dev-all-hours`),
    /// so a Gate 1 day can run on a weekend or in the evening.
    pub fn recording_all_hours(mut self) -> Self {
        self.work_hours = WorkHours {
            days: vec![
                Day::Mon,
                Day::Tue,
                Day::Wed,
                Day::Thu,
                Day::Fri,
                Day::Sat,
                Day::Sun,
            ],
            start: "00:00".into(),
            end: "00:00".into(),
        };
        self
    }

    /// Whether recording is allowed at `at`.
    pub fn capturing_at(&self, at: DateTime<Utc>, zone: &DeviceZone) -> bool {
        !self
            .allowed(at, at + Duration::milliseconds(1), zone)
            .is_empty()
    }

    /// Why nothing is recorded at `at`, if so.
    pub fn inactive_at(&self, at: DateTime<Utc>, zone: &DeviceZone) -> Option<Inactive> {
        if !self.capture_enabled {
            Some(Inactive::DisabledByPolicy)
        } else if !self.capturing_at(at, zone) {
            Some(Inactive::OutsideWorkHours)
        } else {
            None
        }
    }

    /// The policy filter: the pieces of `ev` inside work hours. An event can
    /// come back shortened, split in two (e.g. an away period spanning two
    /// work days), or not at all.
    pub fn filter(&self, ev: LocalEvent, zone: &DeviceZone) -> Vec<LocalEvent> {
        if ev.duration <= 0.0 {
            return if self.capturing_at(ev.timestamp, zone) {
                vec![ev]
            } else {
                Vec::new()
            };
        }
        self.allowed(ev.timestamp, ev.end(), zone)
            .into_iter()
            .map(|(a, b)| LocalEvent {
                timestamp: a,
                duration: (b - a).num_milliseconds() as f64 / 1000.0,
                ..ev.clone()
            })
            .collect()
    }
}

/// The device's time zone, used to place work hours. `Local` follows the OS
/// setting, including daylight saving; `Fixed` is for tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceZone {
    Local,
    Fixed(FixedOffset),
}

impl DeviceZone {
    fn naive_local(&self, t: DateTime<Utc>) -> NaiveDateTime {
        match self {
            DeviceZone::Local => t.with_timezone(&Local).naive_local(),
            DeviceZone::Fixed(z) => t.with_timezone(z).naive_local(),
        }
    }

    /// Local wall-clock time to UTC. An ambiguous time (clocks going back)
    /// takes the earlier instant; a time skipped by clocks going forward
    /// moves to the first valid time after it.
    fn local_to_utc(&self, n: NaiveDateTime) -> DateTime<Utc> {
        fn resolve<Tz: TimeZone>(z: &Tz, n: NaiveDateTime) -> DateTime<Utc> {
            for step in 0..=8 {
                let t = n + Duration::minutes(15 * step);
                match z.from_local_datetime(&t) {
                    LocalResult::Single(x) | LocalResult::Ambiguous(x, _) => {
                        return x.with_timezone(&Utc)
                    }
                    LocalResult::None => continue,
                }
            }
            // No zone skips more than two hours; treat the time as UTC.
            Utc.from_utc_datetime(&n)
        }
        match self {
            DeviceZone::Local => resolve(&Local, n),
            DeviceZone::Fixed(z) => resolve(z, n),
        }
    }
}

const POLICY_KEY: &str = "policy";

/// The cached policy, or the §7 defaults if none was ever stored. A stored
/// policy that can't be read is an error: the caller must not record.
pub fn load_cached(buffer: &Buffer) -> Result<Policy, PolicyError> {
    match buffer
        .meta_value(POLICY_KEY)
        .map_err(|e| PolicyError::Storage(e.to_string()))?
    {
        None => Ok(Policy::default()),
        Some(json) => Policy::from_json(&json),
    }
}

/// Store a policy (from the ingest API) for offline use.
pub fn store_cached(buffer: &Buffer, policy: &Policy) -> Result<(), PolicyError> {
    policy.validate()?;
    let json = serde_json::to_string(policy).map_err(|e| PolicyError::Parse(e.to_string()))?;
    buffer
        .set_meta_value(POLICY_KEY, &json)
        .map_err(|e| PolicyError::Storage(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{AfkData, AfkStatus, EventData, PauseData};

    const UTC: DeviceZone = DeviceZone::Fixed(match FixedOffset::east_opt(0) {
        Some(z) => z,
        None => panic!(),
    });

    /// 2026-06-01 is a Monday.
    fn at(day: u32, h: u32, m: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 6, day, h, m, 0).unwrap()
    }

    fn policy(f: impl FnOnce(&mut Policy)) -> Policy {
        let mut p = Policy::default();
        f(&mut p);
        p.validate().unwrap();
        p
    }

    fn afk(start: DateTime<Utc>, end: DateTime<Utc>) -> LocalEvent {
        LocalEvent {
            timestamp: start,
            duration: (end - start).num_seconds() as f64,
            data: EventData::Afk(AfkData {
                status: AfkStatus::Afk,
            }),
            redacted: false,
        }
    }

    fn spans(evs: &[LocalEvent]) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
        evs.iter().map(|e| (e.timestamp, e.end())).collect()
    }

    #[test]
    fn defaults_match_section_7() {
        let p = Policy::from_json("{}").unwrap();
        assert_eq!(p, Policy::default());
        assert!(p.capture_enabled);
        assert_eq!(p.work_hours.start, "08:00");
        assert_eq!(p.work_hours.end, "19:00");
        assert_eq!(p.work_hours.days.len(), 5);
        assert!(p.blocked_apps.is_empty() && p.blocked_domains.is_empty());
        assert_eq!(p.title_only_apps, ["Messages", "WhatsApp", "Slack"]);
        assert_eq!(p.max_pause_minutes, None);
        assert_eq!(p.merge_config().idle_threshold_s, 180.0);
    }

    #[test]
    fn parses_the_section_7_example() {
        let p = Policy::from_json(
            r#"{
              "policy_version": 3,
              "capture_enabled": true,
              "work_hours": {"days": ["mon","tue","wed","thu","fri"], "start": "08:00", "end": "19:00"},
              "blocked_apps": ["1Password", "Signal"],
              "blocked_domains": ["*.bank.com", "mail.personal.example"],
              "title_only_apps": ["Messages", "WhatsApp", "Slack"],
              "url_param_allowlist": ["q", "keywords"],
              "idle_threshold_seconds": 180,
              "upload_interval_seconds": 300,
              "max_pause_minutes": 90
            }"#,
        )
        .unwrap();
        assert_eq!(p.policy_version, 3);
        assert_eq!(p.redact_config().blocked_apps, ["1Password", "Signal"]);
        assert_eq!(p.redact_config().url_param_allowlist, ["q", "keywords"]);
        assert_eq!(p.max_pause(), Some(Duration::minutes(90)));
    }

    #[test]
    fn rejects_unknown_fields_and_out_of_range_values() {
        for bad in [
            r#"{"surprise": 1}"#,
            r#"{"work_hours": {"start": "25:00"}}"#,
            r#"{"work_hours": {"end": "7:00"}}"#,
            r#"{"work_hours": {"days": ["monday"]}}"#,
            r#"{"idle_threshold_seconds": 5}"#,
            r#"{"upload_interval_seconds": 100000}"#,
            r#"{"max_pause_minutes": 0}"#,
            r#"{"max_pause_minutes": 1441}"#,
            r#"{"policy_version": 0}"#,
            "not json",
        ] {
            assert!(Policy::from_json(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn events_inside_work_hours_are_kept_whole() {
        let p = Policy::default();
        let ev = afk(at(1, 9, 0), at(1, 10, 0));
        assert_eq!(p.filter(ev.clone(), &UTC), vec![ev]);
    }

    #[test]
    fn events_outside_work_hours_are_dropped() {
        let p = Policy::default();
        assert!(p.filter(afk(at(1, 6, 0), at(1, 7, 0)), &UTC).is_empty());
        assert!(p.filter(afk(at(1, 20, 0), at(1, 21, 0)), &UTC).is_empty());
        // Saturday 6 June.
        assert!(p.filter(afk(at(6, 10, 0), at(6, 11, 0)), &UTC).is_empty());
    }

    #[test]
    fn events_crossing_a_boundary_are_clipped() {
        let p = Policy::default();
        assert_eq!(
            spans(&p.filter(afk(at(1, 7, 30), at(1, 8, 30)), &UTC)),
            [(at(1, 8, 0), at(1, 8, 30))]
        );
        assert_eq!(
            spans(&p.filter(afk(at(1, 18, 45), at(1, 19, 15)), &UTC)),
            [(at(1, 18, 45), at(1, 19, 0))]
        );
    }

    #[test]
    fn an_event_spanning_two_work_days_is_split() {
        let p = Policy::default();
        assert_eq!(
            spans(&p.filter(afk(at(1, 18, 0), at(2, 9, 0)), &UTC)),
            [(at(1, 18, 0), at(1, 19, 0)), (at(2, 8, 0), at(2, 9, 0))]
        );
    }

    #[test]
    fn work_hours_follow_the_device_time_zone() {
        // 08:00-19:00 at UTC-07:00 is 15:00-02:00 UTC.
        let pdt = DeviceZone::Fixed(FixedOffset::west_opt(7 * 3600).unwrap());
        let p = Policy::default();
        assert!(!p.capturing_at(at(1, 14, 59), &pdt));
        assert!(p.capturing_at(at(1, 15, 0), &pdt));
        assert!(p.capturing_at(at(2, 1, 59), &pdt));
        assert!(!p.capturing_at(at(2, 2, 0), &pdt));
    }

    #[test]
    fn overnight_and_all_day_windows() {
        let night = policy(|p| {
            p.work_hours.start = "22:00".into();
            p.work_hours.end = "06:00".into();
        });
        // Starts Monday 22:00, runs into Tuesday.
        assert!(night.capturing_at(at(1, 23, 0), &UTC));
        assert!(night.capturing_at(at(2, 5, 59), &UTC));
        assert!(!night.capturing_at(at(2, 6, 0), &UTC));
        // Friday's window runs into Saturday morning; none starts Saturday.
        assert!(night.capturing_at(at(6, 3, 0), &UTC));
        assert!(!night.capturing_at(at(6, 23, 0), &UTC));

        let always = policy(|p| {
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
        });
        // Back-to-back days join into one piece.
        assert_eq!(
            spans(&always.filter(afk(at(1, 12, 0), at(3, 12, 0)), &UTC)),
            [(at(1, 12, 0), at(3, 12, 0))]
        );
    }

    #[test]
    fn capture_disabled_drops_everything() {
        let p = policy(|p| p.capture_enabled = false);
        assert!(p.filter(afk(at(1, 9, 0), at(1, 10, 0)), &UTC).is_empty());
        assert_eq!(
            p.inactive_at(at(1, 9, 0), &UTC),
            Some(Inactive::DisabledByPolicy)
        );
        let d = Policy::default();
        assert_eq!(
            d.inactive_at(at(1, 7, 0), &UTC),
            Some(Inactive::OutsideWorkHours)
        );
        assert_eq!(d.inactive_at(at(1, 9, 0), &UTC), None);
    }

    #[test]
    fn zero_length_events_follow_their_instant() {
        let p = Policy::default();
        let mut ev = afk(at(1, 9, 0), at(1, 9, 0));
        ev.data = EventData::Pause(PauseData {});
        assert_eq!(p.filter(ev.clone(), &UTC).len(), 1);
        ev.timestamp = at(1, 20, 0);
        assert!(p.filter(ev, &UTC).is_empty());
    }

    #[test]
    fn cached_policy_round_trips_and_fails_closed_when_corrupt() {
        let b = Buffer::open_in_memory().unwrap();
        assert_eq!(load_cached(&b).unwrap(), Policy::default());
        let p = policy(|p| {
            p.blocked_apps = vec!["Synthetic Vault".into()];
            p.max_pause_minutes = Some(30);
        });
        store_cached(&b, &p).unwrap();
        assert_eq!(load_cached(&b).unwrap(), p);
        b.set_meta_value(POLICY_KEY, "{not json").unwrap();
        assert!(load_cached(&b).is_err());
    }

    #[test]
    fn recording_all_hours_covers_weekends_and_nights_only() {
        // 2027-01-02 is a Saturday.
        let sat = |h, m| Utc.with_ymd_and_hms(2027, 1, 2, h, m, 0).unwrap();
        let base = Policy::default();
        assert!(!base.capturing_at(sat(14, 0), &UTC));
        let dev = base.clone().recording_all_hours();
        dev.validate().unwrap();
        for (h, m) in [(0, 0), (3, 0), (14, 0), (19, 30), (23, 59)] {
            assert!(dev.capturing_at(sat(h, m), &UTC), "{h}:{m}");
        }
        // Only the work hours change.
        assert_eq!(
            Policy {
                work_hours: base.work_hours.clone(),
                ..dev.clone()
            },
            base
        );
        // Capture turned off by the organization still wins.
        let mut off = base.clone();
        off.capture_enabled = false;
        assert!(!off.recording_all_hours().capturing_at(sat(14, 0), &UTC));
    }
}
