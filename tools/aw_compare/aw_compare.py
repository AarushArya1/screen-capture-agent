#!/usr/bin/env python3
"""Side-by-side check of the Orcapo agent against ActivityWatch
(CAPTURE_AGENT_CONTEXT.md §11, Gate 1).

Compares the two recordings minute by minute:

1. Foreground app: same app in >= 95% of active minutes. Every disagreement
   is listed with its cause.
2. Idle boundaries: switches between active and away within the idle
   threshold (default 180 s) of each other.
3. Browser: same URL host in >= 95% of browser minutes.

ActivityWatch is the reference: "active" means ActivityWatch's AFK watcher
says not-afk for most of the minute. Only minutes both agents could have
recorded are compared: where the two recordings overlap, inside the agent's
work hours, outside the agent's pauses and outside private browsing.

Inputs
- Agent: its local buffer (`buffer.sqlite3`, opened read-only) or an
  ActivityWatch-format export from the ingest API (`export-aw`).
- ActivityWatch: an export file (web UI -> Raw data -> Export all buckets as
  JSON) or its local API (`--aw-url http://localhost:5600`).

Privacy: the report names apps and URL hosts only. It never prints window
titles, tab titles or full URLs. Keep reports of real data out of the repo.

Standard library only. Written from the brief and ActivityWatch's public
data format; no ActivityWatch code is used (§4).
"""

from __future__ import annotations

import argparse
import contextlib
import json
import shutil
import sqlite3
import sys
import tempfile
import urllib.parse
import urllib.request
from collections import Counter, defaultdict
from dataclasses import dataclass, field
from datetime import UTC, datetime, time, timezone
from pathlib import Path
from zoneinfo import ZoneInfo

PASS_SHARE = 0.95
DEFAULT_IDLE_THRESHOLD_S = 180.0
# A minute counts for a side if that side covers at least this many seconds.
MAJORITY_S = 30.0
# Bucket types in ActivityWatch's data format.
TYPE_WINDOW = "currentwindow"
TYPE_AFK = "afkstatus"
TYPE_WEB = "web.tab.current"

DAY_NAMES = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"]
BROWSER_APPS = {"google chrome", "chrome", "microsoft edge", "msedge"}
# Windows process names ActivityWatch reports -> the name the agent reports.
BUILTIN_ALIASES = {
    "chrome.exe": "google chrome",
    "chrome": "google chrome",
    "msedge.exe": "microsoft edge",
    "msedge": "microsoft edge",
}


# --- Loading ---------------------------------------------------------------


@dataclass(frozen=True)
class Ev:
    start: float  # epoch seconds, UTC
    end: float
    data: dict


@dataclass
class Timeline:
    window: list[Ev] = field(default_factory=list)
    afk: list[Ev] = field(default_factory=list)
    web: list[Ev] = field(default_factory=list)
    pause: list[Ev] = field(default_factory=list)

    def span(self) -> tuple[float, float] | None:
        evs = self.window + self.afk + self.web + self.pause
        if not evs:
            return None
        return min(e.start for e in evs), max(e.end for e in evs)


def parse_ts(s: str) -> float:
    dt = datetime.fromisoformat(s.replace("Z", "+00:00"))
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=UTC)
    return dt.timestamp()


def _ev(raw: dict) -> Ev | None:
    try:
        start = parse_ts(raw["timestamp"])
        dur = float(raw.get("duration") or 0.0)
        data = raw.get("data") or {}
        if isinstance(data, str):
            data = json.loads(data)
    except (KeyError, ValueError, TypeError):
        return None
    if dur <= 0 or not isinstance(data, dict):
        return None
    return Ev(start, start + dur, data)


def timeline_from_buckets(export: dict) -> Timeline:
    """Read ActivityWatch's export shape: {"buckets": {id: {type, events}}}."""
    t = Timeline()
    buckets = export.get("buckets", export)
    for b in buckets.values():
        target = {TYPE_WINDOW: t.window, TYPE_AFK: t.afk, TYPE_WEB: t.web}.get(b.get("type"))
        if target is None:
            continue
        target.extend(e for e in map(_ev, b.get("events", [])) if e is not None)
    return t


@contextlib.contextmanager
def _buffer_snapshot(path: Path):
    """Yield the path of a private copy of the agent's buffer.

    The agent keeps the buffer in WAL mode, so recent events can sit in
    `buffer.sqlite3-wal` until SQLite checkpoints them. Opening the live file
    with `immutable=1` skips that file and silently misses those events (the
    first Gate 1 run lost the last hour of the day this way), and a plain
    read-only open can fail when the `-shm` file is missing. Copying the
    database and its WAL into a temporary folder reads everything and never
    touches the agent's files. Run it after quitting the agent.
    """
    src = path.resolve()
    with tempfile.TemporaryDirectory(prefix="aw_compare-") as tmp:
        dst = Path(tmp) / src.name
        shutil.copyfile(src, dst)
        wal = src.with_name(src.name + "-wal")
        if wal.exists():
            shutil.copyfile(wal, dst.with_name(dst.name + "-wal"))
        yield str(dst)


def timeline_from_buffer(path: Path) -> Timeline:
    """Read the agent's local buffer without modifying it."""
    with _buffer_snapshot(path) as snap:
        conn = sqlite3.connect(snap)
        try:
            rows = conn.execute("SELECT source, timestamp, duration, data FROM events").fetchall()
        finally:
            conn.close()
    t = Timeline()
    for source, ts, dur, data in rows:
        e = _ev({"timestamp": ts, "duration": dur, "data": data})
        if e is None:
            continue
        {"window": t.window, "afk": t.afk, "web": t.web, "pause": t.pause}.get(source, []).append(e)
    return t


def load_agent(path: Path) -> Timeline:
    if path.suffix.lower() == ".json":
        return timeline_from_buckets(json.loads(path.read_text()))
    return timeline_from_buffer(path)


# Same bucket naming as the ingest API's `export-aw` (ingest/.../export.py).
EXPORT_BUCKETS = {
    "window": ("aw-watcher-window", TYPE_WINDOW, "aw-watcher-window"),
    "afk": ("aw-watcher-afk", TYPE_AFK, "aw-watcher-afk"),
    "web": ("aw-watcher-web-chrome", TYPE_WEB, "aw-watcher-web-chrome"),
}


def export_buffer(path: Path, start: datetime | None = None, end: datetime | None = None) -> dict:
    """The agent's local buffer as an ActivityWatch-format export, in the same
    shape the ingest API's `export-aw` produces, so the analysis pipeline can
    read it before the uploader exists.

    Only redacted events are exported (what the server would receive); pause
    markers are left out, as in `export-aw`. Events are picked by start time,
    `start` inclusive and `end` exclusive. The buffer is opened read-only.
    """
    with _buffer_snapshot(path) as snap:
        conn = sqlite3.connect(snap)
        try:
            row = conn.execute("SELECT value FROM meta WHERE key = 'device_id'").fetchone()
            rows = conn.execute(
                "SELECT id, source, timestamp, duration, data FROM events "
                "WHERE redacted = 1 AND source IN ('window', 'afk', 'web') ORDER BY source, timestamp, id"
            ).fetchall()
        finally:
            conn.close()
    device = row[0] if row else "local"
    lo = start.timestamp() if start else float("-inf")
    hi = end.timestamp() if end else float("inf")
    buckets: dict[str, dict] = {}
    for eid, source, ts, dur, data in rows:
        t = parse_ts(ts)
        if not (lo <= t < hi):
            continue
        prefix, btype, client = EXPORT_BUCKETS[source]
        bid = f"{prefix}_{device}"
        b = buckets.get(bid)
        if b is None:
            b = buckets[bid] = {
                "id": bid,
                "created": ts,
                "type": btype,
                "client": client,
                "hostname": device,
                "data": {},
                "events": [],
            }
        b["events"].append({"id": eid, "timestamp": ts, "duration": dur, "data": json.loads(data)})
    return {"buckets": buckets}


def fetch_aw(base_url: str, start: datetime | None, end: datetime | None) -> dict:
    """Pull window, AFK and web buckets from a running ActivityWatch."""
    base = base_url.rstrip("/") + "/api/0"

    def get(url: str):
        with urllib.request.urlopen(url, timeout=30) as r:  # local only
            return json.load(r)

    out = {}
    for bid, b in get(f"{base}/buckets/").items():
        if b.get("type") not in (TYPE_WINDOW, TYPE_AFK, TYPE_WEB):
            continue
        q = {"limit": "-1"}
        if start:
            q["start"] = start.isoformat()
        if end:
            q["end"] = end.isoformat()
        url = f"{base}/buckets/{urllib.parse.quote(bid, safe='')}/events?{urllib.parse.urlencode(q)}"
        out[bid] = {"type": b["type"], "events": get(url)}
    return {"buckets": out}


# --- Normalizing -----------------------------------------------------------


def normalize_app(name: str, aliases: dict[str, str]) -> str:
    n = (name or "").strip().lower()
    n = aliases.get(n, BUILTIN_ALIASES.get(n, n))
    if n.endswith(".exe"):
        n = n[:-4]
        n = aliases.get(n, BUILTIN_ALIASES.get(n, n))
    return n


def normalize_host(url: str) -> str:
    try:
        parts = urllib.parse.urlsplit(url or "")
    except ValueError:
        return ""
    host = (parts.hostname or "").lower().rstrip(".")
    host = host.removeprefix("www.")
    if not host and parts.scheme:
        # chrome://newtab/ and similar: compare the scheme and first part.
        host = f"{parts.scheme}:{(parts.path or '').strip('/').split('/')[0]}"
    return host


def is_browser(app: str) -> bool:
    return app in BROWSER_APPS or app.startswith("google chrome") or app.startswith("microsoft edge")


# --- Per-minute view -------------------------------------------------------


def per_minute(events: list[Ev], key) -> dict[int, Counter]:
    """Seconds per key in each minute (minute = epoch // 60)."""
    out: dict[int, Counter] = defaultdict(Counter)
    for e in events:
        k = key(e.data)
        if k is None:
            continue
        t = e.start
        while t < e.end:
            m = int(t // 60)
            nxt = min(e.end, (m + 1) * 60)
            out[m][k] += nxt - t
            t = nxt
    return out


def dominant(c: Counter | None, min_s: float = 1.0):
    if not c:
        return None
    k, s = c.most_common(1)[0]
    return k if s >= min_s else None


@dataclass
class Hours:
    start: time
    end: time
    days: set[int]
    tz: ZoneInfo | timezone

    def contains(self, epoch: float) -> bool:
        local = datetime.fromtimestamp(epoch, self.tz)
        if local.weekday() not in self.days:
            return False
        t = local.time()
        if self.start <= self.end:
            return self.start <= t < self.end
        return t >= self.start or t < self.end


def parse_hours(spec: str, days: str, tz: ZoneInfo | timezone) -> Hours | None:
    if spec == "all":
        return None
    a, b = spec.split("-")
    day_set = set()
    for part in days.lower().split(","):
        if "-" in part:
            i, j = (DAY_NAMES.index(x) for x in part.split("-"))
            day_set.update(range(i, j + 1))
        else:
            day_set.add(DAY_NAMES.index(part))
    return Hours(time.fromisoformat(a), time.fromisoformat(b), day_set, tz)


# --- Comparison ------------------------------------------------------------


@dataclass
class Disagreement:
    minute: int
    cause: str
    aw: str | None
    agent: str | None


@dataclass
class Report:
    window_start: float
    window_end: float
    minutes_compared: int
    excluded: Counter
    app_active_minutes: int
    app_agree: int
    app_disagreements: list[Disagreement]
    agent_active_aw_away: int
    idle_total: int
    idle_within: int
    idle_offsets: list[float]
    idle_outliers: list[tuple[float, str, float | None]]
    idle_threshold_s: float
    browser_minutes: int
    host_agree: int
    host_disagreements: list[Disagreement]

    @staticmethod
    def share(a: int, n: int) -> float:
        return a / n if n else 0.0

    @property
    def app_share(self) -> float:
        return self.share(self.app_agree, self.app_active_minutes)

    @property
    def idle_share(self) -> float:
        return self.share(self.idle_within, self.idle_total) if self.idle_total else 1.0

    @property
    def host_share(self) -> float:
        return self.share(self.host_agree, self.browser_minutes) if self.browser_minutes else 1.0

    @property
    def passed(self) -> dict[str, bool]:
        return {
            "foreground_app": self.app_active_minutes > 0 and self.app_share >= PASS_SHARE,
            "idle_boundaries": self.idle_share >= PASS_SHARE,
            "url_host": self.host_share >= PASS_SHARE,
        }


def transitions(afk: list[Ev], lo: float, hi: float) -> list[tuple[float, str]]:
    """(time, new status) where contiguous AFK events change status."""
    evs = sorted(afk, key=lambda e: e.start)
    out = []
    for prev, cur in zip(evs, evs[1:]):
        st_prev, st_cur = prev.data.get("status"), cur.data.get("status")
        if st_prev != st_cur and abs(cur.start - prev.end) <= 5 and lo <= cur.start < hi:
            out.append((cur.start, st_cur))
    return out


def compare(
    agent: Timeline,
    aw: Timeline,
    hours: Hours | None,
    idle_threshold_s: float = DEFAULT_IDLE_THRESHOLD_S,
    aliases: dict[str, str] | None = None,
) -> Report:
    aliases = {k.lower(): v.lower() for k, v in (aliases or {}).items()}
    sa, sw = agent.span(), aw.span()
    if not sa or not sw:
        raise ValueError("one of the recordings is empty")
    lo, hi = max(sa[0], sw[0]), min(sa[1], sw[1])
    if hi <= lo:
        raise ValueError("the recordings do not overlap in time")

    app = lambda d: normalize_app(d.get("app", ""), aliases) or None
    status = lambda d: d.get("status")
    host = lambda d: normalize_host(d.get("url", "")) or None

    aw_afk, ag_afk = per_minute(aw.afk, status), per_minute(agent.afk, status)
    aw_win, ag_win = per_minute(aw.window, app), per_minute(agent.window, app)
    aw_web, ag_web = per_minute(aw.web, host), per_minute(agent.web, host)
    paused = per_minute(agent.pause, lambda d: "pause")
    private = per_minute([e for e in aw.web if e.data.get("incognito")], lambda d: "private")

    excluded: Counter = Counter()
    compared = 0
    app_active = app_agree = agent_only = 0
    app_dis: list[Disagreement] = []
    browser_min = host_agree = 0
    host_dis: list[Disagreement] = []

    first, last = int(lo // 60) + 1, int(hi // 60)  # whole minutes only
    for m in range(first, last):
        mid = m * 60 + 30
        if hours and not hours.contains(mid):
            excluded["outside work hours"] += 1
            continue
        if paused.get(m, Counter())["pause"] >= MAJORITY_S:
            excluded["agent paused"] += 1
            continue
        if private.get(m, Counter())["private"] >= MAJORITY_S:
            excluded["private browsing"] += 1
            continue
        compared += 1
        aw_active = aw_afk.get(m, Counter())["not-afk"] >= MAJORITY_S
        ag_active = ag_afk.get(m, Counter())["not-afk"] >= MAJORITY_S
        ag_known = sum(ag_afk.get(m, Counter()).values()) >= MAJORITY_S
        if not aw_active:
            if ag_active:
                agent_only += 1
            continue

        app_active += 1
        a_app, g_app = dominant(aw_win.get(m)), dominant(ag_win.get(m))
        if a_app is not None and a_app == g_app:
            app_agree += 1
        else:
            if not ag_known:
                cause = "agent not recording"
            elif not ag_active:
                cause = "agent says away"
            elif g_app is None:
                cause = "agent has no window"
            elif a_app is None:
                cause = "ActivityWatch has no window"
            else:
                cause = "different app"
            app_dis.append(Disagreement(m, cause, a_app, g_app))

        if a_app and is_browser(a_app):
            a_host = dominant(aw_web.get(m), MAJORITY_S)
            if a_host is None:
                continue  # ActivityWatch's web watcher has nothing to compare
            browser_min += 1
            g_host = dominant(ag_web.get(m))
            if g_host == a_host:
                host_agree += 1
            else:
                host_dis.append(
                    Disagreement(
                        m, "agent has no web event" if g_host is None else "different host", a_host, g_host
                    )
                )

    # Idle boundaries, inside the compared hours.
    def counted(t: float) -> bool:
        return hours is None or hours.contains(t)

    aw_tr = [x for x in transitions(aw.afk, lo, hi) if counted(x[0])]
    ag_tr = transitions(agent.afk, lo - idle_threshold_s * 3, hi + idle_threshold_s * 3)
    offsets, outliers, within = [], [], 0
    for t, st in aw_tr:
        same = [abs(t2 - t) for t2, s2 in ag_tr if s2 == st]
        off = min(same) if same else None
        if off is not None and off <= idle_threshold_s:
            within += 1
            offsets.append(off)
        else:
            outliers.append((t, st, off))

    return Report(
        window_start=lo,
        window_end=hi,
        minutes_compared=compared,
        excluded=excluded,
        app_active_minutes=app_active,
        app_agree=app_agree,
        app_disagreements=app_dis,
        agent_active_aw_away=agent_only,
        idle_total=len(aw_tr),
        idle_within=within,
        idle_offsets=offsets,
        idle_outliers=outliers,
        idle_threshold_s=idle_threshold_s,
        browser_minutes=browser_min,
        host_agree=host_agree,
        host_disagreements=host_dis,
    )


# --- Reporting -------------------------------------------------------------


def spans(dis: list[Disagreement]) -> list[tuple[int, int, Disagreement]]:
    """Group consecutive minutes with the same cause and names."""
    out: list[tuple[int, int, Disagreement]] = []
    for d in sorted(dis, key=lambda d: d.minute):
        if out:
            s, e, p = out[-1]
            if d.minute == e + 1 and (d.cause, d.aw, d.agent) == (p.cause, p.aw, p.agent):
                out[-1] = (s, d.minute, p)
                continue
        out.append((d.minute, d.minute, d))
    return out


def render(r: Report, tz, details: bool) -> str:
    def when(epoch: float) -> str:
        return datetime.fromtimestamp(epoch, tz).strftime("%a %Y-%m-%d %H:%M")

    def pct(x: float) -> str:
        return f"{100 * x:.1f}%"

    ok = r.passed
    mark = lambda b: "PASS" if b else "FAIL"
    lines = [
        "Orcapo agent vs ActivityWatch (Gate 1, CAPTURE_AGENT_CONTEXT.md §11)",
        f"Overlap: {when(r.window_start)} to {when(r.window_end)}",
        f"Minutes compared: {r.minutes_compared}"
        + (
            "  (excluded: " + ", ".join(f"{k} {v}" for k, v in sorted(r.excluded.items())) + ")"
            if r.excluded
            else ""
        ),
        "",
        f"[{mark(ok['foreground_app'])}] Foreground app: {r.app_agree} of {r.app_active_minutes} active minutes agree "
        f"({pct(r.app_share)}; need {pct(PASS_SHARE)})",
    ]
    if r.app_active_minutes and r.app_active_minutes < 60:
        lines.append("       Warning: under an hour of active minutes; run both agents longer.")
    causes = Counter(d.cause for d in r.app_disagreements)
    for cause, n in causes.most_common():
        lines.append(f"       {n:5d} min  {cause}")
    pairs = Counter((d.aw, d.agent) for d in r.app_disagreements if d.cause == "different app")
    for (a, g), n in pairs.most_common(10):
        lines.append(f"              {n:5d} min  ActivityWatch: {a}  |  agent: {g}")
    lines.append(f"       Agent active while ActivityWatch says away: {r.agent_active_aw_away} min")

    lines += [
        "",
        f"[{mark(ok['idle_boundaries'])}] Idle boundaries: {r.idle_within} of {r.idle_total} within "
        f"{r.idle_threshold_s:.0f} s ({pct(r.idle_share)}; need {pct(PASS_SHARE)})",
    ]
    if r.idle_offsets:
        offs = sorted(r.idle_offsets)
        lines.append(f"       offset median {offs[len(offs) // 2]:.0f} s, max {offs[-1]:.0f} s")
    for t, st, off in r.idle_outliers[:20]:
        what = "no matching switch" if off is None else f"{off:.0f} s apart"
        lines.append(f"       {when(t)}  to {st}: {what}")

    lines += [
        "",
        f"[{mark(ok['url_host'])}] URL host: {r.host_agree} of {r.browser_minutes} browser minutes agree "
        f"({pct(r.host_share)}; need {pct(PASS_SHARE)})",
    ]
    for cause, n in Counter(d.cause for d in r.host_disagreements).most_common():
        lines.append(f"       {n:5d} min  {cause}")
    hpairs = Counter((d.aw, d.agent) for d in r.host_disagreements if d.cause == "different host")
    for (a, g), n in hpairs.most_common(10):
        lines.append(f"              {n:5d} min  ActivityWatch: {a}  |  agent: {g}")

    if details:
        lines += ["", "Every foreground-app disagreement:"]
        for s, e, d in spans(r.app_disagreements):
            n = e - s + 1
            lines.append(f"  {when(s * 60)}  {n:3d} min  {d.cause:28s}  AW: {d.aw}  |  agent: {d.agent}")
        lines += ["", "Every URL-host disagreement:"]
        for s, e, d in spans(r.host_disagreements):
            n = e - s + 1
            lines.append(f"  {when(s * 60)}  {n:3d} min  {d.cause:28s}  AW: {d.aw}  |  agent: {d.agent}")

    lines += ["", "Gate 1: " + ("PASS" if all(ok.values()) else "FAIL")]
    return "\n".join(lines)


def report_json(r: Report) -> dict:
    return {
        "window": [r.window_start, r.window_end],
        "minutes_compared": r.minutes_compared,
        "excluded": dict(r.excluded),
        "foreground_app": {
            "active_minutes": r.app_active_minutes,
            "agree": r.app_agree,
            "share": r.app_share,
            "disagreements": [d.__dict__ for d in r.app_disagreements],
            "agent_active_aw_away": r.agent_active_aw_away,
        },
        "idle_boundaries": {
            "total": r.idle_total,
            "within": r.idle_within,
            "threshold_s": r.idle_threshold_s,
            "offsets_s": r.idle_offsets,
            "outliers": [{"time": t, "to": st, "offset_s": off} for t, st, off in r.idle_outliers],
        },
        "url_host": {
            "browser_minutes": r.browser_minutes,
            "agree": r.host_agree,
            "share": r.host_share,
            "disagreements": [d.__dict__ for d in r.host_disagreements],
        },
        "passed": r.passed,
    }


# --- Command line ----------------------------------------------------------


def default_buffer() -> Path:
    if sys.platform == "darwin":
        return Path.home() / "Library/Application Support/com.orcapo.agent/buffer.sqlite3"
    if sys.platform == "win32":
        import os

        return Path(os.environ.get("APPDATA", "")) / "com.orcapo.agent/buffer.sqlite3"
    return Path.home() / ".local/share/com.orcapo.agent/buffer.sqlite3"


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description="Compare the Orcapo agent with ActivityWatch (Gate 1).")
    p.add_argument(
        "--agent",
        type=Path,
        default=None,
        help="agent buffer.sqlite3 or an export-aw JSON (default: this laptop's buffer)",
    )
    src = p.add_mutually_exclusive_group()
    src.add_argument("--aw-export", type=Path, help="ActivityWatch export JSON")
    src.add_argument("--aw-url", help="running ActivityWatch, e.g. http://localhost:5600")
    p.add_argument("--start", help="only from this local date/time, e.g. 2027-01-04 or 2027-01-04T08:00")
    p.add_argument("--end", help="only until this local date/time (exclusive)")
    p.add_argument("--hours", default="08:00-19:00", help="agent work hours, or 'all' (default 08:00-19:00)")
    p.add_argument("--days", default="mon-fri", help="work days (default mon-fri)")
    p.add_argument(
        "--tz", default=None, help="IANA time zone for hours and output (default: this computer's)"
    )
    p.add_argument(
        "--idle-threshold", type=float, default=DEFAULT_IDLE_THRESHOLD_S, help="seconds (default 180)"
    )
    p.add_argument(
        "--alias",
        action="append",
        default=[],
        metavar="AW=AGENT",
        help="treat an ActivityWatch app name as an agent app name",
    )
    p.add_argument("--details", action="store_true", help="list every disagreement")
    p.add_argument("--json", type=Path, help="also write the report as JSON")
    p.add_argument(
        "--export-agent",
        type=Path,
        metavar="OUT.json",
        help="write the agent's redacted events as an ActivityWatch-format export (for the analysis pipeline)",
    )
    a = p.parse_args(argv)
    if not (a.aw_export or a.aw_url or a.export_agent):
        p.error("give --aw-export or --aw-url to compare, or --export-agent to export")

    tz = ZoneInfo(a.tz) if a.tz else datetime.now().astimezone().tzinfo
    aliases = dict(x.split("=", 1) for x in a.alias)

    def local(s: str | None) -> datetime | None:
        if not s:
            return None
        dt = datetime.fromisoformat(s)
        return dt.replace(tzinfo=tz) if dt.tzinfo is None else dt

    start, end = local(a.start), local(a.end)
    agent_path = a.agent or default_buffer()
    if a.export_agent:
        if agent_path.suffix.lower() == ".json":
            p.error("--export-agent needs the agent's buffer.sqlite3, not a JSON export")
        try:
            out = export_buffer(agent_path, start, end)
        except (OSError, sqlite3.Error) as e:
            print(f"aw_compare: cannot read the agent buffer: {e}", file=sys.stderr)
            return 2
        a.export_agent.write_text(json.dumps(out, indent=1))
        counts = ", ".join(
            f"{b['type']} {len(b['events'])}"
            for b in sorted(out["buckets"].values(), key=lambda b: b["type"])
        )
        print(f"Exported {counts or 'no events'} to {a.export_agent}")
        if not (a.aw_export or a.aw_url):
            return 0
    try:
        agent = load_agent(agent_path)
        aw_raw = json.loads(a.aw_export.read_text()) if a.aw_export else fetch_aw(a.aw_url, start, end)
    except (OSError, sqlite3.Error, json.JSONDecodeError) as e:
        print(f"aw_compare: cannot read input: {e}", file=sys.stderr)
        return 2
    aw = timeline_from_buckets(aw_raw)
    if start or end:
        lo = start.timestamp() if start else float("-inf")
        hi = end.timestamp() if end else float("inf")
        for t in (agent, aw):
            for name in ("window", "afk", "web", "pause"):
                setattr(
                    t,
                    name,
                    [
                        Ev(max(e.start, lo), min(e.end, hi), e.data)
                        for e in getattr(t, name)
                        if e.end > lo and e.start < hi
                    ],
                )

    try:
        r = compare(agent, aw, parse_hours(a.hours, a.days, tz), a.idle_threshold, aliases)
    except ValueError as e:
        print(f"aw_compare: {e}", file=sys.stderr)
        return 2
    print(render(r, tz, a.details))
    if a.json:
        a.json.write_text(json.dumps(report_json(r), indent=2))
    return 0 if all(r.passed.values()) else 1


if __name__ == "__main__":
    sys.exit(main())
