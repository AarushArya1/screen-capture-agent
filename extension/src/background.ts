// Service worker: wires the real `chrome.*` APIs into the tracker.
// Listeners are registered at the top level so Chrome wakes the worker for
// them (Manifest V3).

import { HOST_NAME, detectBrowser } from "./protocol.ts";
import { type BrowserApi, type Connect, Tracker } from "./tracker.ts";

const HEARTBEAT_ALARM = "orcapo-heartbeat";

const api: BrowserApi = {
  async lastFocusedWindow() {
    try {
      const w = await chrome.windows.getLastFocused({ windowTypes: ["normal", "popup", "app"] });
      return w.id === undefined
        ? { focused: w.focused, incognito: w.incognito }
        : { id: w.id, focused: w.focused, incognito: w.incognito };
    } catch {
      return undefined; // No windows open.
    }
  },
  async activeTab(windowId) {
    const [tab] = await chrome.tabs.query({ active: true, windowId });
    return tab;
  },
  async tabCount() {
    return (await chrome.tabs.query({})).length;
  },
};

const connect: Connect = () => {
  const port = chrome.runtime.connectNative(HOST_NAME);
  return {
    postMessage: (m) => port.postMessage(m),
    onDisconnect: (listener) =>
      port.onDisconnect.addListener(() => {
        // Reading lastError marks it handled (e.g. host not installed yet).
        void chrome.runtime.lastError;
        listener();
      }),
  };
};

const tracker = new Tracker(api, connect, {
  browser: detectBrowser(navigator.userAgent),
  extensionVersion: chrome.runtime.getManifest().version,
  now: () => new Date(),
});

const refresh = (): void => void tracker.refresh();

chrome.tabs.onActivated.addListener(refresh);
chrome.tabs.onCreated.addListener(refresh);
chrome.tabs.onRemoved.addListener(refresh);
chrome.tabs.onUpdated.addListener((_tabId, change, tab) => {
  if (!tab.active) return;
  if (change.url !== undefined || change.title !== undefined || change.audible !== undefined) {
    refresh();
  }
});
chrome.windows.onFocusChanged.addListener(refresh);

// The periodic check: 30 s is the shortest alarm period Chrome allows.
void chrome.alarms.create(HEARTBEAT_ALARM, { periodInMinutes: 0.5 });
chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === HEARTBEAT_ALARM) void tracker.heartbeat();
});
chrome.runtime.onStartup.addListener(() => void tracker.heartbeat());
chrome.runtime.onInstalled.addListener(() => void tracker.heartbeat());

void tracker.heartbeat();
