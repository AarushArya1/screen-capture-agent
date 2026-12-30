# Orcapo Capture Agent: Context for AI Coding Agents

Read this file fully before writing code. It is the brief for building Orcapo's own activity-capture agent, a replacement for ActivityWatch in Orcapo's product. If anything here conflicts with what you find in the code or on a real machine, trust what you observe, tell Aarush, and update this file.

Companion files (if present in the repo): `PROJECT_CONTEXT.md` (the reconstruction pipeline and data formats), `BENCHMARK_PLAN.md` and `BENCHMARK_IMPLEMENTATION.md` (how the pipeline was evaluated).

---

## 1. TL;DR

- **What:** a small, always-on desktop agent that records *metadata about work* (foreground app, window title, browser URL and tab title, idle state), filters and redacts it on the device, and uploads it to an Orcapo ingest API.
- **Why:** Orcapo maps how employees work so it can recommend and set up AI tools. A benchmark showed that an LLM can reconstruct workflows from exactly this metadata (94% label accuracy on unseen data, about $0.22 per person per day), with no screenshots or keystrokes. Orcapo wants to own the capture layer instead of depending on a fork of ActivityWatch (MPL-2.0).
- **Stack:** Rust + Tauri agent, MIT or MIT/Apache-2.0 libraries only, an Orcapo-written Manifest V3 browser extension, and a small ingest API.
- **Hard rules:** no copyleft code (§4), no personal data leaves the laptop unredacted (§8), no keystrokes, screenshots, audio or clipboard, ever.
- **Output format:** events in the same shape as ActivityWatch, so the existing pipeline runs unchanged (§6).

---

## 2. Background

**Orcapo** (Orca21 Labs, Berkeley SkyDeck Batch 22) helps companies adopt AI: it tests new AI tools on a team's own past work, sets up what wins, and trains each person. Mapping how people work today is done with surveys and interviews; this agent makes that mapping passive.

**What exists already:**
- A research pipeline that reads an ActivityWatch export, cleans and merges events into segments, redacts them, and runs two methods (sequence mining, LLM inference) to produce tasks, steps and repeated workflows. The LLM method won clearly.
- A benchmark of 27 hand-logged tasks over 17 days. Use it to check the new agent: the agent's data should give the same results as ActivityWatch's data (§11).

**What ActivityWatch taught us about the data** (design for these from the start):
- Chrome activity appears twice (window watcher and web watcher). The new agent should produce one clean record per moment.
- Tab switching produces thousands of sub-second events. Merge on the device (§6.3).
- The web watcher keeps reporting the open tab while the user is away. Idle state must gate everything.
- Bucket names included the network hostname, which changed between Wi-Fi networks and split the data. Use a stable `device_id` instead.
- Times are UTC; the logs were Pacific. Keep UTC everywhere and send the device's time zone separately.
- Window titles leaked contact names (Messages), email addresses (Gmail titles) and order URLs (DoorDash). Redaction must catch these (§8).

---

## 3. Scope

### Must do (version 1)
1. Record foreground app, window title, browser URL and tab title, and active/idle state, each with a start time and duration.
2. Run on **macOS and Windows**. Linux is optional (Tauri and the libraries support it; don't spend time on it until asked).
3. Apply the tenant policy on the device: enrolled hours, blocked apps and domains, incognito excluded, pause.
4. Redact emails, phone numbers, long ID-like tokens, URL query strings, and messaging-app titles before anything is stored for upload.
5. Buffer events locally when offline; upload in batches with retry.
6. Show the employee that capture is on (tray icon), a pause button, and a "recorded today" view of the redacted events exactly as they will be uploaded.
7. Start at login, update itself (signed updates), and install silently through MDM (Jamf for macOS, Intune for Windows).

### Will not do
- No keystroke logging, screenshots, screen recording of content, audio, clipboard, or file contents.
- No analysis on the device and no local web dashboard.
- No per-person productivity scores anywhere in the agent.
- No inbound network ports on the device.

### Success criteria
- Same-day agreement with ActivityWatch: same foreground app in at least 95% of active minutes (§11).
- Rerunning the frozen LLM method on the agent's data gives label accuracy and step recall within a few points of the ActivityWatch results.
- Idle CPU under 1%, memory under about 50 MB.
- Zero planted sensitive strings reach the server.

---

## 4. Licensing rules (non-negotiable)

Orcapo's code must stay proprietary. Only permissive dependencies are allowed.

- **Allowed:** MIT, Apache-2.0, MIT OR Apache-2.0, BSD-2/3-Clause, ISC, Zlib, Unicode-DFS, public domain (e.g. SQLite).
- **Not allowed:** GPL, LGPL, AGPL, MPL, SSPL, BUSL, "commercial use requires a license", or no license.
- **Never copy source from ActivityWatch** (MPL-2.0), Screenpipe (commercial license), Kimai or solidtime (AGPL). Reading their docs to understand behavior is fine; write code from this spec.
- **PM4Py is AGPL-3.0.** It is part of the research pipeline only; never import it into the ingest API or any product service.
- **Enforce it in CI:** `cargo-deny` with an allow-list for Rust; a license checker (e.g. `license-checker` or `license-report`) for the extension and any Node tooling; a check for Python services. A disallowed license fails the build.
- **Before adding any dependency:** state its name, version, license and why it's needed in the PR description. Prefer the standard library or an already-approved crate.
- Ship a third-party notices file in every build (generated, e.g. `cargo-about`).

### Approved building blocks
| Component | Library | License |
|---|---|---|
| App shell, tray, installers | Tauri v2 | MIT or Apache-2.0 |
| Start at login, auto-update | Tauri `autostart` and `updater` plugins | Tauri plugins workspace; confirm per plugin in `cargo-deny` |
| Active window | `active-win-pos-rs` | MIT or Apache-2.0 |
| Idle time | `user-idle` | MIT or Apache-2.0 |
| Local buffer | `rusqlite` (with `bundled`) | MIT (SQLite: public domain) |
| Serialization | `serde`, `serde_json` | MIT or Apache-2.0 |
| HTTP client | `reqwest` (rustls TLS) | MIT or Apache-2.0 |
| Async runtime | `tokio` | MIT |
| Regex redaction | `regex` | MIT or Apache-2.0 |
| Logging | `tracing` | MIT |
| Server-side redaction | Microsoft Presidio | MIT |

If a listed crate turns out not to work on a platform (e.g. missing titles), say so and propose an alternative with its license before switching.

> **Observed and decided 2026-12-10 (see `DECISIONS.md`):**
> - Tauri v2.13 pulls in MPL-2.0 crates. `cssparser`, `cssparser-macros`, `selectors` and `dtoa-short` are compile-time only. `option-ext` 0.2.0 ships in the binary (through `dirs`). Aarush approved these 5, pinned by version, as `cargo-deny` exceptions. Any other MPL crate still fails CI.
> - `active-win-pos-rs` 0.11 on macOS returns the first ≥ 50 px window of the frontmost app, which is often an untitled helper window, so titles came back empty even with permission granted. Titles now come from our own lookup using `core-foundation`/`core-graphics` (MIT OR Apache-2.0); the crate still supplies the app name.

---

## 5. Architecture

```
EMPLOYEE LAPTOP (agent)                                   ORCAPO CLOUD
┌─────────────────────────────┐
│ Browser extension (MV3)     │──native messaging──┐
└─────────────────────────────┘                    │
┌─────────────────────────────┐                    ▼
│ Native messaging host       │──local IPC──► ┌──────────────────────┐
└─────────────────────────────┘               │ Agent core (Rust)    │
                                              │  collectors          │
                                              │  merge (heartbeat)   │
                                              │  policy filter       │
                                              │  redaction           │
                                              │  SQLite buffer       │      ┌───────────────────────┐
                                              │  uploader ───HTTPS───┼────► │ Ingest API            │
                                              │  tray UI (Tauri)     │◄──── │  policy + enrollment  │
                                              └──────────────────────┘      │ Presidio second pass  │
                                                                            │ Event store (tenant)  │
                                                                            │ Reconstruction pipeline│
                                                                            └───────────────────────┘
```

### Components
| # | Component | Responsibility |
|---|---|---|
| 1 | **Collectors** | Poll the active window every 1 s; read idle seconds every 1 s; receive tab events from the extension |
| 2 | **Merger** | Turn polls into events: extend the current event while data is unchanged (§6.3) |
| 3 | **Policy filter** | Drop events outside enrolled hours, while paused, in incognito, or matching blocked apps/domains |
| 4 | **Redactor** | Apply the rules in §8.2 to titles and URLs |
| 5 | **Buffer** | Append redacted events to SQLite; mark uploaded; delete after confirmed upload |
| 6 | **Uploader** | Batch, compress, send with retry and backoff; pull tenant policy |
| 7 | **Tray UI** | Status, pause/resume, "recorded today" view, about/licenses screen |
| 8 | **Browser extension** | Report active tab URL, title, incognito, audible, tab count on change |
| 9 | **Native messaging host** | Tiny binary Chrome/Edge launch; forwards extension messages to the agent core over local IPC |
| 10 | **Ingest API** | Authenticate devices, validate schema, second-pass redaction, store per tenant, serve policy |

### Order of processing (on the device)
`collect → merge → policy filter → redact → buffer → upload`. Nothing is written to disk before the policy filter and redaction run. The only unredacted data is the in-memory current event.

### Browser integration
- Manifest V3 extension for Chrome and Edge, using `chrome.tabs` and `chrome.windows` events (activated, updated, focus changed) plus a periodic check.
- Communicate with the agent through **native messaging** (`chrome.runtime.connectNative`): Chrome launches a registered host binary and exchanges JSON messages over stdin/stdout, each prefixed with a 32-bit length in native byte order. The host forwards messages to the agent core over a **Unix domain socket (macOS) or named pipe (Windows)**. No TCP ports.
- Register the host with a manifest file (per-browser location on macOS; registry key on Windows) restricted to the extension's ID through `allowed_origins`.
- Enterprise install: force-install the extension through Chrome/Edge policy (`ExtensionInstallForcelist`), pushed by MDM.
- If the extension is missing, the agent still records window titles; flag the device in its heartbeat so admins can fix it.

---

## 6. Event schema

### 6.1 Format
The same shape as ActivityWatch events (timestamp, duration, data) plus tenant fields. One JSON object per event:

```json
{
  "schema_version": 1,
  "tenant_id": "acme",
  "device_id": "d-7f3a",
  "user_id": "u-19c2",
  "source": "window",
  "timestamp": "2026-12-08T21:12:09.000Z",
  "duration": 22.0,
  "data": {"app": "Google Chrome", "title": "SQL self-join query - Claude"},
  "redacted": true,
  "agent_version": "1.0.0"
}
```

| `source` | `data` fields | ActivityWatch equivalent |
|---|---|---|
| `window` | `app`, `title` | `aw-watcher-window` |
| `web` | `url`, `title`, `incognito`, `audible`, `tabCount`, `browser` | `aw-watcher-web-chrome` |
| `afk` | `status`: `"afk"` or `"not-afk"` | `aw-watcher-afk` |
| `pause` | none (`{}`); timestamp and duration cover the pause | none (left out of the ActivityWatch export) |
| `editor` (later) | `project`, `language`, `file` | IDE watchers |

### 6.2 Field rules
- `timestamp`: UTC, ISO 8601 with milliseconds and `Z`. Never local time.
- `duration`: seconds, float, ≥ 0.
- `device_id`: random UUID generated at enrollment, stored locally. Never derived from hostname or network.
- `user_id`: pseudonymous ID issued at enrollment. The mapping to a real person stays with the client's admin, never in event data.
- Device time zone (IANA name, e.g. `America/Los_Angeles`) is sent once per upload batch in the batch envelope, not per event.
- Bump `schema_version` for any breaking change; the ingest API accepts the current and previous version.

### 6.3 Merging (heartbeat)
- Each poll produces a candidate `(source, data)`. If it equals the current open event's data and the gap since the last poll is below the merge window (default 2 s), extend the open event's duration. Otherwise close the open event and start a new one.
- Drop closed events shorter than a minimum (default 1 s) only if they sit between two identical events (a flicker); otherwise keep them, since quick switches are real signal.
- When the user goes idle (no input for the idle threshold, default 180 s), close window and web events at the moment input stopped, and open an `afk` event.
- On sleep, lock or shutdown, close all open events at the last known active time.

### 6.4 Upload batch envelope
```json
{"schema_version": 1, "device_id": "d-7f3a", "timezone": "America/Los_Angeles",
 "agent_version": "1.0.0", "batch_id": "uuid", "events": [ ... ]}
```
`batch_id` makes uploads idempotent: the server ignores a batch it has already stored.

---

## 7. Configuration and policy

Tenant policy is set by the client admin, served by the ingest API, cached on the device, and refreshed at start-up and every hour. The agent must work with the cached copy if offline.

```json
{
  "policy_version": 3,
  "capture_enabled": true,
  "work_hours": {"days": ["mon","tue","wed","thu","fri"], "start": "08:00", "end": "19:00"},
  "blocked_apps": ["1Password", "Signal"],
  "blocked_domains": ["*.bank.com", "mail.personal.example"],
  "title_only_apps": ["Messages", "WhatsApp", "Slack"],
  "url_param_allowlist": ["q", "keywords"],
  "idle_threshold_seconds": 180,
  "upload_interval_seconds": 300,
  "max_pause_minutes": 120
}
```

- `title_only_apps`: record the app name only; replace the title with `<REDACTED_TITLE>`. Messaging titles are usually a person's name.
- Pause by the employee: no events recorded until resumed (or an admin-set maximum pause ends). Record a `pause` marker with no data so analysts know the gap is intentional.
- Defaults if no policy is available: capture during 08:00–19:00 local on weekdays, nothing blocked, `title_only_apps` as above.
- **Decided 2026-12-29 (Aarush):** the pause marker is an event with `source: "pause"` and empty `data`, kept at `schema_version` 1 because no agent had been deployed. `max_pause_minutes` (1–1440, optional; absent means no limit) ends a pause automatically.

---

## 8. Privacy and security

### 8.1 Principles
- Collect the minimum: app, title, URL, idle state. Nothing else.
- Redact on the device; the server pass is a backstop, not the main defense.
- The employee can always see that capture is on, pause it, and see what was recorded.

### 8.2 On-device redaction rules (in this order)
1. **Incognito/private windows:** drop the event entirely.
2. **Blocked apps/domains:** drop the event.
3. **Title-only apps:** keep `app`, replace `title`.
4. **URLs:** keep scheme, host and path; drop the fragment; drop all query parameters except the allow-list; replace path segments that look like IDs (long hex, UUIDs, 16+ character alphanumeric tokens, long digit runs) with `<ID>`.
5. **Titles and URLs:** replace emails with `<EMAIL>`, phone numbers with `<PHONE>`, and long ID-like tokens with `<ID>`.
6. **Unread counters:** normalize patterns like `Inbox (16,221)` to `Inbox`.

Keep the rules in one module with unit tests for each rule, using **synthetic strings only**. Record counts per rule (not values) for diagnostics.

### 8.3 Security
- HTTPS only (rustls), with the API host pinned in config. Per-device bearer token issued at enrollment; admins can revoke it.
- Encrypt the SQLite buffer at rest using a key stored in the OS keychain (macOS Keychain, Windows DPAPI/Credential Manager). Delete rows after the server confirms the batch.
- Signed and notarized builds: Apple Developer ID + notarization; Windows Authenticode. Updates signed with the Tauri updater key.
- No inbound ports; local IPC sockets/pipes restricted to the current user.
- Logs contain counts, IDs and errors only, never titles or URLs.

### 8.4 Platform permissions
- **macOS:** reading other apps' window titles needs Screen Recording permission on recent macOS versions, and some APIs need Accessibility. Verify exactly which ones `active-win-pos-rs` needs, document them, and detect a missing permission (titles come back empty) so the tray shows a fix-it prompt. For MDM deployments, document the PPPC (Privacy Preferences Policy Control) profile; note that macOS lets MDM pre-approve Accessibility but only lets standard users allow Screen Recording themselves, so verify the current rules and state them in the admin guide.
- **Windows:** no special permission for window titles; elevated-privilege windows may return empty titles, which is acceptable.
- **Verified 2026-12-10 (macOS 26.5):** titles are read from `CGWindowListCopyWindowInfo` (`kCGWindowName`), which needs **Screen Recording** only. Accessibility is not used. The agent checks the permission with `CGPreflightScreenCaptureAccess()` and shows it in the tray.

---

## 9. Repository layout

```
orcapo-agent/
├── CAPTURE_AGENT_CONTEXT.md      # this file
├── DECISIONS.md                  # short log of decisions and why
├── deny.toml                     # cargo-deny license allow-list
├── agent/                        # Tauri app (Rust)
│   ├── src/
│   │   ├── main.rs
│   │   ├── collectors/{window.rs, idle.rs, browser_ipc.rs}
│   │   ├── merge.rs
│   │   ├── policy.rs
│   │   ├── redact.rs
│   │   ├── buffer.rs
│   │   ├── upload.rs
│   │   ├── enroll.rs
│   │   └── schema.rs
│   ├── ui/                       # tray menu + "recorded today" view
│   └── tests/
├── native-host/                  # small Rust binary launched by the browser
├── extension/                    # Manifest V3 extension (TypeScript)
├── ingest/                       # ingest API service
├── tools/
│   ├── aw_compare/               # compares agent data with an ActivityWatch export (§11)
│   └── synthetic/                # synthetic event generators for tests
└── docs/
    ├── admin-guide.md            # install, MDM profiles, permissions
    └── THIRD_PARTY_NOTICES.md    # generated
```

Ingest API language is open (Rust with `axum`, or Python with FastAPI to sit next to the existing pipeline). Pick one, record it in `DECISIONS.md`, and check its dependency licenses the same way.

---

## 10. Build phases

Each phase ends with something that runs. Don't start a phase until the previous one's checks pass.

| Phase | Weeks (estimate) | Deliverables | Done when |
|---|---|---|---|
| 1. Foundations | 1–2 | Repo, CI (build, tests, `cargo-deny`), `schema.rs`, Tauri tray shell, window + idle collectors, merger, SQLite buffer | Agent runs a full day on macOS writing merged events locally; unit tests pass |
| 2. Browser and policy | 3–4 | MV3 extension, native host + IPC, policy filter, redactor, "recorded today" view | **Gate 1:** one day of agent data matches ActivityWatch (§11) |
| 3. Upload and backend | 5–6 | Enrollment, uploader with retry and idempotent batches, ingest API, Presidio pass, per-tenant store, adapter into the pipeline | Events from two devices arrive, deduplicated, and the pipeline runs on them |
| 4. Validation | 7–8 | 3–5 day side-by-side run, benchmark rerun, leak/resource/failure tests, Windows build | **Gate 2:** benchmark holds within a few points; zero leaks |
| 5. Pilot-ready | 9–10 | Signing and notarization, auto-update, MDM install docs and profiles, admin guide, notices screen | First client pilot can be installed by their IT |

Until Gate 2 passes, pilots can keep running on ActivityWatch.

---

## 11. Testing and validation

### Automated (every commit, synthetic data only)
- Redaction: one test per rule, plus a planted-strings test that must produce zero leaks.
- Policy: hours, blocked apps/domains, incognito, pause.
- Merger: identical polls merge; a switch closes the event; idle closes events at the last input time; sleep/wake.
- Schema: every emitted event validates against the schema; timestamps are UTC.
- Uploader: retry with backoff; duplicate `batch_id` is accepted once; offline for 24 h loses nothing.

### Side-by-side check against ActivityWatch (`tools/aw_compare`)
Run both agents on the same laptop for 3–5 working days, then compare per minute:
- Same foreground app in ≥ 95% of active minutes; list every disagreement with its cause.
- Idle boundaries within the idle threshold.
- Same URL host for browser minutes in ≥ 95% of cases (after normalizing both sides).

### Benchmark rerun
Aarush logs tasks for those days as before. Run the **frozen** LLM method on both data sources and compare label accuracy, task recall and step recall. Report both numbers side by side; don't tune the method on the new data.

### Manual (real machines, every release)
macOS and Windows; multiple monitors; full-screen apps; remote desktop; laptop sleep and lid close; network loss; clock/time-zone change; update during upload; permission revoked mid-day.

### Resource budget
Measure over a full workday: idle CPU < 1%, memory < ~50 MB, upload volume per day (report it; expected to be small after merging).

---

## 12. Conventions for the coding agent

- **Work in small, reviewable steps:** one component per session; open a PR with a short description, the tests added, and any new dependency with its license.
- **Tests first** for redaction, policy and merge logic.
- **Never use real activity data** in tests, fixtures, prompts or commits. Generate synthetic events.
- **Never paste or reproduce code from ActivityWatch** or any copyleft project. If you're unsure where an approach came from, rewrite it from the spec.
- **No new data fields** without updating §6 and bumping `schema_version` if breaking.
- **Fail closed:** if redaction or policy loading fails, don't record or upload; surface the error in the tray.
- **Platform code behind traits** (`WindowSource`, `IdleSource`) so macOS, Windows and test fakes share the same pipeline.
- **Log decisions** in `DECISIONS.md` (one line each: date, decision, why).
- **Ask Aarush before:** changing the schema, adding a capture signal, choosing the ingest API language, adding a paid service, or anything that changes what employees see.

---

## 13. Open decisions

- Rust + Tauri (recommended) or Electron + `get-windows` (MIT) if the team prefers JavaScript.
- Ingest API language: Rust (`axum`) or Python (FastAPI) next to the pipeline.
- First platforms for pilots: macOS, Windows, or both.
- Whether version 1 includes an editor/IDE watcher.
- PM4Py: drop it from the pipeline, reimplement the parts used, or buy its commercial license.
- Signing: Apple Developer account and Windows code-signing certificate owner.
- Data retention for raw events on the server (e.g. 30 days, then keep only workflow summaries).

---

## 14. References

- Tauri: https://github.com/tauri-apps/tauri · plugins: https://v2.tauri.app/plugin/autostart/, https://v2.tauri.app/plugin/updater/
- active-win-pos-rs: https://crates.io/crates/active-win-pos-rs
- user-idle: https://crates.io/crates/user-idle
- rusqlite: https://github.com/rusqlite/rusqlite
- Presidio: https://github.com/data-privacy-stack/presidio
- get-windows (Node alternative): https://github.com/sindresorhus/get-windows
- Chrome native messaging: https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging
- PM4Py licensing (AGPL-3.0): https://processintelligence.solutions/pm4py
- Build plan doc (architecture diagram, risks): https://claude.ai/artifact/DNFqpG5Pq7LhCQbRfqsZv1
