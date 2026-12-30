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
- 2026-12-19 — **(Aarush)** Ingest API in Python 3.12 + FastAPI, in `ingest/`. — Presidio and the reconstruction pipeline are Python.
- 2026-12-19 — **(Aarush)** Postgres in production, SQLite for tests and local work, through SQLAlchemy Core. CI runs the tests on both. — No Postgres needed to develop.
- 2026-12-19 — Postgres driver `pg8000` (BSD-3-Clause), not `psycopg` (LGPL, banned). Sync SQLAlchemy, not async. — Async SQLAlchemy needs `greenlet` (PSF-2.0 at the time of choosing); sync is simpler and fast enough here.
- 2026-12-19 — **(Aarush)** Python license gate (`tools/check_python_licenses.py`) also allows PSF-2.0, CNRI-Python, MIT-0, 0BSD and CC0-1.0. Pinned MPL-2.0 exceptions: `certifi==2026.11.20`, `tqdm==4.70.2` (via Presidio), in `ingest/license-exceptions.json`. — All are permissive or file-level copyleft used unmodified; any other MPL package fails CI.
- 2026-12-19 — Device tokens and enrollment codes are random, prefixed (`odt_`, `oec_`) and stored only as SHA-256 hashes. Codes are single-use and expire after 14 days. — A database leak exposes no usable credentials.
- 2026-12-19 — Batches are idempotent on `(device_id, batch_id)`, not `batch_id` alone. — One device cannot block another's batch ids.
- 2026-12-19 — A batch is rejected whole if any event has `redacted: false`, mismatches the token's identity, or fails the schema; incognito web events are dropped and counted. — Fail closed (§8.2, §12).
- 2026-12-19 — Presidio backstop uses `en_core_web_sm`, threshold 0.4, entities email, phone, person, card, IBAN, SSN, IP. URLs keep scheme and host; path segments and query parts are scrubbed one by one; URL credentials are dropped. — 0.4 is Presidio's score for phone numbers without context. Scanning a whole path missed emails in it. The host is needed for the §11 comparison.
- 2026-12-19 — Error responses and logs never echo submitted values. — §8.3.
- 2026-12-19 — Pipeline adapter exports ActivityWatch's export format, with bucket ids `<watcher>_<device_id>`. — Pipeline runs unchanged (§6); device id fixes the hostname split (§2).
- 2026-12-27 — On-device redactor (`agent/src/redact.rs`) applies §8.2 rules 1–6 in order to every closed event before it is buffered; the buffer refuses events not marked `redacted`. If the redactor can't be built or panics, nothing is stored and the tray shows "Redaction unavailable". — §5 "nothing is written to disk before redaction"; fail closed (§12).
- 2026-12-27 — ID thresholds: digit runs of 5+, alphanumeric tokens of 16+ that contain a digit, UUIDs. Card-shaped digit groups (16–19 digits) and dotted IPv4 addresses become `<ID>`. — Catches order numbers and tokens; leaves years, versions, dates and long words.
- 2026-12-27 — Phones: `+` international (8–15 digits), `(415) 555-0134`, grouped digits with 9–15 digits, and `555-0134`. Matches back off to the last whole digit group when the next character is a letter or digit. — Rust's regex has no lookahead; without the back-off, a phone followed by a digit-led token leaked (caught by the idempotence test).
- 2026-12-27 — Added beyond §8.2: home-directory user names (`/Users/<name>`, `/home/<name>`, `C:\Users\<name>`, and the same in `file://` URLs) become `<USER>`; URL credentials are dropped; `data:` and `javascript:` URLs keep only the scheme. — Editor titles and file URLs carry the OS user name; stricter only, no schema change.
- 2026-12-27 — An unparseable URL drops its event; `*.bank.com` also blocks `bank.com`; app names match case-insensitively without `.exe`; the default `url_param_allowlist` is empty. — Fail closed: an unparseable URL can't be checked against blocked domains, and search queries can be personal.
- 2026-12-27 — Unread counters are removed only when followed by whitespace or the end (`Inbox (16,221) - Mail`, `(3) Video`), so `report (2).pdf` keeps its number. A title-only app with an empty title stays empty. — Keeps file names; keeps the missing-permission signal visible.
- 2026-12-29 — Tray updates from the capture thread are posted to the UI thread (`run_on_main_thread`) instead of made directly; the capture thread does not publish status on shutdown; quitting waits at most 3 s for the capture thread (`CaptureHandle::stop`). — The full-day run hung on Quit: the exit handler waited for the capture thread while the capture thread's tray update waited for the UI thread. Open events were already saved, so no data was lost.
## Follow-ups

- SIGTERM (e.g. `launchctl stop`) skips Tauri's exit path, losing the in-memory open event (at most a few minutes). macOS logout/shutdown goes through the normal quit path. Handle signals before Phase 5.
- Lock screen and sleep are detected by polling (`loginwindow`, gaps between polls), not OS notifications. Revisit if the Gate 1 comparison shows boundary errors.
- `pick_title` can return a background window's title when the focused window of the same app is untitled. Measure in the Gate 1 comparison.
- Ingest: switch from `create_all` to Alembic migrations before the first pilot.
- Ingest: add Postgres row-level security as a second layer behind the app's `tenant_id` filters.
- Ingest: the small spaCy model can tag a whole title as PERSON (e.g. "Name - App" becomes `<PERSON>`). Measure title loss in the Gate 2 benchmark; consider `en_core_web_lg`.
- Ingest: confirm `export-aw` output against the pipeline's actual loader (PROJECT_CONTEXT.md is not in this repo).
- Ingest: device heartbeat endpoint (extension missing, permission missing) not built yet (§5).
- Ingest: admin auth is the CLI with database access; a web admin API needs its own auth design.
- Redactor: names and other free text in titles are not detected on the device (only by the server's Presidio pass). Measure what reaches the server in the Gate 2 benchmark.
- Redactor: incognito *window* titles (not tab events) are still recorded until the extension reports incognito state.
- Redactor: rows written during Phase 1 testing are still unredacted in the local buffer; the uploader must never send `redacted = 0` rows (the server also rejects them).
- Redactor: policy fields come from the §7 defaults until the uploader fetches tenant policy.
- `cargo deny check advisories` reports RUSTSEC-2026-0543 (chrono unmaintained, no vulnerability). CI only gates licenses/bans/sources. Consider moving to `jiff` or `time` (both MIT OR Apache-2.0).
- The tray app used 66 MB RSS at the end of the 2026-12-29 full-day run, above the ~50 MB budget (§3). The 12 MB figure came from the probe harness, not the tray app. Measure the tray app over a day and trim (e.g. avoid creating the webview until About is opened).
