# Orcapo browser extension

Manifest V3 extension for Chrome and Edge. It reports the active tab's
address, title, incognito state, audio state and tab count to the Orcapo agent
on the same computer, through native messaging. It talks to nothing else.
Message format and agent rules: [PROTOCOL.md](PROTOCOL.md).

Permissions: `tabs` (tab addresses and titles), `nativeMessaging` (talk to
the agent), `alarms` (30-second heartbeat). No host permissions, no content
scripts.

## Develop

Needs Node 22.18 or later (tests run the TypeScript directly).

```sh
npm ci
npm run licenses    # §4 license gate for the npm packages
npm run typecheck
npm test
npm run build       # writes dist/
```

To try it: open `chrome://extensions` (or `edge://extensions`), turn on
Developer mode, choose **Load unpacked**, and pick `extension/dist`. Until the
native host is installed, the extension retries quietly in the background.
To connect it to the agent, register the host with the extension's ID (see
`native-host/README.md`).

The extension ships only its own compiled code; the npm packages are build
tools, so there is nothing to add to the third-party notices.
