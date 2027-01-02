"""Tests for aw_compare. Synthetic data only."""

import json
import sqlite3
import sys
import tempfile
import unittest
from datetime import UTC, datetime
from pathlib import Path
from zoneinfo import ZoneInfo

sys.path.insert(0, str(Path(__file__).parent))
import aw_compare as awc  # noqa: E402

# Monday 2027-01-04 09:00 UTC.
T0 = datetime(2027, 1, 4, 9, 0, tzinfo=UTC).timestamp()


def iso(t: float) -> str:
    return datetime.fromtimestamp(t, UTC).isoformat(timespec="milliseconds").replace("+00:00", "Z")


def raw(start_min: float, minutes: float, data: dict) -> dict:
    return {"timestamp": iso(T0 + start_min * 60), "duration": minutes * 60, "data": data}


def aw_export(window=(), afk=(), web=()) -> dict:
    return {
        "buckets": {
            "aw-watcher-window_host": {"type": "currentwindow", "events": list(window)},
            "aw-watcher-afk_host": {"type": "afkstatus", "events": list(afk)},
            "aw-watcher-web-chrome_host": {"type": "web.tab.current", "events": list(web)},
            "aw-stopwatch": {"type": "general.stopwatch", "events": [raw(0, 5, {"label": "x"})]},
        }
    }


def win(app, title="synthetic"):
    return {"app": app, "title": title}


def web(url, incognito=False):
    return {"url": url, "title": "synthetic", "audible": False, "incognito": incognito, "tabCount": 3}


ACTIVE = {"status": "not-afk"}
AWAY = {"status": "afk"}


def session(editor_min=30, browser_min=30, host="https://docs.example.com/a"):
    """Editor then Chrome, all active."""
    total = editor_min + browser_min
    return aw_export(
        window=[
            raw(0, editor_min, win("Synthetic Editor")),
            raw(editor_min, browser_min, win("Google Chrome")),
        ],
        afk=[raw(0, total, ACTIVE)],
        web=[raw(0, total, web(host))],
    )


def compare(agent, aw, hours=None, **kw):
    return awc.compare(awc.timeline_from_buckets(agent), awc.timeline_from_buckets(aw), hours, **kw)


class Normalizing(unittest.TestCase):
    def test_app_names(self):
        self.assertEqual(awc.normalize_app("chrome.exe", {}), "google chrome")
        self.assertEqual(awc.normalize_app("Google Chrome", {}), "google chrome")
        self.assertEqual(awc.normalize_app("msedge.exe", {}), "microsoft edge")
        self.assertEqual(awc.normalize_app("Code.exe", {}), "code")
        self.assertEqual(awc.normalize_app("WINWORD.EXE", {"winword": "microsoft word"}), "microsoft word")

    def test_hosts(self):
        self.assertEqual(awc.normalize_host("https://www.Example.com:8443/x?q=1"), "example.com")
        self.assertEqual(awc.normalize_host("https://docs.example.com/<ID>"), "docs.example.com")
        self.assertEqual(awc.normalize_host("chrome://newtab/"), "newtab")
        self.assertEqual(awc.normalize_host(""), "")

    def test_minutes_split_at_boundaries(self):
        e = awc.Ev(90.0, 200.0, {"app": "a"})
        m = awc.per_minute([e], lambda d: d["app"])
        self.assertEqual({k: v["a"] for k, v in m.items()}, {1: 30.0, 2: 60.0, 3: 20.0})


class ForegroundApp(unittest.TestCase):
    def test_identical_recordings_agree_fully(self):
        r = compare(session(), session())
        self.assertEqual(r.app_active_minutes, r.app_agree)
        self.assertGreater(r.app_active_minutes, 50)
        self.assertTrue(all(r.passed.values()))

    def test_windows_process_names_match_agent_names(self):
        aw = session()
        aw["buckets"]["aw-watcher-window_host"]["events"][1]["data"]["app"] = "chrome.exe"
        self.assertEqual(compare(session(), aw).app_share, 1.0)

    def test_a_different_app_is_a_listed_disagreement(self):
        agent = session()
        agent["buckets"]["aw-watcher-window_host"]["events"] = [
            raw(0, 20, win("Synthetic Editor")),
            raw(20, 10, win("Synthetic Terminal")),
            raw(30, 30, win("Google Chrome")),
        ]
        r = compare(agent, session())
        self.assertFalse(r.passed["foreground_app"])
        diffs = [d for d in r.app_disagreements if d.cause == "different app"]
        self.assertEqual(len(diffs), 10)
        self.assertEqual((diffs[0].aw, diffs[0].agent), ("synthetic editor", "synthetic terminal"))

    def test_small_differences_still_pass(self):
        agent = session(editor_min=31, browser_min=29)  # switched one minute later
        r = compare(agent, session())
        self.assertGreaterEqual(r.app_share, 0.95)
        self.assertTrue(r.passed["foreground_app"])

    def test_causes_when_the_agent_is_away_or_missing(self):
        agent = session()
        agent["buckets"]["aw-watcher-afk_host"]["events"] = [
            raw(0, 20, ACTIVE),
            raw(20, 10, AWAY),
            raw(40, 20, ACTIVE),  # 30-40: agent recorded nothing
        ]
        agent["buckets"]["aw-watcher-window_host"]["events"] = [
            raw(0, 20, win("Synthetic Editor")),
            raw(40, 20, win("Google Chrome")),
        ]
        r = compare(agent, session())
        causes = {d.cause for d in r.app_disagreements}
        self.assertEqual(causes, {"agent says away", "agent not recording"})

    def test_minutes_activitywatch_calls_away_are_not_counted(self):
        aw = session()
        aw["buckets"]["aw-watcher-afk_host"]["events"] = [raw(0, 30, ACTIVE), raw(30, 30, AWAY)]
        r = compare(session(), aw)
        self.assertLessEqual(r.app_active_minutes, 30)
        self.assertGreaterEqual(r.agent_active_aw_away, 28)


class Exclusions(unittest.TestCase):
    def test_outside_work_hours_is_excluded(self):
        # 09:00-10:00 UTC; work hours end at 09:30. After 09:30 the two
        # recordings differ, but those minutes don't count.
        hours = awc.parse_hours("08:00-09:30", "mon-fri", UTC)
        agent = session()
        agent["buckets"]["aw-watcher-window_host"]["events"] = [
            raw(0, 30, win("Synthetic Editor")),
            raw(30, 30, win("Synthetic Terminal")),
        ]
        r = compare(agent, session(), hours)
        self.assertTrue(r.passed["foreground_app"])
        self.assertGreater(r.excluded["outside work hours"], 25)
        self.assertEqual(r.app_disagreements, [])

    def test_weekends_are_excluded(self):
        hours = awc.parse_hours("00:00-23:59", "tue-fri", UTC)  # T0 is a Monday
        r = compare(session(), session(), hours)
        self.assertEqual(r.minutes_compared, 0)
        self.assertFalse(r.passed["foreground_app"])  # nothing compared is not a pass

    def test_time_zone_places_the_hours(self):
        # 09:00 UTC is 01:00 in Los Angeles: outside 08:00-19:00.
        hours = awc.parse_hours("08:00-19:00", "mon-fri", ZoneInfo("America/Los_Angeles"))
        r = compare(session(), session(), hours)
        self.assertEqual(r.minutes_compared, 0)

    def test_agent_pauses_are_excluded(self):
        agent = session()
        agent["buckets"]["aw-watcher-window_host"]["events"] = [
            raw(0, 20, win("Synthetic Editor")),
            raw(30, 30, win("Google Chrome")),
        ]
        agent["buckets"]["aw-watcher-afk_host"]["events"] = [raw(0, 20, ACTIVE), raw(30, 30, ACTIVE)]
        t = awc.timeline_from_buckets(agent)
        t.pause.append(awc.Ev(T0 + 20 * 60, T0 + 30 * 60, {}))
        r = awc.compare(t, awc.timeline_from_buckets(session()), None)
        self.assertEqual(r.excluded["agent paused"], 10)
        self.assertTrue(r.passed["foreground_app"])

    def test_private_browsing_is_excluded(self):
        aw = session()
        aw["buckets"]["aw-watcher-web-chrome_host"]["events"] = [
            raw(0, 40, web("https://docs.example.com/a")),
            raw(40, 20, web("https://private.example/", incognito=True)),
        ]
        agent = session(editor_min=30, browser_min=10)
        agent["buckets"]["aw-watcher-afk_host"]["events"] = [raw(0, 60, ACTIVE)]
        r = compare(agent, aw)
        self.assertEqual(r.excluded["private browsing"], 20)
        self.assertTrue(r.passed["foreground_app"])


class IdleBoundaries(unittest.TestCase):
    def afk(self, switch_min):
        return [raw(0, switch_min, ACTIVE), raw(switch_min, 60 - switch_min, AWAY)]

    def with_afk(self, events):
        x = session()
        x["buckets"]["aw-watcher-afk_host"]["events"] = events
        return x

    def test_close_switches_pass(self):
        r = compare(self.with_afk(self.afk(31)), self.with_afk(self.afk(30)))
        self.assertEqual((r.idle_total, r.idle_within), (1, 1))
        self.assertAlmostEqual(r.idle_offsets[0], 60.0)

    def test_far_switches_fail(self):
        r = compare(self.with_afk(self.afk(40)), self.with_afk(self.afk(30)))
        self.assertEqual(r.idle_within, 0)
        self.assertFalse(r.passed["idle_boundaries"])
        self.assertEqual(r.idle_outliers[0][1], "afk")

    def test_missing_switch_is_an_outlier(self):
        r = compare(self.with_afk([raw(0, 60, ACTIVE)]), self.with_afk(self.afk(30)))
        self.assertIsNone(r.idle_outliers[0][2])


class UrlHost(unittest.TestCase):
    def test_redacted_agent_urls_match_on_host(self):
        agent = session(host="https://docs.example.com/<ID>")
        aw = session(host="https://www.docs.example.com/1234567890?q=x")
        r = compare(agent, aw)
        self.assertEqual(r.browser_minutes, r.host_agree)
        self.assertGreater(r.browser_minutes, 25)

    def test_only_browser_minutes_count(self):
        r = compare(session(), session())
        self.assertLessEqual(r.browser_minutes, 31)

    def test_missing_and_different_hosts_are_listed(self):
        agent = session()
        agent["buckets"]["aw-watcher-web-chrome_host"]["events"] = [
            raw(30, 10, web("https://other.example/"))
        ]
        r = compare(agent, session())
        causes = {d.cause for d in r.host_disagreements}
        self.assertEqual(causes, {"different host", "agent has no web event"})
        self.assertFalse(r.passed["url_host"])


class Loading(unittest.TestCase):
    def test_reads_the_agent_buffer_read_only(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "buffer.sqlite3"
            conn = sqlite3.connect(path)
            conn.execute(
                "CREATE TABLE events (id INTEGER PRIMARY KEY, source TEXT, timestamp TEXT, duration REAL, data TEXT, redacted INTEGER)"
            )
            rows = [
                ("window", iso(T0), 600.0, json.dumps(win("Synthetic Editor"))),
                ("afk", iso(T0), 600.0, json.dumps(ACTIVE)),
                ("web", iso(T0), 60.0, json.dumps(web("https://docs.example.com/"))),
                ("pause", iso(T0 + 600), 120.0, "{}"),
            ]
            conn.executemany(
                "INSERT INTO events (source, timestamp, duration, data, redacted) VALUES (?, ?, ?, ?, 1)",
                rows,
            )
            conn.commit()
            conn.close()
            before = path.read_bytes()
            t = awc.load_agent(path)
            self.assertEqual((len(t.window), len(t.afk), len(t.web), len(t.pause)), (1, 1, 1, 1))
            self.assertEqual(t.pause[0].end - t.pause[0].start, 120.0)
            self.assertEqual(path.read_bytes(), before)

    def test_reads_events_still_in_the_wal(self):
        # Regression: the first Gate 1 run opened the buffer with immutable=1,
        # which skips buffer.sqlite3-wal and silently lost the end of the day.
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "buffer.sqlite3"
            writer = sqlite3.connect(path)
            writer.execute("PRAGMA journal_mode=WAL")
            writer.execute("PRAGMA wal_autocheckpoint=0")
            writer.execute(
                "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT)"
            )
            writer.execute(
                "CREATE TABLE events (id INTEGER PRIMARY KEY, source TEXT, timestamp TEXT, duration REAL, data TEXT, redacted INTEGER)"
            )
            writer.execute("INSERT INTO meta VALUES ('device_id', 'dev-synthetic')")
            writer.commit()
            writer.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            # These rows stay in the WAL: the writer is still open, no checkpoint.
            writer.executemany(
                "INSERT INTO events (source, timestamp, duration, data, redacted) VALUES (?, ?, ?, ?, 1)",
                [
                    ("window", iso(T0), 600.0, json.dumps(win("Synthetic Editor"))),
                    ("afk", iso(T0), 600.0, json.dumps(ACTIVE)),
                ],
            )
            writer.commit()
            wal = Path(str(path) + "-wal")
            self.assertGreater(wal.stat().st_size, 0)
            before = (path.read_bytes(), wal.read_bytes())
            try:
                t = awc.load_agent(path)
                exported = awc.export_buffer(path)
                self.assertEqual((path.read_bytes(), wal.read_bytes()), before)
            finally:
                writer.close()
            self.assertEqual((len(t.window), len(t.afk)), (1, 1))
            self.assertEqual(sum(len(b["events"]) for b in exported["buckets"].values()), 2)
            self.assertFalse(any(Path(d).glob("aw_compare-*")))

    def test_ignores_unknown_buckets_and_bad_events(self):
        x = session()
        x["buckets"]["aw-watcher-window_host"]["events"].append(
            {"timestamp": "nonsense", "duration": 5, "data": {}}
        )
        t = awc.timeline_from_buckets(x)
        self.assertEqual(len(t.window), 2)

    def test_no_overlap_is_an_error(self):
        later = aw_export(window=[raw(600, 10, win("A"))], afk=[raw(600, 10, ACTIVE)])
        with self.assertRaises(ValueError):
            compare(session(), later)


class CommandLine(unittest.TestCase):
    def test_end_to_end_with_files(self):
        with tempfile.TemporaryDirectory() as d:
            a, w, j = Path(d) / "agent.json", Path(d) / "aw.json", Path(d) / "r.json"
            a.write_text(json.dumps(session()))
            w.write_text(json.dumps(session()))
            code = awc.main(
                ["--agent", str(a), "--aw-export", str(w), "--hours", "all", "--tz", "UTC", "--json", str(j)]
            )
            self.assertEqual(code, 0)
            out = json.loads(j.read_text())
            self.assertTrue(all(out["passed"].values()))

    def test_report_never_prints_titles_or_full_urls(self):
        secret_title = "Planted Title 4471"
        aw = session(host="https://docs.example.com/planted-path-9911?q=secret")
        for e in aw["buckets"]["aw-watcher-window_host"]["events"]:
            e["data"]["title"] = secret_title
        agent = session(editor_min=20, browser_min=40)
        r = compare(agent, aw)
        text = awc.render(r, UTC, details=True)
        self.assertNotIn(secret_title, text)
        self.assertNotIn("planted-path", text)
        self.assertNotIn("secret", text)


class ExportAgent(unittest.TestCase):
    def make_buffer(self, d: Path) -> Path:
        path = d / "buffer.sqlite3"
        conn = sqlite3.connect(path)
        conn.execute("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
        conn.execute("INSERT INTO meta VALUES ('device_id', 'd-synthetic')")
        conn.execute(
            "CREATE TABLE events (id INTEGER PRIMARY KEY, source TEXT, timestamp TEXT, duration REAL, data TEXT, redacted INTEGER)"
        )
        rows = [
            ("window", iso(T0), 600.0, json.dumps(win("Synthetic Editor", "notes - <EMAIL>")), 1),
            ("afk", iso(T0), 600.0, json.dumps(ACTIVE), 1),
            ("web", iso(T0 + 60), 60.0, json.dumps(web("https://docs.example.com/<ID>")), 1),
            ("pause", iso(T0 + 600), 120.0, "{}", 1),
            ("window", iso(T0 - 86400), 60.0, json.dumps(win("Old Unredacted", "raw title")), 0),
            ("window", iso(T0 + 86400), 60.0, json.dumps(win("Next Day", "t")), 1),
        ]
        conn.executemany(
            "INSERT INTO events (source, timestamp, duration, data, redacted) VALUES (?, ?, ?, ?, ?)", rows
        )
        conn.commit()
        conn.close()
        return path

    def test_exports_redacted_events_in_the_ingest_shape(self):
        with tempfile.TemporaryDirectory() as d:
            path = self.make_buffer(Path(d))
            before = path.read_bytes()
            out = awc.export_buffer(path)
            self.assertEqual(path.read_bytes(), before)
        b = out["buckets"]
        self.assertEqual(
            set(b),
            {
                "aw-watcher-window_d-synthetic",
                "aw-watcher-afk_d-synthetic",
                "aw-watcher-web-chrome_d-synthetic",
            },
        )
        self.assertEqual(b["aw-watcher-window_d-synthetic"]["type"], "currentwindow")
        titles = [e["data"]["title"] for e in b["aw-watcher-window_d-synthetic"]["events"]]
        self.assertNotIn("raw title", titles)  # unredacted rows are never exported
        self.assertIn("notes - <EMAIL>", titles)
        self.assertFalse(any("pause" in k for k in b))

    def test_date_range_picks_events_by_start(self):
        with tempfile.TemporaryDirectory() as d:
            path = self.make_buffer(Path(d))
            start = datetime.fromtimestamp(T0, UTC)
            end = datetime.fromtimestamp(T0 + 3600, UTC)
            out = awc.export_buffer(path, start, end)
        apps = [e["data"]["app"] for e in out["buckets"]["aw-watcher-window_d-synthetic"]["events"]]
        self.assertEqual(apps, ["Synthetic Editor"])

    def test_export_reads_back_as_the_same_timeline(self):
        with tempfile.TemporaryDirectory() as d:
            path = self.make_buffer(Path(d))
            exported = awc.timeline_from_buckets(awc.export_buffer(path))
            direct = awc.load_agent(path)
        self.assertEqual(len(exported.afk), len(direct.afk))
        self.assertEqual(len(exported.web), len(direct.web))

    def test_command_line_export_only(self):
        with tempfile.TemporaryDirectory() as d:
            path = self.make_buffer(Path(d))
            out = Path(d) / "agent-aw.json"
            code = awc.main(["--agent", str(path), "--export-agent", str(out), "--tz", "UTC"])
            self.assertEqual(code, 0)
            self.assertIn("buckets", json.loads(out.read_text()))

    def test_command_line_needs_something_to_do(self):
        with self.assertRaises(SystemExit):
            awc.main(["--tz", "UTC"])


if __name__ == "__main__":
    unittest.main()
