//! Combine the foreground window with the browser extension's tab state
//! (`extension/PROTOCOL.md`, "What the agent must do").
//!
//! Applies only while Chrome or Edge is the foreground app and that browser's
//! extension has reported within [`STALE_AFTER`]:
//! - focused, not incognito, with an address → keep the window event and add
//!   a `web` event;
//! - incognito → no window event and no web event (§8.2 rule 1: drop private
//!   browsing entirely, and the window title would be the private tab's);
//! - not focused → the browser is in front but the extension can't see the
//!   window, usually a private window it isn't allowed into: keep the window
//!   event without its title.
//!
//! Otherwise (another app in front, no extension, stale state) the window
//! event passes through unchanged and no web event is made (§5).

use std::time::Duration;

use crate::schema::{WebData, WindowData};

/// State older than this is unknown: two missed 30 s heartbeats plus slack.
pub const STALE_AFTER: Duration = Duration::from_secs(75);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Browser {
    Chrome,
    Edge,
}

impl Browser {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "chrome" => Some(Browser::Chrome),
            "edge" => Some(Browser::Edge),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Browser::Chrome => "chrome",
            Browser::Edge => "edge",
        }
    }

    /// The browser a foreground app name belongs to: "Google Chrome" and
    /// "Microsoft Edge" on macOS; the same, or the process name (`chrome`,
    /// `msedge`), on Windows.
    pub fn from_app(app: &str) -> Option<Self> {
        let a = app.trim().to_ascii_lowercase();
        let a = a.strip_suffix(".exe").unwrap_or(&a);
        if a == "msedge" || a.starts_with("microsoft edge") {
            Some(Browser::Edge)
        } else if a == "chrome" || a.starts_with("google chrome") {
            Some(Browser::Chrome)
        } else {
            None
        }
    }
}

/// The latest `tab` message from one browser's extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabState {
    pub browser: Browser,
    pub focused: bool,
    pub url: String,
    pub title: String,
    pub incognito: bool,
    pub audible: bool,
    pub tab_count: u32,
}

/// Apply the rules above. `tabs` holds only fresh state, one per browser.
pub fn combine(
    window: Option<WindowData>,
    tabs: &[TabState],
) -> (Option<WindowData>, Option<WebData>) {
    let Some(w) = window else {
        return (None, None);
    };
    let Some(browser) = Browser::from_app(&w.app) else {
        return (Some(w), None);
    };
    let Some(tab) = tabs.iter().find(|t| t.browser == browser) else {
        return (Some(w), None);
    };
    if tab.incognito {
        return (None, None);
    }
    if !tab.focused {
        return (
            Some(WindowData {
                app: w.app,
                title: String::new(),
            }),
            None,
        );
    }
    if tab.url.is_empty() {
        return (Some(w), None);
    }
    let web = WebData {
        url: tab.url.clone(),
        title: tab.title.clone(),
        incognito: false,
        audible: tab.audible,
        tab_count: tab.tab_count,
        browser: browser.as_str().into(),
    };
    (Some(w), Some(web))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(app: &str, title: &str) -> Option<WindowData> {
        Some(WindowData {
            app: app.into(),
            title: title.into(),
        })
    }

    fn tab(browser: Browser) -> TabState {
        TabState {
            browser,
            focused: true,
            url: "https://docs.example.com/guide".into(),
            title: "Guide".into(),
            incognito: false,
            audible: true,
            tab_count: 7,
        }
    }

    #[test]
    fn browser_names_on_macos_and_windows() {
        assert_eq!(Browser::from_app("Google Chrome"), Some(Browser::Chrome));
        assert_eq!(
            Browser::from_app("Google Chrome Beta"),
            Some(Browser::Chrome)
        );
        assert_eq!(Browser::from_app("chrome"), Some(Browser::Chrome));
        assert_eq!(Browser::from_app("chrome.exe"), Some(Browser::Chrome));
        assert_eq!(Browser::from_app("Microsoft Edge"), Some(Browser::Edge));
        assert_eq!(Browser::from_app("msedge"), Some(Browser::Edge));
        assert_eq!(Browser::from_app("Safari"), None);
        assert_eq!(Browser::from_app("Chromecast Helper"), None);
        assert_eq!(Browser::from_app("Edge Notes"), None);
    }

    #[test]
    fn focused_tab_adds_a_web_event_and_keeps_the_window() {
        let (w, web) = combine(
            win("Google Chrome", "Guide - Google Chrome"),
            &[tab(Browser::Chrome)],
        );
        assert_eq!(w, win("Google Chrome", "Guide - Google Chrome"));
        let web = web.unwrap();
        assert_eq!(web.url, "https://docs.example.com/guide");
        assert_eq!(web.title, "Guide");
        assert!(!web.incognito);
        assert!(web.audible);
        assert_eq!(web.tab_count, 7);
        assert_eq!(web.browser, "chrome");
    }

    #[test]
    fn incognito_drops_window_and_web() {
        let t = TabState {
            incognito: true,
            url: String::new(),
            title: String::new(),
            ..tab(Browser::Chrome)
        };
        assert_eq!(
            combine(win("Google Chrome", "Private title"), &[t]),
            (None, None)
        );
    }

    #[test]
    fn incognito_wins_even_if_a_url_slipped_through() {
        let t = TabState {
            incognito: true,
            ..tab(Browser::Edge)
        };
        assert_eq!(
            combine(win("Microsoft Edge", "Private title"), &[t]),
            (None, None)
        );
    }

    #[test]
    fn unfocused_while_in_front_blanks_the_title() {
        let t = TabState {
            focused: false,
            url: String::new(),
            title: String::new(),
            ..tab(Browser::Chrome)
        };
        assert_eq!(
            combine(win("Google Chrome", "Private title"), &[t]),
            (win("Google Chrome", ""), None)
        );
    }

    #[test]
    fn no_extension_state_passes_the_window_through() {
        assert_eq!(
            combine(win("Google Chrome", "Guide"), &[]),
            (win("Google Chrome", "Guide"), None)
        );
    }

    #[test]
    fn other_browsers_state_does_not_apply() {
        // Edge in front, only Chrome's extension reporting.
        assert_eq!(
            combine(win("Microsoft Edge", "Guide"), &[tab(Browser::Chrome)]),
            (win("Microsoft Edge", "Guide"), None)
        );
    }

    #[test]
    fn non_browser_app_is_unaffected_by_tab_state() {
        let t = TabState {
            incognito: true,
            ..tab(Browser::Chrome)
        };
        assert_eq!(
            combine(win("Code", "main.rs"), &[t]),
            (win("Code", "main.rs"), None)
        );
    }

    #[test]
    fn focused_without_an_address_makes_no_web_event() {
        let t = TabState {
            url: String::new(),
            ..tab(Browser::Chrome)
        };
        assert_eq!(
            combine(win("Google Chrome", "New Tab"), &[t]),
            (win("Google Chrome", "New Tab"), None)
        );
    }

    #[test]
    fn no_window_means_nothing() {
        assert_eq!(combine(None, &[tab(Browser::Chrome)]), (None, None));
    }
}
