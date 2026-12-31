// Synthetic data only (§12).
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  MAX_TITLE,
  MAX_URL,
  type TabSnapshot,
  detectBrowser,
  helloMessage,
  sameState,
  tabMessage,
  truncate,
} from "../src/protocol.ts";

const AT = new Date(Date.UTC(2026, 5, 1, 16, 0, 0, 7));

const snap = (over: Partial<TabSnapshot> = {}): TabSnapshot => ({
  focused: true,
  url: "https://docs.example.com/guide",
  title: "Guide",
  incognito: false,
  audible: true,
  tabCount: 4,
  ...over,
});

test("a focused normal tab is reported in full, with a UTC timestamp", () => {
  assert.deepEqual(tabMessage(snap(), "chrome", AT), {
    v: 1,
    type: "tab",
    at: "2026-06-01T16:00:00.007Z",
    browser: "chrome",
    focused: true,
    url: "https://docs.example.com/guide",
    title: "Guide",
    incognito: false,
    audible: true,
    tabCount: 4,
  });
});

test("incognito tabs never carry an address, title or audio state", () => {
  const m = tabMessage(snap({ incognito: true }), "chrome", AT);
  assert.equal(m.incognito, true);
  assert.equal(m.url, "");
  assert.equal(m.title, "");
  assert.equal(m.audible, false);
});

test("nothing about a tab is sent while no browser window is focused", () => {
  const m = tabMessage(snap({ focused: false }), "edge", AT);
  assert.equal(m.focused, false);
  assert.equal(m.url, "");
  assert.equal(m.title, "");
  assert.equal(m.tabCount, 4);
});

test("long addresses and titles are cut to the ingest limits without splitting characters", () => {
  const m = tabMessage(
    snap({ url: "https://a.example/" + "x".repeat(MAX_URL), title: "😀".repeat(MAX_TITLE + 5) }),
    "chrome",
    AT,
  );
  assert.equal(m.url.length, MAX_URL);
  assert.equal(Array.from(m.title).length, MAX_TITLE);
  assert.ok(Array.from(m.title).every((c) => c === "😀"));
  assert.equal(truncate("short", 10), "short");
});

test("sameState ignores only the timestamp", () => {
  const a = tabMessage(snap(), "chrome", AT);
  const b = tabMessage(snap(), "chrome", new Date(AT.getTime() + 5000));
  assert.ok(sameState(a, b));
  for (const over of [
    { url: "https://docs.example.com/other" },
    { title: "Other" },
    { audible: false },
    { tabCount: 5 },
    { focused: false },
    { incognito: true },
  ]) {
    assert.ok(!sameState(a, tabMessage(snap(over), "chrome", AT)), JSON.stringify(over));
  }
});

test("hello carries the extension version", () => {
  assert.deepEqual(helloMessage("edge", "0.1.0", AT), {
    v: 1,
    type: "hello",
    at: "2026-06-01T16:00:00.007Z",
    browser: "edge",
    extensionVersion: "0.1.0",
  });
});

test("Edge is told apart from Chrome by its user agent", () => {
  const chrome =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";
  assert.equal(detectBrowser(chrome), "chrome");
  assert.equal(detectBrowser(chrome + " Edg/140.0.0.0"), "edge");
});

test("the manifest asks only for the permissions it needs", () => {
  const manifest = JSON.parse(readFileSync(new URL("../manifest.json", import.meta.url), "utf8"));
  assert.equal(manifest.manifest_version, 3);
  assert.deepEqual([...manifest.permissions].sort(), ["alarms", "nativeMessaging", "tabs"]);
  assert.equal(manifest.host_permissions, undefined);
  assert.equal(manifest.content_scripts, undefined);
  assert.deepEqual(manifest.background, { service_worker: "background.js", type: "module" });
  const pkg = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8"));
  assert.equal(manifest.version, pkg.version);
});
