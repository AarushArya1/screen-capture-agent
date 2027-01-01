//! End-to-end for the browser path: native host framing → agent socket/pipe
//! → tab state → capture → merger → policy filter → redactor → buffer.
//! Synthetic data only.

use std::io::Write;
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Duration, FixedOffset, TimeZone, Utc};
use orcapo_agent::buffer::Buffer;
use orcapo_agent::capture::Capture;
use orcapo_agent::collectors::browser::{Browser, TabState};
use orcapo_agent::collectors::browser_ipc::{self, BrowserFeed, BrowserSource};
use orcapo_agent::collectors::idle::ScriptedIdleSource;
use orcapo_agent::collectors::window::ScriptedWindowSource;
use orcapo_agent::policy::{DeviceZone, Policy};
use orcapo_agent::schema::{EventData, LocalEvent, WindowData};
use orcapo_native_host as host;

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

/// Scripted tab state, one entry per poll.
struct ScriptedBrowser(std::vec::IntoIter<Vec<TabState>>);

impl BrowserSource for ScriptedBrowser {
    fn tabs(&mut self) -> Vec<TabState> {
        self.0.next().unwrap_or_default()
    }
}

fn tab(url: &str, title: &str, focused: bool, incognito: bool) -> TabState {
    TabState {
        browser: Browser::Chrome,
        focused,
        url: url.into(),
        title: title.into(),
        incognito,
        audible: false,
        tab_count: 4,
    }
}

/// Run `n` one-second polls with the given windows and tab states; return
/// everything stored.
fn run(windows: Vec<Option<WindowData>>, tabs: Vec<Vec<TabState>>) -> Vec<LocalEvent> {
    let n = windows.len();
    let mut cap = Capture::new(
        ScriptedWindowSource::new(windows),
        ScriptedIdleSource::new(vec![0.0; n]),
        Ok(Policy::default()),
        Buffer::open_in_memory().unwrap(),
    )
    .with_zone(DeviceZone::Fixed(FixedOffset::east_opt(0).unwrap()))
    .with_browser(ScriptedBrowser(tabs.into_iter()));
    for s in 0..n as i64 {
        cap.tick(t0() + Duration::seconds(s));
    }
    cap.shutdown(t0() + Duration::seconds(n as i64));
    assert!(cap.status().error.is_none());
    cap.buffer()
        .events_between(t0() - Duration::days(1), t0() + Duration::days(1))
        .unwrap()
}

#[test]
fn web_events_are_stored_redacted() {
    let url = "https://mail.example.com/u/sam.lee@example.org/inbox/1234567890?q=salary#top";
    let windows = vec![win("Google Chrome", "Inbox - sam.lee@example.org"); 10];
    let tabs = vec![vec![tab(url, "Inbox - sam.lee@example.org", true, false)]; 10];
    let evs = run(windows, tabs);

    let webs: Vec<_> = evs
        .iter()
        .filter_map(|e| match &e.data {
            EventData::Web(w) => Some((w.clone(), e.duration, e.redacted)),
            _ => None,
        })
        .collect();
    assert_eq!(webs.len(), 1, "{evs:?}");
    let (w, duration, redacted) = &webs[0];
    assert!(*redacted);
    assert!(*duration >= 9.0);
    assert_eq!(w.browser, "chrome");
    assert_eq!(w.tab_count, 4);
    assert!(!w.incognito);
    for secret in ["sam.lee", "example.org", "1234567890", "salary", "top"] {
        assert!(!w.url.contains(secret), "{secret} leaked in url {}", w.url);
        assert!(!w.title.contains(secret), "{secret} leaked in title");
    }
    assert!(w.url.starts_with("https://mail.example.com/"));
    // The window event is still recorded, and redacted too.
    let win_titles: Vec<_> = evs
        .iter()
        .filter_map(|e| match &e.data {
            EventData::Window(w) => Some(w.title.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(win_titles.len(), 1);
    assert!(!win_titles[0].contains("sam.lee"));
    assert!(evs.iter().all(|e| e.redacted));
}

#[test]
fn incognito_leaves_no_trace_of_the_browser() {
    // 5 s in an editor, 10 s in a private Chrome window, 5 s back.
    let mut windows = Vec::new();
    let mut tabs = Vec::new();
    for s in 0..20 {
        if (5..15).contains(&s) {
            windows.push(win("Google Chrome", "Private Title Planted"));
            tabs.push(vec![tab("", "", true, true)]);
        } else {
            windows.push(win("Synthetic Editor", "notes.md"));
            tabs.push(vec![tab("", "", false, false)]);
        }
    }
    let evs = run(windows, tabs);
    assert!(evs.iter().all(|e| !matches!(e.data, EventData::Web(_))));
    for e in &evs {
        if let EventData::Window(w) = &e.data {
            assert_eq!(w.app, "Synthetic Editor", "browser window recorded: {e:?}");
        }
    }
}

#[test]
fn unseen_browser_window_keeps_time_but_not_the_title() {
    let windows = vec![win("Google Chrome", "Private Title Planted"); 10];
    let tabs = vec![vec![tab("", "", false, false)]; 10];
    let evs = run(windows, tabs);
    let w: Vec<_> = evs
        .iter()
        .filter_map(|e| match &e.data {
            EventData::Window(w) => Some(w.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(w.len(), 1);
    assert_eq!(w[0].app, "Google Chrome");
    assert_eq!(w[0].title, "");
    assert!(evs.iter().all(|e| !matches!(e.data, EventData::Web(_))));
}

#[test]
fn without_extension_state_the_window_title_is_kept() {
    let windows = vec![win("Google Chrome", "Docs"); 10];
    let evs = run(windows, vec![vec![]; 10]);
    assert!(evs
        .iter()
        .any(|e| matches!(&e.data, EventData::Window(w) if w.title == "Docs")));
    assert!(evs.iter().all(|e| !matches!(e.data, EventData::Web(_))));
}

// --- Real socket / pipe --------------------------------------------------

fn test_endpoint(dir: &std::path::Path) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        // Keep the path short: macOS socket paths are limited to 104 bytes.
        let _ = dir;
        let short = std::env::temp_dir().join(format!("orcapo-test-{}", std::process::id()));
        short.join("ipc").join("b.sock")
    }
    #[cfg(windows)]
    {
        let _ = dir;
        std::path::PathBuf::from(format!(
            r"\\.\pipe\orcapo-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }
}

fn wait_for(mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + StdDuration::from_secs(5);
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(StdDuration::from_millis(10));
    }
    false
}

#[test]
fn host_relay_reaches_the_agent_over_local_ipc() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = test_endpoint(dir.path());
    let feed = BrowserFeed::new();
    browser_ipc::listen(feed.clone(), &endpoint).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(endpoint.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "socket folder must be private");
    }

    let tab_msg = serde_json::json!({
        "v": 1, "type": "tab", "at": "2026-06-01T16:00:05.000Z", "browser": "edge",
        "focused": true, "url": "https://docs.example.com/guide", "title": "Guide",
        "incognito": false, "audible": false, "tabCount": 2
    })
    .to_string();
    let hello = r#"{"v":1,"type":"hello","at":"2026-06-01T16:00:00.000Z","browser":"edge","extensionVersion":"0.1.0"}"#;

    // Feed the host's relay from a pipe we keep open, like the browser does.
    let mut input = Vec::new();
    host::write_frame(&mut input, hello.as_bytes()).unwrap();
    host::write_frame(&mut input, tab_msg.as_bytes()).unwrap();
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(&input).unwrap();
    let ep = endpoint.clone();
    let relay = std::thread::spawn(move || {
        let mut r = reader;
        host::relay(&mut r, || host::connect_agent(&ep), Instant::now).unwrap()
    });

    assert!(
        wait_for(|| !feed.fresh(Instant::now()).is_empty()),
        "agent never received the tab state"
    );
    let tabs = feed.fresh(Instant::now());
    assert_eq!(tabs[0].browser, Browser::Edge);
    assert_eq!(tabs[0].url, "https://docs.example.com/guide");
    assert!(feed.connected());

    // Browser closes the port: the host exits and the agent forgets the state.
    drop(writer);
    let stats = relay.join().unwrap();
    assert_eq!(stats.forwarded, 2);
    assert!(
        wait_for(|| feed.fresh(Instant::now()).is_empty() && !feed.connected()),
        "state kept after the host disconnected"
    );

    // A second agent on the same endpoint is refused rather than stealing it.
    assert!(browser_ipc::listen(BrowserFeed::new(), &endpoint).is_err());

    #[cfg(unix)]
    let _ = std::fs::remove_dir_all(endpoint.parent().unwrap().parent().unwrap());
}
