# Orcapo capture agent

A small, always-on desktop agent that records **metadata about work**: the
foreground app, the window title, the browser's URL and tab title, and idle
time. It filters and redacts that data on the laptop, then uploads it to
Orcapo's ingest API. Orcapo uses it to map how teams work, so it can recommend
and set up AI tools for them.

Events have the same shape as ActivityWatch events, so Orcapo's existing
workflow-reconstruction pipeline can read them unchanged.

**It never records keystrokes, screenshots, audio or the clipboard.** No
personal data leaves the laptop unredacted.

The full brief is in [`CAPTURE_AGENT_CONTEXT.md`](CAPTURE_AGENT_CONTEXT.md),
and every design decision is logged in [`DECISIONS.md`](DECISIONS.md).

## How it works

```
Browser extension ──native messaging──► Native host ──local socket/pipe──┐
                                                                         ▼
                Agent (Rust + Tauri tray app)
                collect → merge → policy filter → redact → SQLite buffer → upload
                                                                           │ HTTPS
                                                                           ▼
                                           Ingest API (Python + FastAPI)
                                           Presidio second pass → per-tenant store
```

- **Collect:** the agent checks the foreground window and idle time every
  second. The extension reports the active tab.
- **Merge:** one-second samples are joined into events, quick flickers are
  removed, and time away from the keyboard is split out.
- **Policy filter:** nothing is recorded outside work hours (weekdays
  08:00–19:00 by default), while the employee has paused capture, or when the
  admin has turned capture off.
- **Redact:** emails, phone numbers, IDs, home-folder user names, URL query
  strings and blocked apps or domains are stripped. Private browsing is dropped
  entirely.
- **Buffer:** only redacted events are written to disk. If anything is
  uncertain, nothing is recorded (fail closed).

## Repository layout

| Path | What it is |
| --- | --- |
| `agent/` | Rust agent: collectors, merger, policy filter, redactor, SQLite buffer, tray app |
| `native-host/` | Small Rust program the browser starts; forwards extension messages to the agent |
| `extension/` | Manifest V3 extension for Chrome and Edge, in TypeScript |
| `ingest/` | Ingest API: enrollment, event batches, tenant policy, admin CLI |
| `tools/` | License gates for Python and npm packages, notice template, icons |
| `docs/` | Third-party notices |

## Status

| Phase | What | Status |
| --- | --- | --- |
| 1 | Collectors, merger, buffer, tray app | Done; full-day run passed |
| 2 | Redactor, policy filter, browser extension, native host | Redactor, policy filter and extension merged; native host in review. Still to do: "recorded today" view, then the Gate 1 comparison with ActivityWatch |
| 3 | Enrollment and uploader in the agent | Server side built; agent side not started |
| 4 | Multi-day side-by-side run, Gate 2 | Not started |
| 5 | Signing, auto-update, installers | Not started |

## Getting started

You need Rust (stable), Node 24 and [uv](https://docs.astral.sh/uv/).

**Agent (macOS or Windows)**
```sh
cargo run --release -p orcapo-agent
```
On macOS, give the terminal you launch it from **Screen Recording**
permission, or window titles come back empty. Quit from the menu-bar icon so
the current event is saved. Events are stored in
`~/Library/Application Support/com.orcapo.agent/buffer.sqlite3`.

**Browser extension and native host:** see
[`extension/README.md`](extension/README.md) and
[`native-host/README.md`](native-host/README.md).

**Ingest API:** see [`ingest/README.md`](ingest/README.md).

## Checks

These run in CI on every pull request (macOS, Windows and Linux):

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
cargo deny check licenses bans sources

cd extension && npm ci && npm run licenses && npm run typecheck && npm test
cd ingest && uv run pytest
```

Tests use synthetic data only. Never put real activity data in tests,
fixtures or commits.

## Licensing rules

- **Permissive dependencies only:** MIT, Apache-2.0, BSD, ISC, Zlib,
  Unicode-DFS or public domain. A few exceptions are pinned to exact versions
  and recorded in `deny.toml` and `ingest/license-exceptions.json`.
- **No copied source:** never copy code from ActivityWatch, Screenpipe, Kimai
  or solidtime.
- **No PM4Py in product code:** it's AGPL, so it must never be imported into
  the ingest API or any product service.

The Orcapo code itself is proprietary.
