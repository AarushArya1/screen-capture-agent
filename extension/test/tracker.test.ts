// Synthetic data only (§12).
import assert from "node:assert/strict";
import { test } from "node:test";

import type { Message, TabMessage } from "../src/protocol.ts";
import {
  type BrowserApi,
  FIRST_RETRY_MS,
  MAX_RETRY_MS,
  type PortLike,
  type TabLike,
  Tracker,
  type WindowLike,
} from "../src/tracker.ts";

class FakeBrowser implements BrowserApi {
  window: WindowLike | undefined = { id: 1, focused: true, incognito: false };
  tab: TabLike | undefined = {
    url: "https://docs.example.com/guide",
    title: "Guide",
    incognito: false,
    audible: false,
  };
  tabs = 3;
  async lastFocusedWindow() {
    return this.window;
  }
  async activeTab(windowId: number) {
    return windowId === this.window?.id ? this.tab : undefined;
  }
  async tabCount() {
    return this.tabs;
  }
}

class FakePort implements PortLike {
  sent: Message[] = [];
  private listeners: Array<() => void> = [];
  failNextPost = false;
  postMessage(m: Message) {
    if (this.failNextPost) {
      this.failNextPost = false;
      throw new Error("port closed");
    }
    this.sent.push(structuredClone(m));
  }
  onDisconnect(l: () => void) {
    this.listeners.push(l);
  }
  disconnect() {
    for (const l of this.listeners) l();
  }
}

function setup() {
  const browser = new FakeBrowser();
  const ports: FakePort[] = [];
  let connectFails = false;
  let now = Date.UTC(2026, 5, 1, 16, 0, 0);
  const tracker = new Tracker(
    browser,
    () => {
      if (connectFails) throw new Error("host not found");
      const p = new FakePort();
      ports.push(p);
      return p;
    },
    { browser: "chrome", extensionVersion: "0.1.0", now: () => new Date(now) },
  );
  const sent = () => ports.flatMap((p) => p.sent);
  const tabs = () => sent().filter((m): m is TabMessage => m.type === "tab");
  return {
    browser,
    ports,
    tracker,
    sent,
    tabs,
    advance: (ms: number) => {
      now += ms;
    },
    failConnect: (v: boolean) => {
      connectFails = v;
    },
  };
}

test("connecting sends hello, then the current tab", async () => {
  const t = setup();
  await t.tracker.refresh();
  assert.deepEqual(
    t.sent().map((m) => m.type),
    ["hello", "tab"],
  );
  const [tab] = t.tabs();
  assert.equal(tab?.url, "https://docs.example.com/guide");
  assert.equal(tab?.title, "Guide");
  assert.equal(tab?.tabCount, 3);
  assert.equal(tab?.focused, true);
});

test("unchanged state is not resent, changes are", async () => {
  const t = setup();
  await t.tracker.refresh();
  await t.tracker.refresh();
  assert.equal(t.tabs().length, 1);
  t.browser.tab = { ...t.browser.tab!, title: "Guide, part 2" };
  await t.tracker.refresh();
  t.browser.tabs = 4;
  await t.tracker.refresh();
  assert.deepEqual(
    t.tabs().map((m) => [m.title, m.tabCount]),
    [
      ["Guide", 3],
      ["Guide, part 2", 3],
      ["Guide, part 2", 4],
    ],
  );
});

test("the heartbeat resends unchanged state", async () => {
  const t = setup();
  await t.tracker.refresh();
  t.advance(30_000);
  await t.tracker.heartbeat();
  assert.equal(t.tabs().length, 2);
  assert.equal(t.sent().filter((m) => m.type === "hello").length, 1);
});

test("losing focus is reported without the tab's address", async () => {
  const t = setup();
  await t.tracker.refresh();
  t.browser.window = { ...t.browser.window!, focused: false };
  await t.tracker.refresh();
  const last = t.tabs().at(-1)!;
  assert.equal(last.focused, false);
  assert.equal(last.url, "");
  assert.equal(last.title, "");
  t.browser.window = undefined;
  t.advance(30_000);
  await t.tracker.heartbeat();
  assert.equal(t.tabs().at(-1)!.focused, false);
});

test("an incognito window is reported as incognito with nothing else", async () => {
  const t = setup();
  t.browser.window = { id: 2, focused: true, incognito: true };
  t.browser.tab = {
    url: "https://private.example.com/",
    title: "Private",
    incognito: true,
    audible: true,
  };
  await t.tracker.refresh();
  const [m] = t.tabs();
  assert.equal(m?.incognito, true);
  assert.equal(m?.url, "");
  assert.equal(m?.title, "");
  assert.equal(m?.audible, false);
  assert.ok(!JSON.stringify(t.sent()).includes("private.example.com"));
});

test("a tab still loading reports its pending address", async () => {
  const t = setup();
  t.browser.tab = { pendingUrl: "https://docs.example.com/next", incognito: false };
  await t.tracker.refresh();
  assert.equal(t.tabs()[0]?.url, "https://docs.example.com/next");
  assert.equal(t.tabs()[0]?.title, "");
});

test("without a native host it backs off and retries later", async () => {
  const t = setup();
  t.failConnect(true);
  await t.tracker.refresh(); // fails: next try after 30 s
  t.failConnect(false);
  t.advance(FIRST_RETRY_MS - 1);
  await t.tracker.heartbeat();
  assert.equal(t.ports.length, 0, "retried too early");
  t.advance(1);
  await t.tracker.heartbeat();
  assert.equal(t.ports.length, 1);
  assert.deepEqual(
    t.sent().map((m) => m.type),
    ["hello", "tab"],
  );
});

test("the back-off doubles and is capped", async () => {
  const t = setup();
  t.failConnect(true);
  let wait = FIRST_RETRY_MS;
  await t.tracker.refresh();
  for (let i = 0; i < 8; i++) {
    t.advance(wait);
    await t.tracker.heartbeat();
    wait = Math.min(wait * 2, MAX_RETRY_MS);
  }
  t.failConnect(false);
  t.advance(MAX_RETRY_MS - 1);
  await t.tracker.heartbeat();
  assert.equal(t.ports.length, 0);
  t.advance(1);
  await t.tracker.heartbeat();
  assert.equal(t.ports.length, 1);
});

test("after the host disconnects, it reconnects and sends the full state again", async () => {
  const t = setup();
  await t.tracker.refresh();
  t.ports[0]!.disconnect();
  await t.tracker.refresh(); // within the back-off: nothing sent
  assert.equal(t.ports.length, 1);
  t.advance(FIRST_RETRY_MS);
  await t.tracker.refresh(); // same state as before, but it was lost with the port
  assert.equal(t.ports.length, 2);
  assert.deepEqual(
    t.ports[1]!.sent.map((m) => m.type),
    ["hello", "tab"],
  );
});

test("a failed send drops the port instead of throwing", async () => {
  const t = setup();
  await t.tracker.refresh();
  t.ports[0]!.failNextPost = true;
  t.browser.tab = { ...t.browser.tab!, title: "Changed" };
  await t.tracker.refresh();
  t.advance(FIRST_RETRY_MS);
  await t.tracker.refresh();
  assert.equal(t.ports.length, 2);
  assert.equal(t.tabs().at(-1)?.title, "Changed");
});

test("a failing browser query does not stop later updates", async () => {
  const t = setup();
  const real = t.browser.tabCount.bind(t.browser);
  t.browser.tabCount = async () => {
    throw new Error("query failed");
  };
  await t.tracker.refresh();
  t.browser.tabCount = real;
  await t.tracker.refresh();
  assert.equal(t.tabs().length, 1);
});

test("updates are sent in the order they were requested", async () => {
  const t = setup();
  const titles = ["One", "Two", "Three"];
  await Promise.all(
    titles.map((title) => {
      t.browser.tab = { ...t.browser.tab!, title };
      return t.tracker.refresh();
    }),
  );
  // Each refresh reads the state when it runs, so the last state wins and
  // nothing is sent out of order.
  const seen = t.tabs().map((m) => m.title);
  assert.equal(seen.at(-1), "Three");
  assert.deepEqual([...seen].sort((a, b) => titles.indexOf(a) - titles.indexOf(b)), seen);
});
