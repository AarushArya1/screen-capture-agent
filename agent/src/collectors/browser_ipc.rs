//! Browser collector (CAPTURE_AGENT_CONTEXT.md §5, component 1): receives tab
//! state from the extension through the native messaging host over a Unix
//! domain socket (macOS) or named pipe (Windows) that only the current user
//! can write to. No TCP ports (§8.3).
//!
//! Every message is validated against `extension/PROTOCOL.md` v1; anything
//! else is ignored. Tab data stays in memory: it reaches disk only as `web`
//! events, after merge, policy filter and redaction. Nothing here logs URLs
//! or titles.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use orcapo_native_host::read_frame;
use serde::Deserialize;

use super::browser::{Browser, TabState, STALE_AFTER};

pub const PROTOCOL_VERSION: u32 = 1;
/// Same limits as the extension and the ingest API (in characters).
pub const MAX_URL: usize = 4096;
pub const MAX_TITLE: usize = 2048;
const MAX_EXTENSION_VERSION: usize = 64;

/// Fresh tab state, one entry per browser, read once per poll.
pub trait BrowserSource: Send {
    fn tabs(&mut self) -> Vec<TabState>;
}

/// No extension: window events only, as in Phase 1.
#[derive(Debug, Default)]
pub struct NoBrowser;

impl BrowserSource for NoBrowser {
    fn tabs(&mut self) -> Vec<TabState> {
        Vec::new()
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MessageError {
    #[error("not a valid protocol message")]
    Malformed,
    #[error("unsupported protocol version")]
    Version,
    #[error("unknown browser")]
    Browser,
    #[error("field too long")]
    TooLong,
    #[error("bad timestamp")]
    Timestamp,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Message {
    Hello(HelloMessage),
    Tab(TabMessage),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HelloMessage {
    v: u32,
    at: String,
    browser: String,
    #[serde(rename = "extensionVersion")]
    extension_version: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TabMessage {
    v: u32,
    at: String,
    browser: String,
    focused: bool,
    url: String,
    title: String,
    incognito: bool,
    audible: bool,
    #[serde(rename = "tabCount")]
    tab_count: u32,
}

/// What a valid message means for the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    Hello(Browser),
    Tab(TabState),
}

fn check_common(v: u32, at: &str, browser: &str) -> Result<Browser, MessageError> {
    if v != PROTOCOL_VERSION {
        return Err(MessageError::Version);
    }
    if chrono::DateTime::parse_from_rfc3339(at).is_err() {
        return Err(MessageError::Timestamp);
    }
    Browser::parse(browser).ok_or(MessageError::Browser)
}

/// Validate one message from the host.
pub fn parse_message(frame: &[u8]) -> Result<Parsed, MessageError> {
    let msg: Message = serde_json::from_slice(frame).map_err(|_| MessageError::Malformed)?;
    match msg {
        Message::Hello(h) => {
            let b = check_common(h.v, &h.at, &h.browser)?;
            if h.extension_version.chars().count() > MAX_EXTENSION_VERSION {
                return Err(MessageError::TooLong);
            }
            Ok(Parsed::Hello(b))
        }
        Message::Tab(t) => {
            let browser = check_common(t.v, &t.at, &t.browser)?;
            if t.url.chars().count() > MAX_URL || t.title.chars().count() > MAX_TITLE {
                return Err(MessageError::TooLong);
            }
            // The extension never sends an address or title for a private or
            // unseen window; don't keep one if it somehow arrives.
            let private = t.incognito || !t.focused;
            Ok(Parsed::Tab(TabState {
                browser,
                focused: t.focused,
                url: if private { String::new() } else { t.url },
                title: if private { String::new() } else { t.title },
                incognito: t.incognito,
                audible: !private && t.audible,
                tab_count: t.tab_count,
            }))
        }
    }
}

#[derive(Debug)]
struct Entry {
    state: TabState,
    received: Instant,
    conn: u64,
}

#[derive(Debug, Default)]
struct Store {
    tabs: HashMap<Browser, Entry>,
    /// Open host connections and the browser each one said hello for.
    conns: HashMap<u64, Option<Browser>>,
    rejected: u64,
}

/// Shared tab state: written by connection threads, read by the capture loop.
#[derive(Debug, Clone, Default)]
pub struct BrowserFeed {
    inner: Arc<Mutex<Store>>,
}

impl BrowserFeed {
    pub fn new() -> Self {
        Self::default()
    }

    fn store(&self) -> std::sync::MutexGuard<'_, Store> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Handle one frame received on connection `conn` at `now`.
    pub fn handle_frame(&self, conn: u64, frame: &[u8], now: Instant) -> Result<(), MessageError> {
        let parsed = parse_message(frame);
        let mut s = self.store();
        match parsed {
            Ok(Parsed::Hello(b)) => {
                s.conns.insert(conn, Some(b));
                Ok(())
            }
            Ok(Parsed::Tab(state)) => {
                s.conns.entry(conn).or_insert(Some(state.browser));
                s.tabs.insert(
                    state.browser,
                    Entry {
                        state,
                        received: now,
                        conn,
                    },
                );
                Ok(())
            }
            Err(e) => {
                s.rejected += 1;
                Err(e)
            }
        }
    }

    /// The host on `conn` went away (browser closed): its state is unknown.
    pub fn disconnected(&self, conn: u64) {
        let mut s = self.store();
        s.conns.remove(&conn);
        s.tabs.retain(|_, e| e.conn != conn);
    }

    /// State received within [`STALE_AFTER`] of `now`.
    pub fn fresh(&self, now: Instant) -> Vec<TabState> {
        let s = self.store();
        let mut out: Vec<TabState> = s
            .tabs
            .values()
            .filter(|e| now.saturating_duration_since(e.received) <= STALE_AFTER)
            .map(|e| e.state.clone())
            .collect();
        out.sort_by_key(|t| t.browser);
        out
    }

    /// Whether any extension is connected (for the device heartbeat, §5).
    pub fn connected(&self) -> bool {
        !self.store().conns.is_empty()
    }

    /// Messages ignored as invalid since start (a count, never contents).
    pub fn rejected(&self) -> u64 {
        self.store().rejected
    }

    /// Read frames from one host connection until it closes.
    pub fn serve_connection<R: io::Read>(&self, conn: u64, mut stream: R) {
        self.store().conns.entry(conn).or_insert(None);
        loop {
            match read_frame(&mut stream) {
                Ok(Some(frame)) => {
                    if let Err(e) = self.handle_frame(conn, &frame, Instant::now()) {
                        tracing::debug!(error = %e, "ignored browser message");
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(error = %e, "browser connection closed on bad frame");
                    break;
                }
            }
        }
        self.disconnected(conn);
    }
}

impl BrowserSource for BrowserFeed {
    fn tabs(&mut self) -> Vec<TabState> {
        self.fresh(Instant::now())
    }
}

/// Start listening on `endpoint` for native host connections. Returns once
/// the socket or pipe is ready; connections are served on background threads.
pub fn listen(feed: BrowserFeed, endpoint: &Path) -> io::Result<JoinHandle<()>> {
    platform::listen(feed, endpoint)
}

fn spawn_connection<R: io::Read + Send + 'static>(feed: &BrowserFeed, conn: u64, stream: R) {
    let feed = feed.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("browser-conn-{conn}"))
        .spawn(move || feed.serve_connection(conn, stream));
    if let Err(e) = spawned {
        tracing::error!(error = %e, "cannot start browser connection thread");
    }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};

    pub fn listen(feed: BrowserFeed, endpoint: &Path) -> io::Result<JoinHandle<()>> {
        let dir = endpoint.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "socket path has no folder")
        })?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        // Only the current user may enter the folder, so only they can reach
        // the socket. Fails if the folder belongs to someone else.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;

        if endpoint.exists() {
            if UnixStream::connect(endpoint).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "another agent is already listening",
                ));
            }
            std::fs::remove_file(endpoint)?; // Left over from a crash.
        }
        let listener = UnixListener::bind(endpoint)?;
        std::fs::set_permissions(endpoint, std::fs::Permissions::from_mode(0o600))?;

        std::thread::Builder::new()
            .name("browser-ipc".into())
            .spawn(move || {
                let mut next = 0u64;
                for stream in listener.incoming() {
                    match stream {
                        Ok(s) => {
                            next += 1;
                            spawn_connection(&feed, next, s);
                        }
                        Err(e) => tracing::warn!(error = %e, "browser accept failed"),
                    }
                }
            })
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_INBOUND,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };

    const BUFFER: u32 = 64 * 1024;

    /// One inbound pipe instance. The default security descriptor lets only
    /// the creating user, administrators and SYSTEM write to it (others may
    /// only read, and the agent never writes). Remote clients are rejected,
    /// and the first instance flag stops another process squatting the name.
    fn create(name: &[u16], first: bool) -> io::Result<HANDLE> {
        let mut open_mode = PIPE_ACCESS_INBOUND;
        if first {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        // SAFETY: `name` is NUL-terminated UTF-16; a null security attributes
        // pointer selects the default descriptor.
        let h = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                open_mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                0,
                BUFFER,
                0,
                std::ptr::null(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(h)
    }

    pub fn listen(feed: BrowserFeed, endpoint: &Path) -> io::Result<JoinHandle<()>> {
        let name: Vec<u16> = endpoint.as_os_str().encode_wide().chain(Some(0)).collect();
        let first = create(&name, true)?;
        // Raw handles aren't Send; carry it across as an integer.
        let first = first as usize;
        std::thread::Builder::new()
            .name("browser-ipc".into())
            .spawn(move || {
                let mut pending = Some(first as HANDLE);
                let mut next = 0u64;
                loop {
                    let h = match pending.take() {
                        Some(h) => h,
                        None => match create(&name, false) {
                            Ok(h) => h,
                            Err(e) => {
                                tracing::error!(error = %e, "cannot create browser pipe");
                                std::thread::sleep(std::time::Duration::from_secs(5));
                                continue;
                            }
                        },
                    };
                    // SAFETY: `h` is a valid pipe handle; no OVERLAPPED.
                    let ok = unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) } != 0;
                    let connected = ok
                        || io::Error::last_os_error().raw_os_error()
                            == Some(ERROR_PIPE_CONNECTED as i32);
                    // SAFETY: we own `h`; the File closes it when dropped.
                    let file = unsafe { std::fs::File::from_raw_handle(h as _) };
                    if connected {
                        next += 1;
                        spawn_connection(&feed, next, file);
                    }
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const AT: &str = "2026-06-01T16:00:05.000Z";

    fn tab_json(browser: &str, focused: bool, incognito: bool) -> String {
        serde_json::json!({
            "v": 1, "type": "tab", "at": AT, "browser": browser, "focused": focused,
            "url": "https://docs.example.com/guide", "title": "Guide",
            "incognito": incognito, "audible": true, "tabCount": 3
        })
        .to_string()
    }

    fn hello_json(browser: &str) -> String {
        serde_json::json!({"v": 1, "type": "hello", "at": AT, "browser": browser, "extensionVersion": "0.1.0"})
            .to_string()
    }

    #[test]
    fn parses_tab_and_hello() {
        match parse_message(tab_json("chrome", true, false).as_bytes()).unwrap() {
            Parsed::Tab(t) => {
                assert_eq!(t.browser, Browser::Chrome);
                assert_eq!(t.url, "https://docs.example.com/guide");
                assert_eq!(t.title, "Guide");
                assert!(t.audible && t.focused && !t.incognito);
                assert_eq!(t.tab_count, 3);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            parse_message(hello_json("edge").as_bytes()).unwrap(),
            Parsed::Hello(Browser::Edge)
        );
    }

    #[test]
    fn private_or_unseen_windows_never_keep_url_or_title() {
        for (focused, incognito) in [(true, true), (false, false), (false, true)] {
            let Parsed::Tab(t) =
                parse_message(tab_json("chrome", focused, incognito).as_bytes()).unwrap()
            else {
                panic!("expected tab");
            };
            assert!(t.url.is_empty() && t.title.is_empty() && !t.audible);
        }
    }

    #[test]
    fn rejects_invalid_messages() {
        let mut v2: serde_json::Value =
            serde_json::from_str(&tab_json("chrome", true, false)).unwrap();
        v2["v"] = 2.into();
        assert_eq!(
            parse_message(v2.to_string().as_bytes()),
            Err(MessageError::Version)
        );

        assert_eq!(
            parse_message(tab_json("firefox", true, false).as_bytes()),
            Err(MessageError::Browser)
        );

        let mut extra: serde_json::Value =
            serde_json::from_str(&tab_json("chrome", true, false)).unwrap();
        extra["cookies"] = "x".into();
        assert_eq!(
            parse_message(extra.to_string().as_bytes()),
            Err(MessageError::Malformed)
        );

        let mut long: serde_json::Value =
            serde_json::from_str(&tab_json("chrome", true, false)).unwrap();
        long["url"] = format!("https://a.example/{}", "x".repeat(MAX_URL)).into();
        assert_eq!(
            parse_message(long.to_string().as_bytes()),
            Err(MessageError::TooLong)
        );

        let mut ts: serde_json::Value =
            serde_json::from_str(&tab_json("chrome", true, false)).unwrap();
        ts["at"] = "yesterday".into();
        assert_eq!(
            parse_message(ts.to_string().as_bytes()),
            Err(MessageError::Timestamp)
        );

        for bad in [&b"not json"[..], br#"{"v":1,"type":"keys"}"#, br#"[1,2]"#] {
            assert_eq!(parse_message(bad), Err(MessageError::Malformed));
        }
    }

    #[test]
    fn titles_up_to_the_limit_in_characters_are_accepted() {
        let mut v: serde_json::Value =
            serde_json::from_str(&tab_json("chrome", true, false)).unwrap();
        v["title"] = "é".repeat(MAX_TITLE).into();
        assert!(parse_message(v.to_string().as_bytes()).is_ok());
    }

    #[test]
    fn state_goes_stale_after_75_seconds() {
        let feed = BrowserFeed::new();
        let t0 = Instant::now();
        feed.handle_frame(1, tab_json("chrome", true, false).as_bytes(), t0)
            .unwrap();
        assert_eq!(feed.fresh(t0 + Duration::from_secs(75)).len(), 1);
        assert!(feed.fresh(t0 + Duration::from_secs(76)).is_empty());
    }

    #[test]
    fn latest_message_per_browser_wins() {
        let feed = BrowserFeed::new();
        let t0 = Instant::now();
        feed.handle_frame(1, tab_json("chrome", true, false).as_bytes(), t0)
            .unwrap();
        feed.handle_frame(2, tab_json("edge", true, false).as_bytes(), t0)
            .unwrap();
        feed.handle_frame(1, tab_json("chrome", true, true).as_bytes(), t0)
            .unwrap();
        let tabs = feed.fresh(t0);
        assert_eq!(tabs.len(), 2);
        assert!(tabs[0].browser == Browser::Chrome && tabs[0].incognito);
        assert_eq!(tabs[1].browser, Browser::Edge);
    }

    #[test]
    fn disconnect_forgets_that_browser() {
        let feed = BrowserFeed::new();
        let t0 = Instant::now();
        feed.handle_frame(1, hello_json("chrome").as_bytes(), t0)
            .unwrap();
        feed.handle_frame(1, tab_json("chrome", true, false).as_bytes(), t0)
            .unwrap();
        feed.handle_frame(2, tab_json("edge", true, false).as_bytes(), t0)
            .unwrap();
        assert!(feed.connected());
        feed.disconnected(1);
        let tabs = feed.fresh(t0);
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].browser, Browser::Edge);
        feed.disconnected(2);
        assert!(!feed.connected());
    }

    #[test]
    fn invalid_messages_are_counted_not_stored() {
        let feed = BrowserFeed::new();
        assert!(feed.handle_frame(1, b"garbage", Instant::now()).is_err());
        assert_eq!(feed.rejected(), 1);
        assert!(feed.fresh(Instant::now()).is_empty());
    }

    #[test]
    fn serve_connection_reads_frames_until_close() {
        let feed = BrowserFeed::new();
        let mut bytes = Vec::new();
        for m in [
            hello_json("chrome"),
            "junk".into(),
            tab_json("chrome", true, false),
        ] {
            orcapo_native_host::write_frame(&mut bytes, m.as_bytes()).unwrap();
        }
        // While the connection is open the state is visible; reading to the
        // end closes it, which forgets the state again.
        let probe = feed.clone();
        feed.serve_connection(7, &bytes[..]);
        assert_eq!(probe.rejected(), 1);
        assert!(!probe.connected());
        assert!(probe.fresh(Instant::now()).is_empty());
    }
}
