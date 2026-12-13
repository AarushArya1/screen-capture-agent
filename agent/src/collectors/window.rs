//! Foreground window collector, backed by `active-win-pos-rs`.
//!
//! macOS: the crate gives the frontmost app (`NSWorkspace`). Its title choice
//! is unreliable: it takes the app's first window of at least 50 px, often an
//! untitled helper or overlay window. So the title comes from our own lookup
//! (`pick_title`): the app's frontmost normal-layer window that has a title.
//! `kCGWindowName` is only filled in with Screen Recording permission;
//! without it titles come back empty. Accessibility permission is not needed.
//! Windows: no permission needed; elevated windows may return empty titles.

use super::WindowSource;
use crate::schema::WindowData;

/// Apps that mean "no user window" (screen locked, login screen).
const NO_WINDOW_APPS: &[&str] = &["loginwindow", "LockApp.exe", "LockApp"];

#[derive(Debug, Default)]
pub struct SystemWindowSource;

impl WindowSource for SystemWindowSource {
    fn active_window(&mut self) -> Option<WindowData> {
        let w = with_autorelease_pool(active_win_pos_rs::get_active_window).ok()?;
        let app = if w.app_name.trim().is_empty() {
            w.process_path.file_stem()?.to_string_lossy().into_owned()
        } else {
            w.app_name
        };
        if NO_WINDOW_APPS.contains(&app.as_str()) {
            return None;
        }
        let title = platform::title_for_pid(w.process_id).unwrap_or(w.title);
        Some(WindowData { app, title })
    }

    fn titles_permitted(&mut self) -> Option<bool> {
        platform::titles_permitted()
    }
}

/// Poll from a long-lived background thread: drain the Objective-C objects
/// the macOS calls autorelease, or they accumulate for the thread's lifetime.
#[cfg(target_os = "macos")]
fn with_autorelease_pool<T>(f: impl FnOnce() -> T) -> T {
    extern "C" {
        fn objc_autoreleasePoolPush() -> *mut std::ffi::c_void;
        fn objc_autoreleasePoolPop(pool: *mut std::ffi::c_void);
    }
    // SAFETY: push/pop are balanced on the same thread around `f`.
    unsafe {
        let pool = objc_autoreleasePoolPush();
        let out = f();
        objc_autoreleasePoolPop(pool);
        out
    }
}

#[cfg(not(target_os = "macos"))]
fn with_autorelease_pool<T>(f: impl FnOnce() -> T) -> T {
    f()
}

#[cfg(target_os = "macos")]
mod platform {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        // macOS 10.15+. True if this process may read other apps' window titles.
        fn CGPreflightScreenCaptureAccess() -> bool;
    }

    pub fn titles_permitted() -> Option<bool> {
        // SAFETY: no arguments, no preconditions; only reads TCC state.
        Some(unsafe { CGPreflightScreenCaptureAccess() })
    }

    /// Title of the frontmost titled normal window of process `pid`.
    pub fn title_for_pid(pid: u64) -> Option<String> {
        use core_foundation::base::{CFType, TCFType};
        use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
        use core_foundation::number::CFNumber;
        use core_foundation::string::CFString;
        use core_graphics::window::{
            copy_window_info, kCGNullWindowID, kCGWindowLayer, kCGWindowListExcludeDesktopElements,
            kCGWindowListOptionOnScreenOnly, kCGWindowName, kCGWindowOwnerPID,
        };

        let list = copy_window_info(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
            kCGNullWindowID,
        )?;
        // SAFETY: the keys are immutable CFString constants owned by CoreGraphics.
        let (k_pid, k_layer, k_name) = unsafe {
            (
                CFString::wrap_under_get_rule(kCGWindowOwnerPID),
                CFString::wrap_under_get_rule(kCGWindowLayer),
                CFString::wrap_under_get_rule(kCGWindowName),
            )
        };
        let windows = list.iter().filter_map(|item| {
            let ptr = *item as CFDictionaryRef;
            if ptr.is_null() {
                return None;
            }
            // SAFETY: CGWindowListCopyWindowInfo returns an array of
            // CFDictionary; get rule retains it for the lifetime of `dict`.
            let dict: CFDictionary<CFString, CFType> =
                unsafe { CFDictionary::wrap_under_get_rule(ptr) };
            let num = |k: &CFString| {
                dict.find(k)
                    .and_then(|v| v.downcast::<CFNumber>())
                    .and_then(|n| n.to_i64())
            };
            let name = dict
                .find(&k_name)
                .and_then(|v| v.downcast::<CFString>())
                .map(|s| s.to_string());
            Some(super::WindowInfo {
                pid: num(&k_pid)?,
                layer: num(&k_layer)?,
                title: name,
            })
        });
        super::pick_title(windows, pid as i64)
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    pub fn titles_permitted() -> Option<bool> {
        None
    }

    pub fn title_for_pid(_pid: u64) -> Option<String> {
        None
    }
}

/// One entry of the on-screen window list, front to back.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowInfo {
    pub pid: i64,
    pub layer: i64,
    pub title: Option<String>,
}

/// The title of `pid`'s frontmost normal-layer (layer 0) window that has a
/// non-empty title. Untitled helper windows and floating panels are skipped.
/// `None` if the app has no titled window (or titles are not permitted).
pub fn pick_title(windows: impl IntoIterator<Item = WindowInfo>, pid: i64) -> Option<String> {
    windows
        .into_iter()
        .filter(|w| w.pid == pid && w.layer == 0)
        .find_map(|w| w.title.filter(|t| !t.trim().is_empty()))
}

/// Fake for tests: returns a scripted sequence, then repeats the last value.
#[derive(Debug, Default)]
pub struct ScriptedWindowSource {
    pub script: std::collections::VecDeque<Option<WindowData>>,
    last: Option<WindowData>,
}

impl ScriptedWindowSource {
    pub fn new(script: impl IntoIterator<Item = Option<WindowData>>) -> Self {
        ScriptedWindowSource {
            script: script.into_iter().collect(),
            last: None,
        }
    }
}

impl WindowSource for ScriptedWindowSource {
    fn active_window(&mut self) -> Option<WindowData> {
        if let Some(next) = self.script.pop_front() {
            self.last = next;
        }
        self.last.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wi(pid: i64, layer: i64, title: Option<&str>) -> WindowInfo {
        WindowInfo {
            pid,
            layer,
            title: title.map(str::to_string),
        }
    }

    #[test]
    fn skips_untitled_helper_windows_above_the_main_window() {
        // Shape observed on macOS 26: a status-level strip and several untitled
        // layer-0 overlays sit in front of the titled main window.
        let list = vec![
            wi(42, 26, Some("")),
            wi(42, 0, Some("")),
            wi(42, 0, Some("")),
            wi(7, 0, Some("Other App Window")),
            wi(42, 0, Some("Synthetic Project - main.rs")),
            wi(42, 0, Some("Synthetic Background Window")),
        ];
        assert_eq!(
            pick_title(list, 42).as_deref(),
            Some("Synthetic Project - main.rs")
        );
    }

    #[test]
    fn ignores_floating_layers_and_other_processes() {
        let list = vec![
            wi(42, 3, Some("Floating Palette")),
            wi(9, 0, Some("Not Mine")),
        ];
        assert_eq!(pick_title(list, 42), None);
    }

    #[test]
    fn no_titles_without_permission() {
        // Without Screen Recording, kCGWindowName is absent.
        let list = vec![wi(42, 0, None), wi(42, 0, None)];
        assert_eq!(pick_title(list, 42), None);
    }
}
