# aw_compare: the Gate 1 check

Compares one day (or more) of the Orcapo agent's data with ActivityWatch's,
minute by minute (CAPTURE_AGENT_CONTEXT.md §11). Python 3.11+, standard
library only.

| Check | Passes when |
| --- | --- |
| Foreground app | Same app in at least 95% of active minutes |
| Idle boundaries | At least 95% of ActivityWatch's active/away switches have a matching agent switch within the idle threshold (180 s) |
| URL host | Same host in at least 95% of browser minutes |

ActivityWatch is the reference: a minute is "active" when its AFK watcher says
not-afk for most of the minute. Only minutes both agents could record are
compared. Left out, and counted in the report:
- minutes outside the agent's work hours (default weekdays 08:00–19:00);
- minutes the agent was paused;
- minutes in a private browser window (ActivityWatch's web watcher marks them).

Every disagreement is listed with its cause: `different app`, `agent says
away`, `agent not recording`, `agent has no window`, or for hosts `different
host` and `agent has no web event`.

## Running the Gate 1 day

1. Install [ActivityWatch](https://activitywatch.net/) as an app, plus its
   Chrome extension (aw-watcher-web). Using it as an installed app is fine
   under the license rules (§4); never copy its code.
2. Start both the Orcapo agent and ActivityWatch in the morning and work
   normally. Quit the Orcapo agent from its menu-bar icon at the end of the day.
3. Compare, with ActivityWatch still running:
   ```sh
   python3 tools/aw_compare/aw_compare.py --aw-url http://localhost:5600 --start 2027-01-04 --end 2027-01-05
   ```
   The agent's buffer on this laptop is read by default. The tool reads a
   temporary copy of it, including recent events still in
   `buffer.sqlite3-wal`, and never changes the agent's files. Add
   `--details` to list every disagreement, and `--json report.json` to save it.

For a day recorded with the developer override (`--features dev-all-hours`,
e.g. on a weekend), add `--hours all` so no minutes are skipped as outside
work hours.

Exit code: 0 if all three checks pass, 1 if any fails, 2 for bad input.

### Running the analysis pipeline on both recordings (a Gate 2 preview)

Export the agent's data for the same day in ActivityWatch's format, then run
the analysis pipeline on it and on ActivityWatch's own export:

```sh
python3 tools/aw_compare/aw_compare.py --export-agent agent-day.json --start 2027-01-04 --end 2027-01-05
```

The file has the same shape as the ingest API's `export-aw`: buckets named by
`device_id`, only redacted events, no pause markers. Events are picked by start
time in the local time zone (`--tz` to change it). It holds real titles and
addresses (redacted), so keep it out of the repository and delete it when done.
Add `--aw-url` or `--aw-export` to export and compare in one run.

### Other options

| Option | Use |
| --- | --- |
| `--agent PATH` | Another buffer, or an `export-aw` JSON from the ingest API |
| `--aw-export PATH` | An ActivityWatch export file instead of its API |
| `--hours 08:00-19:00 --days mon-fri` | The agent's work hours; `--hours all` to compare every minute |
| `--tz America/Los_Angeles` | Time zone for work hours and the report (default: this computer's) |
| `--alias WINWORD=microsoft word` | Treat an ActivityWatch app name as an agent app name (Windows process names) |

## Privacy

The report names apps and URL hosts, never window titles, tab titles or full
URLs. It still describes a real person's day: keep reports of real data out of
the repository and out of shared chats.

## Tests

```sh
cd tools/aw_compare && python3 -m unittest -v
```

Synthetic data only. CI runs them in the `ingest` job.
