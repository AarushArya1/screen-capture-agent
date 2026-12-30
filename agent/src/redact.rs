//! On-device redaction (CAPTURE_AGENT_CONTEXT.md §8.2, component 4).
//!
//! Every event passes through [`Redactor::redact`] after merging and before
//! it touches disk. The rules run in the order §8.2 lists them:
//!
//! 1. Incognito/private web events are dropped.
//! 2. Events from blocked apps or blocked domains are dropped.
//! 3. Titles of title-only apps are replaced with `<REDACTED_TITLE>`.
//! 4. URLs keep scheme, host and path. Credentials, the fragment and every
//!    query parameter not on the allow-list are removed. ID-like path
//!    segments become `<ID>`.
//! 5. Emails, phone numbers and long ID-like tokens in titles and URLs become
//!    `<EMAIL>`, `<PHONE>` and `<ID>`. Home-directory user names in paths
//!    (`/Users/<name>`, `/home/<name>`, `C:\Users\<name>`) become `<USER>`.
//! 6. Unread counters such as `Inbox (16,221)` are normalized to `Inbox`.
//!
//! The redactor fails closed: a URL that cannot be parsed can't be checked
//! against the blocked domains, so its event is dropped.
//!
//! Only counts per rule are kept, never the values (§8.2). All tests use
//! synthetic strings (§12).

use std::collections::BTreeMap;

use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use regex::{Captures, Regex};
use url::Url;

use crate::schema::{EventData, LocalEvent, WebData, WindowData};

pub const REDACTED_TITLE: &str = "<REDACTED_TITLE>";
pub const EMAIL: &str = "<EMAIL>";
pub const PHONE: &str = "<PHONE>";
pub const ID: &str = "<ID>";
pub const USER: &str = "<USER>";

/// Digit runs at least this long are treated as IDs.
const MIN_DIGIT_RUN: usize = 5;
/// Alphanumeric tokens at least this long that contain a digit are IDs.
const MIN_TOKEN_LEN: usize = 16;

/// The policy fields the redactor uses (§7). Defaults match "no policy
/// available": nothing blocked, the default title-only apps, and no query
/// parameters kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactConfig {
    pub blocked_apps: Vec<String>,
    /// Exact hosts (`mail.example.com`) or wildcards (`*.bank.com`, which
    /// also matches `bank.com` itself).
    pub blocked_domains: Vec<String>,
    pub title_only_apps: Vec<String>,
    pub url_param_allowlist: Vec<String>,
}

impl Default for RedactConfig {
    fn default() -> Self {
        RedactConfig {
            blocked_apps: Vec::new(),
            blocked_domains: Vec::new(),
            title_only_apps: vec!["Messages".into(), "WhatsApp".into(), "Slack".into()],
            url_param_allowlist: Vec::new(),
        }
    }
}

/// A redaction rule, for diagnostics counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Rule {
    Incognito,
    BlockedApp,
    BlockedDomain,
    UrlUnparseable,
    TitleOnly,
    UrlCredentials,
    UrlFragment,
    UrlQueryParam,
    UrlPathId,
    Email,
    Phone,
    Id,
    HomeUser,
    UnreadCounter,
}

impl Rule {
    pub fn as_str(&self) -> &'static str {
        match self {
            Rule::Incognito => "incognito",
            Rule::BlockedApp => "blocked_app",
            Rule::BlockedDomain => "blocked_domain",
            Rule::UrlUnparseable => "url_unparseable",
            Rule::TitleOnly => "title_only",
            Rule::UrlCredentials => "url_credentials",
            Rule::UrlFragment => "url_fragment",
            Rule::UrlQueryParam => "url_query_param",
            Rule::UrlPathId => "url_path_id",
            Rule::Email => "email",
            Rule::Phone => "phone",
            Rule::Id => "id",
            Rule::HomeUser => "home_user",
            Rule::UnreadCounter => "unread_counter",
        }
    }
}

/// How often each rule fired. Holds counts only, never values.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuleCounts(BTreeMap<Rule, u64>);

impl RuleCounts {
    pub fn get(&self, rule: Rule) -> u64 {
        self.0.get(&rule).copied().unwrap_or(0)
    }

    pub fn iter(&self) -> impl Iterator<Item = (Rule, u64)> + '_ {
        self.0.iter().map(|(r, n)| (*r, *n))
    }

    fn add(&mut self, rule: Rule) {
        *self.0.entry(rule).or_insert(0) += 1;
    }
}

/// Result of redacting one event.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The redacted event, with `redacted: true`.
    Keep(LocalEvent),
    /// The event must not be stored; the rule says why.
    Drop(Rule),
}

#[derive(Debug, thiserror::Error)]
pub enum RedactError {
    #[error("redaction pattern failed to compile: {0}")]
    Pattern(#[from] regex::Error),
}

struct Patterns {
    email: Regex,
    home_user: Regex,
    phone_plus: Regex,
    phone_paren: Regex,
    phone_groups: Regex,
    uuid: Regex,
    token: Regex,
    digit_run: Regex,
    counter: Regex,
    leading_counter: Regex,
}

impl Patterns {
    fn new() -> Result<Self, regex::Error> {
        Ok(Patterns {
            email: Regex::new(r"(?i)[a-z0-9._%+-]+@[a-z0-9-]+(?:\.[a-z0-9-]+)*\.[a-z]{2,}")?,
            home_user: Regex::new(r"(/Users/|/home/|\b[A-Za-z]:[\\/]Users[\\/])([^/\\\s]+)")?,
            phone_plus: Regex::new(r"\+\d{1,3}(?:[ .-]?\(?\d{1,5}\)?){1,6}")?,
            phone_paren: Regex::new(r"\(\d{3}\)[ .-]?\d{3}[ .-]?\d{4}")?,
            phone_groups: Regex::new(r"\d{1,5}(?:[ .-]\d{1,5}){1,5}")?,
            uuid: Regex::new(r"(?i)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")?,
            token: Regex::new(&format!("[A-Za-z0-9]{{{MIN_TOKEN_LEN},}}"))?,
            digit_run: Regex::new(&format!(r"\d{{{MIN_DIGIT_RUN},}}"))?,
            counter: Regex::new(r"\s*\(\d[\d,.]*\+?\)(\s|$)")?,
            leading_counter: Regex::new(r"^\(\d[\d,.]*\+?\)\s*")?,
        })
    }
}

/// Characters kept literally when re-encoding a redacted path segment.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'<')
    .remove(b'>')
    .remove(b'@')
    .remove(b':')
    .remove(b'!')
    .remove(b'$')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b'*')
    .remove(b',')
    .remove(b';');
/// Characters kept literally in query keys and values.
const QUERY: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'<')
    .remove(b'>');

enum DomainPattern {
    Exact(String),
    /// `*.bank.com` stored as `bank.com`.
    Suffix(String),
}

impl DomainPattern {
    fn parse(p: &str) -> Option<Self> {
        let p = p.trim().trim_end_matches('.').to_ascii_lowercase();
        if let Some(rest) = p.strip_prefix("*.") {
            (!rest.is_empty()).then(|| DomainPattern::Suffix(rest.to_string()))
        } else {
            (!p.is_empty()).then_some(DomainPattern::Exact(p))
        }
    }

    fn matches(&self, host: &str) -> bool {
        match self {
            DomainPattern::Exact(d) => host == d,
            DomainPattern::Suffix(d) => {
                host == d
                    || (host.len() > d.len()
                        && host.ends_with(d.as_str())
                        && host.as_bytes()[host.len() - d.len() - 1] == b'.')
            }
        }
    }
}

/// Lower-case, trim, and drop a Windows `.exe` suffix so policy app names
/// match what each platform reports.
fn normalize_app(app: &str) -> String {
    let a = app.trim().to_lowercase();
    a.strip_suffix(".exe").map(str::to_string).unwrap_or(a)
}

pub struct Redactor {
    re: Patterns,
    blocked_apps: Vec<String>,
    blocked_domains: Vec<DomainPattern>,
    title_only_apps: Vec<String>,
    url_param_allowlist: Vec<String>,
    counts: RuleCounts,
}

impl Redactor {
    pub fn new(cfg: &RedactConfig) -> Result<Self, RedactError> {
        Ok(Redactor {
            re: Patterns::new()?,
            blocked_apps: cfg.blocked_apps.iter().map(|a| normalize_app(a)).collect(),
            // An unusable pattern (e.g. "*.") is ignored rather than
            // matching everything; policy validation belongs to the policy
            // loader.
            blocked_domains: cfg
                .blocked_domains
                .iter()
                .filter_map(|d| DomainPattern::parse(d))
                .collect(),
            title_only_apps: cfg
                .title_only_apps
                .iter()
                .map(|a| normalize_app(a))
                .collect(),
            url_param_allowlist: cfg
                .url_param_allowlist
                .iter()
                .map(|k| k.trim().to_ascii_lowercase())
                .collect(),
            counts: RuleCounts::default(),
        })
    }

    /// Counts per rule since this redactor was created.
    pub fn counts(&self) -> &RuleCounts {
        &self.counts
    }

    /// Apply §8.2 to one event.
    pub fn redact(&mut self, ev: LocalEvent) -> Outcome {
        let data = match ev.data {
            EventData::Window(w) => match self.window(w) {
                Ok(w) => EventData::Window(w),
                Err(rule) => return self.drop(rule),
            },
            EventData::Web(w) => match self.web(w) {
                Ok(w) => EventData::Web(w),
                Err(rule) => return self.drop(rule),
            },
            // No titles or URLs to redact.
            other @ (EventData::Afk(_) | EventData::Pause(_)) => other,
        };
        Outcome::Keep(LocalEvent {
            data,
            redacted: true,
            ..ev
        })
    }

    fn drop(&mut self, rule: Rule) -> Outcome {
        self.counts.add(rule);
        Outcome::Drop(rule)
    }

    fn window(&mut self, w: WindowData) -> Result<WindowData, Rule> {
        let app = normalize_app(&w.app);
        if self.blocked_apps.contains(&app) {
            return Err(Rule::BlockedApp);
        }
        let title = if self.title_only_apps.contains(&app) {
            if w.title.is_empty() {
                // Empty means "no permission" and must stay distinguishable.
                String::new()
            } else {
                self.counts.add(Rule::TitleOnly);
                REDACTED_TITLE.to_string()
            }
        } else {
            self.title(&w.title)
        };
        Ok(WindowData { app: w.app, title })
    }

    fn web(&mut self, w: WebData) -> Result<WebData, Rule> {
        if w.incognito {
            return Err(Rule::Incognito);
        }
        let url = Url::parse(w.url.trim()).map_err(|_| Rule::UrlUnparseable)?;
        if let Some(host) = url.host_str() {
            let host = host.trim_end_matches('.');
            if self.blocked_domains.iter().any(|d| d.matches(host)) {
                return Err(Rule::BlockedDomain);
            }
        }
        Ok(WebData {
            url: self.url(&url),
            title: self.title(&w.title),
            ..w
        })
    }

    /// Rules 5 and 6 for a window or tab title.
    pub fn title(&mut self, s: &str) -> String {
        let s = sensitive(&self.re, &mut self.counts, s);
        counters(&self.re, &mut self.counts, &s)
    }

    /// Rule 4 (and 5 inside it) for a parsed URL.
    fn url(&mut self, url: &Url) -> String {
        if !url.username().is_empty() || url.password().is_some() {
            self.counts.add(Rule::UrlCredentials);
        }
        if url.fragment().is_some() {
            self.counts.add(Rule::UrlFragment);
        }
        let scheme = url.scheme();

        if url.cannot_be_a_base() {
            // mailto:, data:, javascript:, about: ... The opaque part of
            // data: and javascript: is content, not an address, so drop it.
            if url.query().is_some() {
                self.counts.add(Rule::UrlQueryParam);
            }
            return match scheme {
                "data" | "javascript" => format!("{scheme}:"),
                _ => {
                    let body = percent_decode_str(url.path()).decode_utf8_lossy();
                    format!("{scheme}:{}", sensitive(&self.re, &mut self.counts, &body))
                }
            };
        }

        let mut out = format!("{scheme}://");
        if let Some(host) = url.host_str() {
            out.push_str(host);
        }
        if let Some(port) = url.port() {
            out.push_str(&format!(":{port}"));
        }

        let segments: Vec<&str> = url.path().split('/').skip(1).collect();
        // file:///Users/<name>/..., file:///home/<name>/...,
        // file:///C:/Users/<name>/...
        let user_at = if scheme == "file" {
            let drive = segments
                .first()
                .is_some_and(|s| s.len() == 2 && s.ends_with(':'));
            let base = usize::from(drive);
            segments
                .get(base)
                .filter(|s| **s == "Users" || **s == "home")
                .map(|_| base + 1)
        } else {
            None
        };
        for (i, seg) in segments.iter().enumerate() {
            out.push('/');
            if Some(i) == user_at && !seg.is_empty() && *seg != "Shared" && *seg != "Public" {
                self.counts.add(Rule::HomeUser);
                out.push_str(USER);
                continue;
            }
            out.push_str(&self.segment(seg));
        }

        if let Some(q) = url.query() {
            let mut kept = Vec::new();
            for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
                if self
                    .url_param_allowlist
                    .contains(&k.trim().to_ascii_lowercase())
                {
                    let k = sensitive(&self.re, &mut self.counts, &k);
                    let v = sensitive(&self.re, &mut self.counts, &v);
                    kept.push(format!(
                        "{}={}",
                        utf8_percent_encode(&k, QUERY),
                        utf8_percent_encode(&v, QUERY)
                    ));
                } else {
                    self.counts.add(Rule::UrlQueryParam);
                }
            }
            if !kept.is_empty() {
                out.push('?');
                out.push_str(&kept.join("&"));
            }
        }
        out
    }

    /// One raw (percent-encoded) path segment.
    fn segment(&mut self, raw: &str) -> String {
        let decoded = percent_decode_str(raw).decode_utf8_lossy();
        if is_id_like(&self.re, &decoded) {
            self.counts.add(Rule::UrlPathId);
            return ID.to_string();
        }
        let redacted = sensitive(&self.re, &mut self.counts, &decoded);
        if redacted == decoded {
            // The URL parser percent-encodes `<` and `>`; show placeholders
            // from an earlier pass literally so redaction is idempotent.
            let mut raw = raw.to_string();
            for p in [EMAIL, PHONE, ID, USER] {
                let enc = format!("%3C{}%3E", &p[1..p.len() - 1]);
                raw = raw.replace(&enc, p);
            }
            raw
        } else {
            utf8_percent_encode(&redacted, SEGMENT).to_string()
        }
    }
}

/// Whole-string ID check for a URL path segment (rule 4).
fn is_id_like(re: &Patterns, s: &str) -> bool {
    let whole = |r: &Regex| {
        r.find(s)
            .is_some_and(|m| m.start() == 0 && m.end() == s.len())
    };
    whole(&re.uuid)
        || whole(&re.digit_run)
        || (whole(&re.token) && s.bytes().any(|b| b.is_ascii_digit()))
}

/// True if the characters either side of `start..end` are not alphanumeric.
fn bounded(s: &str, start: usize, end: usize) -> bool {
    let before = s[..start].chars().next_back();
    let after = s[end..].chars().next();
    !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
}

fn digits(s: &str) -> usize {
    s.bytes().filter(u8::is_ascii_digit).count()
}

/// Replace every match of `re` for which `pick` returns a placeholder.
fn replace(
    re: &Regex,
    s: &str,
    counts: &mut RuleCounts,
    mut pick: impl FnMut(&str, usize, usize) -> Option<(Rule, &'static str)>,
) -> String {
    re.replace_all(s, |c: &Captures<'_>| {
        let m = c.get(0).expect("group 0 always matches");
        match pick(m.as_str(), m.start(), m.end()) {
            Some((rule, placeholder)) => {
                counts.add(rule);
                placeholder.to_string()
            }
            None => m.as_str().to_string(),
        }
    })
    .into_owned()
}

/// Like [`replace`], but when a match is rejected, retry shorter prefixes
/// that end before a separator. The digit patterns are greedy and Rust's
/// regex has no lookahead, so `555-0134 3rd` first matches `555-0134 3`,
/// which fails the boundary check; the retry finds `555-0134`.
fn replace_backoff(
    re: &Regex,
    s: &str,
    counts: &mut RuleCounts,
    pick: impl Fn(&str) -> Option<(Rule, &'static str)>,
) -> String {
    let is_sep = |c: char| matches!(c, ' ' | '.' | '-' | '(' | ')');
    let mut out = String::with_capacity(s.len());
    let mut pos = 0;
    while let Some(m) = re.find_at(s, pos) {
        let a = m.start();
        // Candidate ends: the full match, then each separator inside it.
        let mut ends: Vec<usize> = m
            .as_str()
            .char_indices()
            .filter(|(_, c)| is_sep(*c))
            .map(|(i, _)| a + i)
            .collect();
        ends.push(m.end());
        let hit = ends.iter().rev().find_map(|&e| {
            let cand = s[a..e].trim_end_matches(is_sep);
            let e = a + cand.len();
            (e > a && bounded(s, a, e))
                .then(|| pick(cand))
                .flatten()
                .map(|r| (e, r))
        });
        match hit {
            Some((e, (rule, placeholder))) => {
                out.push_str(&s[pos..a]);
                out.push_str(placeholder);
                counts.add(rule);
                pos = e;
            }
            None => {
                // Keep the first character and rescan from the next one, so
                // a match starting inside this one can still be found.
                let next = a + s[a..].chars().next().map_or(1, char::len_utf8);
                out.push_str(&s[pos..next]);
                pos = next;
            }
        }
        if pos >= s.len() {
            break;
        }
    }
    out.push_str(&s[pos.min(s.len())..]);
    out
}

/// Rule 5: emails, home-directory user names, phone numbers, then IDs.
/// Placeholders contain no digits or `@`, so later steps never re-match them
/// and running this twice changes nothing.
fn sensitive(re: &Patterns, counts: &mut RuleCounts, s: &str) -> String {
    let s = replace(&re.email, s, counts, |_, _, _| Some((Rule::Email, EMAIL)));

    let s = re
        .home_user
        .replace_all(&s, |c: &Captures<'_>| {
            let name = &c[2];
            if name == "Shared" || name == "Public" || name == USER {
                c[0].to_string()
            } else {
                counts.add(Rule::HomeUser);
                format!("{}{USER}", &c[1])
            }
        })
        .into_owned();

    let s = replace_backoff(&re.phone_plus, &s, counts, |m| {
        (8..=15)
            .contains(&digits(m))
            .then_some((Rule::Phone, PHONE))
    });
    let s = replace_backoff(&re.phone_paren, &s, counts, |m| {
        (digits(m) == 10).then_some((Rule::Phone, PHONE))
    });
    let s = replace_backoff(&re.phone_groups, &s, counts, |m| {
        let groups: Vec<&str> = m.split([' ', '.', '-']).collect();
        let n = digits(m);
        if groups.len() < 2 || groups.iter().any(|g| g.is_empty()) {
            return None;
        }
        if groups.len() == 2 {
            // 555-0134 style local numbers only; leave 2024-2025 alone.
            let local = groups[0].len() == 3 && groups[1].len() == 4 && !m.contains(' ');
            return local.then_some((Rule::Phone, PHONE));
        }
        let dotted_quad =
            groups.len() == 4 && !m.contains([' ', '-']) && groups.iter().all(|g| g.len() <= 3);
        if dotted_quad {
            Some((Rule::Id, ID))
        } else if (9..=15).contains(&n) {
            Some((Rule::Phone, PHONE))
        } else if (16..=19).contains(&n) {
            // Card-number-shaped groups.
            Some((Rule::Id, ID))
        } else {
            None
        }
    });

    let s = replace(&re.uuid, &s, counts, |_, _, _| Some((Rule::Id, ID)));
    let s = replace(&re.token, &s, counts, |m, _, _| {
        m.bytes()
            .any(|b| b.is_ascii_digit())
            .then_some((Rule::Id, ID))
    });
    replace(&re.digit_run, &s, counts, |_, _, _| Some((Rule::Id, ID)))
}

/// Rule 6: `Inbox (16,221) - Mail` → `Inbox - Mail`, `(3) Video` → `Video`.
/// A counter must be followed by whitespace or the end, so file names like
/// `report (2).pdf` keep their number.
fn counters(re: &Patterns, counts: &mut RuleCounts, s: &str) -> String {
    let s = re
        .leading_counter
        .replace(s, |_: &Captures<'_>| {
            counts.add(Rule::UnreadCounter);
            String::new()
        })
        .into_owned();
    re.counter
        .replace_all(&s, |c: &Captures<'_>| {
            counts.add(Rule::UnreadCounter);
            c[1].to_string()
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{AfkData, AfkStatus};
    use chrono::{TimeZone, Utc};

    fn redactor() -> Redactor {
        Redactor::new(&RedactConfig::default()).unwrap()
    }

    fn cfg_redactor(f: impl FnOnce(&mut RedactConfig)) -> Redactor {
        let mut cfg = RedactConfig::default();
        f(&mut cfg);
        Redactor::new(&cfg).unwrap()
    }

    fn event(data: EventData) -> LocalEvent {
        LocalEvent {
            timestamp: Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap(),
            duration: 10.0,
            data,
            redacted: false,
        }
    }

    fn window(app: &str, title: &str) -> LocalEvent {
        event(EventData::Window(WindowData {
            app: app.into(),
            title: title.into(),
        }))
    }

    fn web(url: &str, title: &str, incognito: bool) -> LocalEvent {
        event(EventData::Web(WebData {
            url: url.into(),
            title: title.into(),
            incognito,
            audible: false,
            tab_count: 4,
            browser: "chrome".into(),
        }))
    }

    fn kept(o: Outcome) -> LocalEvent {
        match o {
            Outcome::Keep(e) => e,
            Outcome::Drop(r) => panic!("unexpected drop: {r:?}"),
        }
    }

    fn title_of(o: Outcome) -> String {
        match kept(o).data {
            EventData::Window(w) => w.title,
            EventData::Web(w) => w.title,
            other => panic!("no title in {other:?}"),
        }
    }

    fn url_of(o: Outcome) -> String {
        match kept(o).data {
            EventData::Web(w) => w.url,
            other => panic!("no url in {other:?}"),
        }
    }

    fn url(r: &mut Redactor, u: &str) -> String {
        url_of(r.redact(web(u, "t", false)))
    }

    fn title(r: &mut Redactor, t: &str) -> String {
        title_of(r.redact(window("Synthetic Editor", t)))
    }

    // Rule 1
    #[test]
    fn incognito_web_events_are_dropped() {
        let mut r = redactor();
        let o = r.redact(web("https://example.com/", "Private page", true));
        assert_eq!(o, Outcome::Drop(Rule::Incognito));
        assert_eq!(r.counts().get(Rule::Incognito), 1);
    }

    // Rule 2
    #[test]
    fn blocked_apps_are_dropped_case_insensitively_and_without_exe() {
        let mut r = cfg_redactor(|c| c.blocked_apps = vec!["1Password".into()]);
        for app in ["1Password", "1password", " 1Password ", "1Password.exe"] {
            assert_eq!(
                r.redact(window(app, "Vault")),
                Outcome::Drop(Rule::BlockedApp)
            );
        }
        assert!(matches!(
            r.redact(window("Synthetic Editor", "Vault")),
            Outcome::Keep(_)
        ));
        assert_eq!(r.counts().get(Rule::BlockedApp), 4);
    }

    #[test]
    fn blocked_domains_match_exact_hosts_and_wildcards() {
        let mut r = cfg_redactor(|c| {
            c.blocked_domains = vec!["*.bank.example".into(), "mail.personal.example".into()]
        });
        for u in [
            "https://bank.example/",
            "https://www.bank.example/login",
            "https://a.b.BANK.example./x",
            "https://mail.personal.example/inbox",
        ] {
            assert_eq!(
                r.redact(web(u, "t", false)),
                Outcome::Drop(Rule::BlockedDomain),
                "{u}"
            );
        }
        for u in [
            "https://notbank.example/",
            "https://personal.example/",
            "https://other.mail.personal.example/",
        ] {
            assert!(
                matches!(r.redact(web(u, "t", false)), Outcome::Keep(_)),
                "{u}"
            );
        }
    }

    #[test]
    fn unparseable_urls_are_dropped_fail_closed() {
        let mut r = redactor();
        for u in ["not a url", "", "http://[::1"] {
            assert_eq!(
                r.redact(web(u, "t", false)),
                Outcome::Drop(Rule::UrlUnparseable)
            );
        }
    }

    // Rule 3
    #[test]
    fn title_only_apps_keep_app_and_replace_title() {
        let mut r = redactor();
        let e = kept(r.redact(window("Messages", "Synthetic Person")));
        assert_eq!(
            e.data,
            EventData::Window(WindowData {
                app: "Messages".into(),
                title: REDACTED_TITLE.into()
            })
        );
        assert_eq!(title(&mut r, "x"), "x");
        assert_eq!(
            title_of(r.redact(window("slack", "general"))),
            REDACTED_TITLE
        );
        // Empty stays empty so a missing permission is still visible.
        assert_eq!(title_of(r.redact(window("WhatsApp", ""))), "");
        assert_eq!(r.counts().get(Rule::TitleOnly), 2);
    }

    // Rule 4
    #[test]
    fn urls_keep_scheme_host_and_path_and_drop_fragment_and_query() {
        let mut r = redactor();
        assert_eq!(
            url(
                &mut r,
                "https://docs.example.com/guide/intro?utm_source=x&ref=y#section-2"
            ),
            "https://docs.example.com/guide/intro"
        );
        assert_eq!(r.counts().get(Rule::UrlFragment), 1);
        assert_eq!(r.counts().get(Rule::UrlQueryParam), 2);
        assert_eq!(
            url(&mut r, "http://localhost:8080/"),
            "http://localhost:8080/"
        );
    }

    #[test]
    fn urls_keep_only_allow_listed_params_and_redact_their_values() {
        let mut r = cfg_redactor(|c| c.url_param_allowlist = vec!["q".into()]);
        assert_eq!(
            url(&mut r, "https://search.example/s?q=rust+regex&session=abc"),
            "https://search.example/s?q=rust%20regex"
        );
        assert_eq!(
            url(&mut r, "https://search.example/s?Q=jo.smith%40example.com"),
            "https://search.example/s?Q=<EMAIL>"
        );
    }

    #[test]
    fn urls_drop_credentials() {
        let mut r = redactor();
        assert_eq!(
            url(&mut r, "https://user:secret@host.example/a"),
            "https://host.example/a"
        );
        assert_eq!(r.counts().get(Rule::UrlCredentials), 1);
    }

    #[test]
    fn id_like_path_segments_become_id() {
        let mut r = redactor();
        assert_eq!(
            url(
                &mut r,
                "https://shop.example/orders/3f2b8c1e-9a4d-4e6f-b1c2-7d8e9f0a1b2c/track"
            ),
            "https://shop.example/orders/<ID>/track"
        );
        assert_eq!(
            url(&mut r, "https://app.example/c/0a1b2c3d4e5f60718293a4b5/x"),
            "https://app.example/c/<ID>/x"
        );
        assert_eq!(
            url(&mut r, "https://app.example/t/Zq8LmN2pR7sT4vW9xY/"),
            "https://app.example/t/<ID>/"
        );
        assert_eq!(
            url(&mut r, "https://app.example/invoice/48213"),
            "https://app.example/invoice/<ID>"
        );
        // Short numbers, years, and long words without digits stay.
        assert_eq!(
            url(
                &mut r,
                "https://blog.example/2026/12/internationalization-guide"
            ),
            "https://blog.example/2026/12/internationalization-guide"
        );
        assert_eq!(r.counts().get(Rule::UrlPathId), 4);
    }

    #[test]
    fn non_hierarchical_urls() {
        let mut r = redactor();
        assert_eq!(
            url(&mut r, "mailto:jo.smith@example.com?subject=hi"),
            "mailto:<EMAIL>"
        );
        assert_eq!(url(&mut r, "data:text/plain;base64,SGVsbG8="), "data:");
        assert_eq!(url(&mut r, "about:blank"), "about:blank");
    }

    #[test]
    fn file_urls_hide_the_home_directory_user() {
        let mut r = redactor();
        assert_eq!(
            url(&mut r, "file:///Users/jsynthetic/Documents/plan.txt"),
            "file:///Users/<USER>/Documents/plan.txt"
        );
        assert_eq!(
            url(&mut r, "file:///C:/Users/jsynthetic/notes.txt"),
            "file:///C:/Users/<USER>/notes.txt"
        );
        assert_eq!(
            url(&mut r, "file:///home/jsynthetic/a"),
            "file:///home/<USER>/a"
        );
        assert_eq!(
            url(&mut r, "file:///Users/Shared/a"),
            "file:///Users/Shared/a"
        );
        assert_eq!(r.counts().get(Rule::HomeUser), 3);
    }

    // Rule 5
    #[test]
    fn emails_in_titles_and_url_paths() {
        let mut r = redactor();
        assert_eq!(
            title(&mut r, "Inbox - jo.smith+work@mail.example.co.uk - Mail"),
            "Inbox - <EMAIL> - Mail"
        );
        assert_eq!(
            url(
                &mut r,
                "https://mail.example/u/jo.smith%40example.com/inbox"
            ),
            "https://mail.example/u/<EMAIL>/inbox"
        );
        assert_eq!(r.counts().get(Rule::Email), 2);
    }

    #[test]
    fn phone_numbers_in_common_formats() {
        let mut r = redactor();
        for p in [
            "+1 415 555 0134",
            "+1 (415) 555-0134",
            "+14155550134",
            "+44 20 7946 0958",
            "(415) 555-0134",
            "(415)555-0134",
            "415-555-0134",
            "415.555.0134",
            "020 7946 0958",
            "555-0134",
        ] {
            assert_eq!(
                title(&mut r, &format!("Call {p} now")),
                "Call <PHONE> now",
                "{p}"
            );
        }
        assert_eq!(r.counts().get(Rule::Phone), 10);
    }

    #[test]
    fn long_id_like_tokens() {
        let mut r = redactor();
        assert_eq!(
            title(&mut r, "Ticket 3F2B8C1E-9A4D-4E6F-B1C2-7D8E9F0A1B2C"),
            "Ticket <ID>"
        );
        assert_eq!(title(&mut r, "key aB3dE5fG7hJ9kL1mN"), "key <ID>");
        assert_eq!(title(&mut r, "Order #8675309"), "Order #<ID>");
        assert_eq!(title(&mut r, "INV48213 paid"), "INV<ID> paid");
        assert_eq!(title(&mut r, "Card 4111 1111 1111 1111"), "Card <ID>");
        assert_eq!(title(&mut r, "ssh 192.168.10.200"), "ssh <ID>");
    }

    #[test]
    fn home_directory_users_in_titles() {
        let mut r = redactor();
        assert_eq!(
            title(&mut r, "plan.txt — /Users/jsynthetic/Documents"),
            "plan.txt — /Users/<USER>/Documents"
        );
        assert_eq!(
            title(&mut r, "C:\\Users\\jsynthetic\\x.txt"),
            "C:\\Users\\<USER>\\x.txt"
        );
        assert_eq!(title(&mut r, "/home/jsynthetic"), "/home/<USER>");
    }

    // Rule 6
    #[test]
    fn unread_counters_are_normalized() {
        let mut r = redactor();
        assert_eq!(title(&mut r, "Inbox (16,221)"), "Inbox");
        assert_eq!(title(&mut r, "Inbox (16,221) - Mail"), "Inbox - Mail");
        assert_eq!(title(&mut r, "(3) Video site"), "Video site");
        assert_eq!(title(&mut r, "Chat (99+) | Team"), "Chat | Team");
        assert_eq!(title(&mut r, "report (2).pdf"), "report (2).pdf");
        assert_eq!(r.counts().get(Rule::UnreadCounter), 4);
    }

    #[test]
    fn ordinary_titles_are_unchanged() {
        let mut r = redactor();
        for t in [
            "SQL self-join query - Claude",
            "Q4 2026 planning.docx - Word",
            "Release notes 1.2.3",
            "2026-12-08 standup notes",
            "Meeting 10:30–11:00",
            "Internationalization guide",
            "2024-2025 budget",
            "main.rs — orcapo-agent",
            "",
        ] {
            assert_eq!(title(&mut r, t), t);
        }
        assert_eq!(r.counts(), &RuleCounts::default());
    }

    #[test]
    fn every_kept_event_is_marked_redacted_and_afk_passes_through() {
        let mut r = redactor();
        let afk = event(EventData::Afk(AfkData {
            status: AfkStatus::Afk,
        }));
        let e = kept(r.redact(afk.clone()));
        assert!(e.redacted);
        assert_eq!(e.data, afk.data);
        assert_eq!((e.timestamp, e.duration), (afk.timestamp, afk.duration));
        assert!(kept(r.redact(window("A", "b"))).redacted);
        assert!(kept(r.redact(web("https://a.example/", "b", false))).redacted);
    }

    #[test]
    fn redaction_is_idempotent() {
        let mut r = cfg_redactor(|c| c.url_param_allowlist = vec!["q".into()]);
        let t =
            "Re: jo@example.com (3) +1 415 555 0134 3f2b8c1e-9a4d-4e6f-b1c2-7d8e9f0a1b2c /Users/x";
        let once = title(&mut r, t);
        assert_eq!(title(&mut r, &once), once);
        let u = "https://a.example/u/jo%40example.com/48213/?q=415-555-0134#x";
        let once = url(&mut r, u);
        assert_eq!(url(&mut r, &once), once);
    }

    #[test]
    fn phone_followed_by_digit_led_token_is_still_caught() {
        let mut r = redactor();
        assert_eq!(
            title(
                &mut r,
                "+1 415 555 0134 3f2b8c1e-9a4d-4e6f-b1c2-7d8e9f0a1b2c"
            ),
            "<PHONE> <ID>"
        );
        assert_eq!(title(&mut r, "555-0134 3rd floor"), "<PHONE> 3rd floor");
        assert_eq!(title(&mut r, "(415) 555-0134 2fa"), "<PHONE> 2fa");
    }

    /// §11: planted synthetic values in many positions must never survive.
    #[test]
    fn planted_strings_produce_zero_leaks() {
        let planted = [
            "jordan.rivera@example.com",
            "a.b+tag@sub.example.co.uk",
            "+1 415 555 0134",
            "+1 (415) 555-0134",
            "(415) 555-0134",
            "415-555-0134",
            "415.555.0134",
            "+44 20 7946 0958",
            "020 7946 0958",
            "555-0134",
            "+14155550134",
            "3f2b8c1e-9a4d-4e6f-b1c2-7d8e9f0a1b2c",
            "deadbeef00112233aabb",
            "aB3dE5fG7hJ9kL1mN",
            "8675309",
            "48213",
            "4111 1111 1111 1111",
        ];
        let titles = [
            "{} - Gmail",
            "Inbox (1,234) - {} - Mail",
            "Call with {}",
            "Order #{} | Shop",
            "{}",
            "Re: {} (3)",
            "ticket-{}",
            "({}) note",
            "{}: draft",
            "[{}]",
            "{} 3rd floor",
            "{} 2fa code",
            "x {}.",
        ];
        let urls = [
            "https://mail.example.com/u/0/{}#inbox/{}",
            "https://shop.example.com/orders/{}?token={}&q=shoes",
            "https://search.example.com/search?q={}",
            "https://example.com/{}/profile",
            "https://example.com/a/b-{}-c",
            "https://example.com/p?id={}&q={}",
        ];
        let mut r = cfg_redactor(|c| c.url_param_allowlist = vec!["q".into()]);
        let digits_of = |s: &str| s.chars().filter(char::is_ascii_digit).collect::<String>();
        let mut checked = 0;
        let mut check = |out: &str, p: &str, ctx: &str| {
            let enc = utf8_percent_encode(p, NON_ALPHANUMERIC).to_string();
            let plus = p.replace(' ', "+");
            let lower = out.to_lowercase();
            assert!(
                !lower.contains(&p.to_lowercase()) && !out.contains(&enc) && !out.contains(&plus),
                "leak of {p:?} in {out:?} ({ctx})"
            );
            let d = digits_of(p);
            if d.len() >= MIN_DIGIT_RUN {
                assert!(
                    !digits_of(out).contains(&d),
                    "digits of {p:?} in {out:?} ({ctx})"
                );
            }
            checked += 1;
        };
        for p in planted {
            for t in titles {
                let t = t.replace("{}", p);
                let out = title(&mut r, &t);
                check(&out, p, &t);
                let out = title_of(r.redact(web("https://a.example/", &t, false)));
                check(&out, p, &t);
            }
            for u in urls {
                for form in [
                    p.to_string(),
                    utf8_percent_encode(p, NON_ALPHANUMERIC).to_string(),
                ] {
                    let u = u.replace("{}", &form);
                    let out = url(&mut r, &u);
                    check(&out, p, &u);
                }
            }
        }
        assert_eq!(checked, 17 * (13 * 2 + 6 * 2));
    }
}
