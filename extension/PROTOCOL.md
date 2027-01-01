# Extension ↔ agent protocol (version 1)

How the browser extension reports tab state to the agent
(CAPTURE_AGENT_CONTEXT.md §5, "Browser integration"). All three parts are
built: the extension (`extension/`), the native host (`native-host/`) and the
agent side (`agent/src/collectors/browser.rs`, `browser_ipc.rs`).

```
extension ──native messaging──► native host ──Unix socket / named pipe──► agent core
```

## Transport

- The extension calls `chrome.runtime.connectNative("com.orcapo.agent")`.
  The host name follows the placeholder bundle id and changes with it.
- Chrome starts the host and writes each message to its stdin as UTF-8 JSON,
  prefixed with its length as a 32-bit unsigned integer in native byte
  order. The host never needs to reply.
- The host forwards each message unchanged, in the same framing, to the agent
  over a socket or pipe that only the current user can write to. No TCP ports.
  - macOS: `~/Library/Application Support/com.orcapo.agent/ipc/browser.sock`
    (folder 0700, socket 0600).
  - Windows: `\\.\pipe\com.orcapo.agent.browser.<user>` (inbound only, no
    remote clients).
- If the agent isn't running, the host drops messages and retries every 5 s,
  so the browser keeps it running. After reconnecting it sends the latest
  `hello` first.
- If the host is missing or exits, the extension retries after 30 s, doubling
  up to 10 minutes. After reconnecting it sends `hello` and the full state.

## Messages

Every message has `v` (protocol version, `1`), `type`, and `at` (when it was
observed: UTC, ISO 8601 with milliseconds and `Z`).

### `hello`

Once per connection. Lets the agent report "extension present" in its
heartbeat (§5).

```json
{"v": 1, "type": "hello", "at": "2026-06-01T16:00:00.000Z", "browser": "chrome", "extensionVersion": "0.1.0"}
```

### `tab`

The browser's current state. Sent when it changes (tab switched, address,
title or audio changed, tab opened or closed, window focus changed) and every
30 s as a heartbeat even if unchanged.

```json
{"v": 1, "type": "tab", "at": "2026-06-01T16:00:05.000Z", "browser": "chrome",
 "focused": true, "url": "https://docs.example.com/guide", "title": "Guide",
 "incognito": false, "audible": false, "tabCount": 7}
```

| Field | Meaning |
|---|---|
| `browser` | `"chrome"` or `"edge"` |
| `focused` | A browser window the extension can see has focus |
| `url`, `title` | Active tab of that window; cut to 4,096 and 2,048 characters. **Empty unless `focused` is true and `incognito` is false** |
| `incognito` | The focused window is private |
| `audible` | The active tab is playing sound; `false` whenever `url` is empty |
| `tabCount` | Open tabs in windows the extension can see |

The extension never sends the address or title of a private tab, and nothing
about a tab while no browser window has focus.

## What the agent does

- **Web events.** While the browser is the foreground app and the latest
  `tab` message has `focused: true` and `incognito: false`, record a `web`
  event (§6.1) from `url`, `title`, `incognito`, `audible`, `tabCount` and
  `browser`, through the same merge → policy filter → redactor path.
- **Incognito.** `incognito: true` means the employee is in a private window:
  record no `web` event, and drop the browser's `window` event too, since its
  title would be the private tab's title (§8.2 rule 1).
- **Focus not visible.** `focused: false` while the browser is the foreground
  app usually means a private window the extension isn't allowed to see (by
  default, extensions don't run in incognito). Treat it like incognito: drop
  the browser's window title.
- **Stale or missing.** Treat state older than 75 s (two missed heartbeats) as
  unknown. With no extension, or unknown state, keep recording window events
  as today (§5) and flag the device in its heartbeat.
- Messages are only trusted from the native host, which Chrome starts only for
  the extension ID in the host manifest's `allowed_origins`.
