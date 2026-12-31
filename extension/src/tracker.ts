// Watches the browser and keeps the native host up to date. Browser APIs come
// in through small interfaces so tests can use fakes (background.ts wires in
// the real `chrome.*`).

import {
  type Browser,
  type Message,
  type TabMessage,
  type TabSnapshot,
  helloMessage,
  sameState,
  tabMessage,
} from "./protocol.ts";

export interface TabLike {
  url?: string | undefined;
  pendingUrl?: string | undefined;
  title?: string | undefined;
  incognito: boolean;
  audible?: boolean | undefined;
}

export interface WindowLike {
  id?: number;
  focused: boolean;
  incognito: boolean;
}

export interface BrowserApi {
  /** The last focused window, if any; `focused` says whether it still is. */
  lastFocusedWindow(): Promise<WindowLike | undefined>;
  /** The active tab of a window, if any. */
  activeTab(windowId: number): Promise<TabLike | undefined>;
  /** Number of open tabs the extension can see. */
  tabCount(): Promise<number>;
}

export interface PortLike {
  postMessage(m: Message): void;
  onDisconnect(listener: () => void): void;
}

export type Connect = () => PortLike;

export interface TrackerOptions {
  browser: Browser;
  extensionVersion: string;
  now: () => Date;
}

/** First retry after a failed connection; doubles up to `MAX_RETRY_MS`. */
export const FIRST_RETRY_MS = 30_000;
export const MAX_RETRY_MS = 10 * 60_000;

export class Tracker {
  private readonly api: BrowserApi;
  private readonly connect: Connect;
  private readonly opts: TrackerOptions;
  private port: PortLike | undefined;
  private last: TabMessage | undefined;
  private failures = 0;
  private retryAt = 0;
  private queue: Promise<void> = Promise.resolve();

  constructor(api: BrowserApi, connect: Connect, opts: TrackerOptions) {
    this.api = api;
    this.connect = connect;
    this.opts = opts;
  }

  /** Send the current state if it changed. Calls run one at a time. */
  refresh(): Promise<void> {
    return this.enqueue(false);
  }

  /** Periodic check: reconnect if needed and send the state even if unchanged. */
  heartbeat(): Promise<void> {
    return this.enqueue(true);
  }

  private enqueue(force: boolean): Promise<void> {
    this.queue = this.queue.then(() => this.run(force)).catch(() => {
      // A failed browser query must not stop later updates.
    });
    return this.queue;
  }

  private async run(force: boolean): Promise<void> {
    if (force && this.port) this.failures = 0; // The connection survived.
    const msg = tabMessage(await this.snapshot(), this.opts.browser, this.opts.now());
    if (!force && this.last && sameState(this.last, msg)) return;
    if (this.send(msg)) this.last = msg;
  }

  private async snapshot(): Promise<TabSnapshot> {
    const tabCount = await this.api.tabCount();
    const none: TabSnapshot = {
      focused: false,
      url: "",
      title: "",
      incognito: false,
      audible: false,
      tabCount,
    };
    const win = await this.api.lastFocusedWindow();
    if (!win || !win.focused || win.id === undefined) return none;
    const tab = await this.api.activeTab(win.id);
    if (!tab) return none;
    return {
      focused: true,
      url: tab.url || tab.pendingUrl || "",
      title: tab.title ?? "",
      incognito: win.incognito || tab.incognito,
      audible: tab.audible ?? false,
      tabCount,
    };
  }

  private send(msg: TabMessage): boolean {
    const port = this.ensurePort();
    if (!port) return false;
    try {
      port.postMessage(msg);
      return true;
    } catch {
      this.dropPort();
      return false;
    }
  }

  private ensurePort(): PortLike | undefined {
    if (this.port) return this.port;
    if (this.opts.now().getTime() < this.retryAt) return undefined;
    let port: PortLike;
    try {
      port = this.connect();
    } catch {
      this.dropPort();
      return undefined;
    }
    this.port = port;
    port.onDisconnect(() => {
      if (this.port === port) this.dropPort();
    });
    try {
      port.postMessage(helloMessage(this.opts.browser, this.opts.extensionVersion, this.opts.now()));
    } catch {
      this.dropPort();
      return undefined;
    }
    return this.port;
  }

  /** Forget the connection, back off, and resend the full state next time. */
  private dropPort(): void {
    this.port = undefined;
    this.last = undefined;
    this.failures += 1;
    const delay = Math.min(FIRST_RETRY_MS * 2 ** (this.failures - 1), MAX_RETRY_MS);
    this.retryAt = this.opts.now().getTime() + delay;
  }
}
