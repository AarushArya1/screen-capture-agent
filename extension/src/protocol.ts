// Messages from the extension to the native host, which forwards them to the
// agent core (CAPTURE_AGENT_CONTEXT.md §5, "Browser integration"). The full
// contract, including what the agent must do with them, is in PROTOCOL.md.
//
// The extension sends only what a `web` event needs (§6.1). It never sends
// the address or title of an incognito tab, or of any tab while no browser
// window is focused.

export const PROTOCOL_VERSION = 1;

/** Native messaging host name. Follows the placeholder bundle id. */
export const HOST_NAME = "com.orcapo.agent";

/** Same limits as the ingest API's `web` event fields. */
export const MAX_URL = 4096;
export const MAX_TITLE = 2048;

export type Browser = "chrome" | "edge";

/** Sent once per connection, so the agent knows the extension is present. */
export interface HelloMessage {
  v: typeof PROTOCOL_VERSION;
  type: "hello";
  /** UTC, ISO 8601 with milliseconds and `Z`. */
  at: string;
  browser: Browser;
  extensionVersion: string;
}

/** The browser's current state; sent on every change and every heartbeat. */
export interface TabMessage {
  v: typeof PROTOCOL_VERSION;
  type: "tab";
  at: string;
  browser: Browser;
  /** A browser window the extension can see has focus. */
  focused: boolean;
  /** Empty unless focused and not incognito. */
  url: string;
  /** Empty unless focused and not incognito. */
  title: string;
  incognito: boolean;
  audible: boolean;
  /** Tabs open in windows the extension can see. */
  tabCount: number;
}

export type Message = HelloMessage | TabMessage;

/** What the extension observed, before the privacy rules above. */
export interface TabSnapshot {
  focused: boolean;
  url: string;
  title: string;
  incognito: boolean;
  audible: boolean;
  tabCount: number;
}

/** Cut to at most `max` characters without splitting a character. */
export function truncate(s: string, max: number): string {
  if (s.length <= max) return s;
  return Array.from(s).slice(0, max).join("");
}

export function tabMessage(s: TabSnapshot, browser: Browser, at: Date): TabMessage {
  const hidden = !s.focused || s.incognito;
  return {
    v: PROTOCOL_VERSION,
    type: "tab",
    at: at.toISOString(),
    browser,
    focused: s.focused,
    url: hidden ? "" : truncate(s.url, MAX_URL),
    title: hidden ? "" : truncate(s.title, MAX_TITLE),
    incognito: s.incognito,
    audible: hidden ? false : s.audible,
    tabCount: s.tabCount,
  };
}

export function helloMessage(browser: Browser, extensionVersion: string, at: Date): HelloMessage {
  return { v: PROTOCOL_VERSION, type: "hello", at: at.toISOString(), browser, extensionVersion };
}

/** Same browser state, ignoring when it was observed. */
export function sameState(a: TabMessage, b: TabMessage): boolean {
  return (
    a.browser === b.browser &&
    a.focused === b.focused &&
    a.url === b.url &&
    a.title === b.title &&
    a.incognito === b.incognito &&
    a.audible === b.audible &&
    a.tabCount === b.tabCount
  );
}

/** Edge identifies itself with `Edg/` in its user agent. */
export function detectBrowser(userAgent: string): Browser {
  return /\bEdg\//.test(userAgent) ? "edge" : "chrome";
}
