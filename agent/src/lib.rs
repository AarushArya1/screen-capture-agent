//! Orcapo capture agent core. Platform-independent and Tauri-free so it can
//! be tested with fakes; the tray app lives in `main.rs`.

pub mod buffer;
pub mod capture;
pub mod collectors;
pub mod merge;
pub mod policy;
pub mod redact;
pub mod schema;
