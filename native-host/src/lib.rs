//! Native messaging host (CAPTURE_AGENT_CONTEXT.md §5, component 9).
//!
//! Chrome or Edge starts this program when the extension connects, and writes
//! each extension message to its stdin as UTF-8 JSON prefixed with a 32-bit
//! length in native byte order. The host forwards every message unchanged, in
//! the same framing, to the agent over a Unix domain socket (macOS) or named
//! pipe (Windows) that only the current user can write to. No TCP ports.
//!
//! The host never interprets tab data and never logs it: it only spots `hello`
//! messages so it can replay the latest one after reconnecting to the agent.
//! The agent validates every message (see `extension/PROTOCOL.md`).
//!
//! This library is shared with the agent so both sides agree on the endpoint
//! and the framing.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Native messaging host name; matches `HOST_NAME` in `extension/src/protocol.ts`.
pub const HOST_NAME: &str = "com.orcapo.agent";
/// Placeholder bundle id (see DECISIONS.md); also the agent's data folder name.
pub const APP_ID: &str = "com.orcapo.agent";
/// Largest message accepted. Real messages are under ~25 KB (4,096-character
/// URL plus 2,048-character title, up to 4 bytes per character).
pub const MAX_FRAME: usize = 64 * 1024;
/// How long to wait before trying the agent again after a failed connect.
pub const RECONNECT_EVERY: Duration = Duration::from_secs(5);

/// Read one length-prefixed frame. `Ok(None)` on a clean end of input.
pub fn read_frame<R: Read>(r: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_ne_bytes(len) as usize;
    if n > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {n} bytes exceeds {MAX_FRAME}"),
        ));
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

/// Write one length-prefixed frame and flush.
pub fn write_frame<W: Write + ?Sized>(w: &mut W, frame: &[u8]) -> io::Result<()> {
    if frame.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame too large",
        ));
    }
    w.write_all(&(frame.len() as u32).to_ne_bytes())?;
    w.write_all(frame)?;
    w.flush()
}

/// Where the agent listens: a socket path (Unix) or a pipe name (Windows).
pub fn endpoint() -> io::Result<PathBuf> {
    platform::endpoint()
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    /// `~/Library/Application Support/<APP_ID>/ipc/browser.sock`, next to the
    /// agent's buffer. The `ipc` folder is created by the agent with mode 0700.
    pub fn endpoint() -> io::Result<PathBuf> {
        Ok(home()?
            .join("Library/Application Support")
            .join(APP_ID)
            .join("ipc/browser.sock"))
    }

    fn home() -> io::Result<PathBuf> {
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))
    }
}

#[cfg(windows)]
mod platform {
    use super::*;

    /// `\\.\pipe\<APP_ID>.browser.<user>`. Pipe names are machine-wide, so
    /// the user name keeps two signed-in users apart; access is still checked
    /// against the pipe's security descriptor, not the name.
    pub fn endpoint() -> io::Result<PathBuf> {
        let user: String = std::env::var("USERNAME")
            .unwrap_or_default()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let user = if user.is_empty() {
            "default".to_string()
        } else {
            user
        };
        Ok(PathBuf::from(format!(r"\\.\pipe\{APP_ID}.browser.{user}")))
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod platform {
    use super::*;

    /// Development only (Linux): `$XDG_RUNTIME_DIR/<APP_ID>/browser.sock`, or
    /// under `~/.local/share/<APP_ID>/ipc/` without a runtime dir.
    pub fn endpoint() -> io::Result<PathBuf> {
        if let Some(d) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
            return Ok(PathBuf::from(d).join(APP_ID).join("browser.sock"));
        }
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;
        Ok(PathBuf::from(home)
            .join(".local/share")
            .join(APP_ID)
            .join("ipc/browser.sock"))
    }
}

/// Open a connection to the agent for writing.
pub fn connect_agent(endpoint: &Path) -> io::Result<Box<dyn Write + Send>> {
    #[cfg(unix)]
    {
        Ok(Box::new(std::os::unix::net::UnixStream::connect(endpoint)?))
    }
    #[cfg(windows)]
    {
        Ok(Box::new(
            std::fs::OpenOptions::new().write(true).open(endpoint)?,
        ))
    }
}

/// Whether a frame is the extension's `hello` message.
pub fn is_hello(frame: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(frame)
        .ok()
        .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(|t| t == "hello"))
        .unwrap_or(false)
}

/// Counts for the host's single log line on exit. Never message contents.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RelayStats {
    pub received: u64,
    pub forwarded: u64,
    pub dropped: u64,
    pub connects: u64,
}

/// Forward frames from `input` to the agent until `input` ends.
///
/// If the agent isn't running, frames are dropped and a connect is retried at
/// most every [`RECONNECT_EVERY`], so the browser keeps the host alive and
/// data flows as soon as the agent starts. After each (re)connect the latest
/// `hello` is sent first; the extension's next heartbeat (≤ 30 s) brings the
/// full tab state.
pub fn relay<R: Read>(
    input: &mut R,
    mut connect: impl FnMut() -> io::Result<Box<dyn Write + Send>>,
    mut now: impl FnMut() -> Instant,
) -> io::Result<RelayStats> {
    let mut stats = RelayStats::default();
    let mut conn: Option<Box<dyn Write + Send>> = None;
    let mut next_try: Option<Instant> = None;
    let mut hello: Option<Vec<u8>> = None;

    while let Some(frame) = read_frame(input)? {
        stats.received += 1;
        let frame_is_hello = is_hello(&frame);
        if frame_is_hello {
            hello = Some(frame.clone());
        }
        if conn.is_none() && next_try.is_none_or(|t| now() >= t) {
            match connect() {
                Ok(mut c) => {
                    stats.connects += 1;
                    next_try = None;
                    let replay_ok = match (&hello, frame_is_hello) {
                        (Some(h), false) => write_frame(&mut *c, h).is_ok(),
                        _ => true,
                    };
                    if replay_ok {
                        conn = Some(c);
                    }
                }
                Err(_) => next_try = Some(now() + RECONNECT_EVERY),
            }
        }
        match conn.as_mut() {
            Some(c) => {
                if write_frame(&mut **c, &frame).is_ok() {
                    stats.forwarded += 1;
                } else {
                    // Agent went away: drop this frame, reconnect on the next.
                    conn = None;
                    next_try = None;
                    stats.dropped += 1;
                }
            }
            None => stats.dropped += 1,
        }
    }
    Ok(stats)
}

/// Chrome extension IDs are 32 characters from `a` to `p`.
pub fn valid_extension_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// The host manifest registered with the browser. Only `extension_id` may
/// start the host (`allowed_origins`).
pub fn host_manifest(binary: &Path, extension_id: &str) -> String {
    let v = serde_json::json!({
        "name": HOST_NAME,
        "description": "Orcapo Agent native messaging host",
        "path": binary.to_string_lossy(),
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{extension_id}/")],
    });
    serde_json::to_string_pretty(&v).expect("manifest serializes") + "\n"
}

/// Per-user folders where Chrome and Edge look for host manifests (macOS and
/// Linux). On Windows the manifest path is registered in the registry instead.
pub fn manifest_dirs(home: &Path) -> Vec<PathBuf> {
    if cfg!(target_os = "macos") {
        vec![
            home.join("Library/Application Support/Google/Chrome/NativeMessagingHosts"),
            home.join("Library/Application Support/Microsoft Edge/NativeMessagingHosts"),
        ]
    } else {
        vec![
            home.join(".config/google-chrome/NativeMessagingHosts"),
            home.join(".config/microsoft-edge/NativeMessagingHosts"),
        ]
    }
}

/// Registry keys (under `HKEY_CURRENT_USER`) whose default value points at the
/// host manifest on Windows.
pub const WINDOWS_REGISTRY_KEYS: &[&str] = &[
    r"Software\Google\Chrome\NativeMessagingHosts\com.orcapo.agent",
    r"Software\Microsoft\Edge\NativeMessagingHosts\com.orcapo.agent",
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn framed(msgs: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for m in msgs {
            write_frame(&mut out, m.as_bytes()).unwrap();
        }
        out
    }

    /// Collects frames written to it, shared with the test.
    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<u8>>>);

    impl Write for Recorder {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Recorder {
        fn frames(&self) -> Vec<String> {
            let bytes = self.0.lock().unwrap().clone();
            let mut r = &bytes[..];
            let mut out = Vec::new();
            while let Some(f) = read_frame(&mut r).unwrap() {
                out.push(String::from_utf8(f).unwrap());
            }
            out
        }
    }

    struct Broken;
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "gone"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    const HELLO: &str = r#"{"v":1,"type":"hello","browser":"chrome"}"#;
    const TAB1: &str = r#"{"v":1,"type":"tab","n":1}"#;
    const TAB2: &str = r#"{"v":1,"type":"tab","n":2}"#;

    #[test]
    fn frames_round_trip_in_native_byte_order() {
        let bytes = framed(&["{}", "héllo"]);
        assert_eq!(&bytes[..4], &2u32.to_ne_bytes());
        let mut r = &bytes[..];
        assert_eq!(read_frame(&mut r).unwrap().unwrap(), b"{}");
        assert_eq!(read_frame(&mut r).unwrap().unwrap(), "héllo".as_bytes());
        assert!(read_frame(&mut r).unwrap().is_none());
    }

    #[test]
    fn oversized_and_truncated_frames_are_errors() {
        let mut big = ((MAX_FRAME + 1) as u32).to_ne_bytes().to_vec();
        big.extend_from_slice(b"x");
        assert!(read_frame(&mut &big[..]).is_err());
        let mut short = 10u32.to_ne_bytes().to_vec();
        short.extend_from_slice(b"abc");
        assert!(read_frame(&mut &short[..]).is_err());
        assert!(write_frame(&mut Vec::new(), &vec![b'a'; MAX_FRAME + 1]).is_err());
    }

    #[test]
    fn relay_forwards_frames_unchanged() {
        let rec = Recorder::default();
        let r2 = rec.clone();
        let input = framed(&[HELLO, TAB1, TAB2]);
        let stats = relay(
            &mut &input[..],
            move || Ok(Box::new(r2.clone()) as Box<dyn Write + Send>),
            Instant::now,
        )
        .unwrap();
        assert_eq!(rec.frames(), vec![HELLO, TAB1, TAB2]);
        assert_eq!(stats.forwarded, 3);
        assert_eq!(stats.connects, 1);
    }

    #[test]
    fn relay_drops_while_agent_is_down_then_replays_hello() {
        let rec = Recorder::default();
        let r2 = rec.clone();
        let attempts = Arc::new(Mutex::new(0));
        let a2 = Arc::clone(&attempts);
        // Fake clock: each message arrives 3 s after the previous one.
        let t0 = Instant::now();
        let ticks = Arc::new(Mutex::new(0u64));
        let input = framed(&[HELLO, TAB1, TAB2, TAB1, TAB2]);
        let stats = relay(
            &mut &input[..],
            move || {
                let mut n = a2.lock().unwrap();
                *n += 1;
                if *n == 1 {
                    Err(io::Error::new(io::ErrorKind::NotFound, "agent not running"))
                } else {
                    Ok(Box::new(r2.clone()) as Box<dyn Write + Send>)
                }
            },
            move || {
                let mut t = ticks.lock().unwrap();
                *t += 1;
                t0 + Duration::from_millis(1500 * *t)
            },
        )
        .unwrap();
        // First connect fails; retries are throttled to every 5 s, so the
        // next attempt succeeds a few messages later and replays hello first.
        assert_eq!(*attempts.lock().unwrap(), 2);
        let frames = rec.frames();
        assert_eq!(frames[0], HELLO);
        assert!(frames.len() >= 2 && frames.len() < 6);
        assert!(stats.dropped >= 1);
        assert_eq!(stats.received, 5);
    }

    #[test]
    fn relay_reconnects_after_a_write_failure() {
        let rec = Recorder::default();
        let r2 = rec.clone();
        let calls = Arc::new(Mutex::new(0));
        let c2 = Arc::clone(&calls);
        let input = framed(&[HELLO, TAB1, TAB2]);
        let stats = relay(
            &mut &input[..],
            move || {
                let mut n = c2.lock().unwrap();
                *n += 1;
                if *n == 1 {
                    Ok(Box::new(Broken) as Box<dyn Write + Send>)
                } else {
                    Ok(Box::new(r2.clone()) as Box<dyn Write + Send>)
                }
            },
            Instant::now,
        )
        .unwrap();
        // hello lost on the broken connection; the next frame reconnects and
        // replays hello before itself.
        assert_eq!(rec.frames(), vec![HELLO, TAB1, TAB2]);
        assert_eq!(stats.dropped, 1);
        assert_eq!(stats.connects, 2);
    }

    #[test]
    fn hello_detection() {
        assert!(is_hello(HELLO.as_bytes()));
        assert!(!is_hello(TAB1.as_bytes()));
        assert!(!is_hello(b"not json"));
        assert!(!is_hello(br#"{"type":5}"#));
    }

    #[test]
    fn extension_ids() {
        assert!(valid_extension_id("abcdefghijklmnopabcdefghijklmnop"));
        assert!(!valid_extension_id("abcdefghijklmnopabcdefghijklmnoq"));
        assert!(!valid_extension_id("abc"));
        assert!(!valid_extension_id("ABCDEFGHIJKLMNOPABCDEFGHIJKLMNOP"));
    }

    #[test]
    fn manifest_allows_only_the_given_extension() {
        let m = host_manifest(
            Path::new("/opt/orcapo/orcapo-native-host"),
            "abcdefghijklmnopabcdefghijklmnop",
        );
        let v: serde_json::Value = serde_json::from_str(&m).unwrap();
        assert_eq!(v["name"], HOST_NAME);
        assert_eq!(v["type"], "stdio");
        assert_eq!(v["path"], "/opt/orcapo/orcapo-native-host");
        assert_eq!(
            v["allowed_origins"],
            serde_json::json!(["chrome-extension://abcdefghijklmnopabcdefghijklmnop/"])
        );
    }

    #[test]
    fn host_name_matches_the_extension() {
        let ts = include_str!("../../extension/src/protocol.ts");
        assert!(ts.contains(&format!("HOST_NAME = \"{HOST_NAME}\"")));
    }

    #[test]
    fn endpoint_is_inside_a_per_user_location() {
        let e = endpoint().unwrap();
        let s = e.to_string_lossy();
        assert!(s.contains(APP_ID));
        #[cfg(windows)]
        assert!(s.starts_with(r"\\.\pipe\"));
        #[cfg(unix)]
        assert!(e.is_absolute() && s.ends_with("browser.sock"));
    }
}
