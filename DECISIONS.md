# Decisions

One line each: date, decision, why. Newest last.

- 2026-12-10 — Rust + Tauri v2 (pinned `tauri =2.13.0`, `tauri-build =2.8.0`), not Tauri 3.0 alpha. — The brief specifies Tauri v2; 3.0 is pre-release.
- 2026-12-10 — Repo root is this repository (`screen-capture-agent`); it plays the role of `orcapo-agent/` in §9. — Avoids an extra nesting level.
- 2026-12-10 — Core logic lives in a Tauri-free library (`orcapo_agent`), with the tray app in `main.rs`. — Lets merge, buffer and capture be tested with fakes (§12).
- 2026-12-10 — Added `capture.rs` (not in the §9 layout) for the collect → merge → buffer loop. — Keeps `main.rs` to UI wiring.
- 2026-12-10 — Capture loop runs on one std thread with a 1 s timer, with no async runtime yet. — Lowest overhead; `tokio` comes in with the uploader (Phase 3).
- 2026-12-10 — `device_id` is a random UUID v4 created on first run and stored in the buffer's `meta` table. — §6.2: never derived from the hostname. Enrollment (Phase 3) will reuse it.
- 2026-12-10 — Merger releases a window event only once it ends before the last input time, and holds the newest event back as a flicker anchor. — If the user turns out to be idle, nothing recorded after the last input may survive (§6.3). Events stay in memory for at most a few minutes.
- 2026-12-10 — Gaps between polls greater than the merge window (or the clock going backwards) close all events at the last known active time. — Covers sleep, lid close, stalls and clock changes without OS notifications in Phase 1.
- 2026-12-10 — The macOS lock screen (`loginwindow`) and Windows `LockApp` count as "no window". — A locked screen is not activity.
- 2026-12-10 — If the idle source fails, record nothing and show an error in the tray. — Fail closed (§12): without idle state we would overcount.
- 2026-12-10 — Phase 1 stores events with `redacted: false`; there is no uploader yet. — The redactor arrives in Phase 2. The uploader must refuse any event with `redacted: false`.
- 2026-12-10 — Buffer encryption at rest (§8.3) is deferred to Phase 3 (with enrollment and keychain). — Nothing leaves the device before then.
- 2026-12-10 — Bundle identifier `com.orcapo.agent`. — Placeholder; confirm Orcapo's real domain before signing.
- 2026-12-10 — Each macOS poll runs inside an Objective-C autorelease pool. — A 20,000-poll soak shows flat memory (~12 MB RSS) with it.
- 2026-12-10 — **(Aarush)** Allow the 5 MPL-2.0 crates Tauri v2 depends on through pinned `cargo-deny` exceptions, used unmodified: `cssparser@0.38.0`, `cssparser-macros@0.7.1`, `selectors@0.41.0`, `dtoa-short@0.3.5` (compile-time only, via `tauri-utils` → `dom_query`) and `option-ext@0.2.0` (ships, via `dirs`). — Unavoidable with Tauri v2; MPL is file-level copyleft and leaves Orcapo code proprietary. A version bump or any other MPL crate fails CI.
- 2026-12-10 — **(Aarush)** macOS titles come from our own lookup (`pick_title`): the frontmost layer-0 window of the frontmost app that has a title. `active-win-pos-rs` stays for the app name. Adds `core-foundation 0.10.1` and `core-graphics 0.25.0` (MIT OR Apache-2.0, already in the tree via Tauri) as direct macOS deps. — The crate picked untitled helper windows: 0/20,000 polls had titles before, 20,000/20,000 after. Still needs only Screen Recording.

## Follow-ups

- SIGTERM (e.g. `launchctl stop`) skips Tauri's exit path, losing the in-memory open event (at most a few minutes). macOS logout/shutdown goes through the normal quit path. Handle signals before Phase 5.
- Lock screen and sleep are detected by polling (`loginwindow`, gaps between polls), not OS notifications. Revisit if the Gate 1 comparison shows boundary errors.
- `pick_title` can return a background window's title when the focused window of the same app is untitled. Measure in the Gate 1 comparison.
