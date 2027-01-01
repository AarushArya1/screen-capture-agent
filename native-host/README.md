# Orcapo native messaging host

A small program Chrome and Edge start when the Orcapo extension connects
(CAPTURE_AGENT_CONTEXT.md §5, component 9). It forwards the extension's
messages, unchanged, to the running agent over a Unix domain socket (macOS) or
named pipe (Windows) that only the current user can write to. No TCP ports.
Message format and the agent's rules: `extension/PROTOCOL.md`.

- Never writes to stdout (the browser's channel) and never logs message
  contents; on exit it prints counts to stderr.
- If the agent isn't running, it drops messages and tries again every 5 s.

## Try it end to end (development)

1. Build: `cargo build --release` (from the repo root).
2. Load the extension: `cd extension && npm ci && npm run build`, then in
   `chrome://extensions` turn on Developer mode, **Load unpacked**, pick
   `extension/dist`, and copy the extension's ID.
3. Register the host for Chrome and Edge, for your user only:
   ```sh
   target/release/orcapo-native-host install <extension-id>
   ```
   macOS writes `com.orcapo.agent.json` into each browser's
   `NativeMessagingHosts` folder; Windows writes it next to the binary and
   points `HKCU\Software\{Google\Chrome,Microsoft\Edge}\NativeMessagingHosts\com.orcapo.agent`
   at it. Restart the browser afterwards.
4. Run the agent: `cargo run --release -p orcapo-agent`. Browse in Chrome or
   Edge; `web` events appear in the buffer
   (`~/Library/Application Support/com.orcapo.agent/buffer.sqlite3`, rows with
   `source = 'web'`).

To remove the registration: `target/release/orcapo-native-host uninstall`.

The installers (Phase 5) will register the host with the pinned extension ID
instead of this command.
