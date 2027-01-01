//! Collectors (CAPTURE_AGENT_CONTEXT.md §5, component 1).
//!
//! Platform code sits behind the `WindowSource` and `IdleSource` traits so
//! macOS, Windows and test fakes share the same pipeline (§12).

pub mod browser;
pub mod browser_ipc;
pub mod idle;
pub mod window;

use crate::schema::WindowData;

#[derive(Debug, thiserror::Error)]
pub enum CollectError {
    #[error("idle time unavailable: {0}")]
    Idle(String),
}

/// The foreground window, read once per poll.
pub trait WindowSource: Send {
    /// `None` when there is no usable foreground window (locked screen, the
    /// platform call failed). Never fails the pipeline.
    fn active_window(&mut self) -> Option<WindowData>;

    /// Whether window titles can be read at all (macOS Screen Recording
    /// permission). `None` if the platform cannot tell.
    fn titles_permitted(&mut self) -> Option<bool> {
        None
    }
}

/// Seconds since the last keyboard or mouse input.
pub trait IdleSource: Send {
    fn idle_seconds(&mut self) -> Result<f64, CollectError>;
}
