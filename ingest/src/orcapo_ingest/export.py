"""Adapter into the reconstruction pipeline (§10, Phase 3).

Exports stored events in ActivityWatch's export shape
(`{"buckets": {id: {..., "events": [...]}}}`) so the existing pipeline runs
unchanged. Bucket ids use the stable `device_id` where ActivityWatch used the
hostname (§2). Times are UTC.
"""

from __future__ import annotations

from datetime import datetime, timezone

import sqlalchemy as sa

from . import db

# source -> (bucket id prefix, bucket type, client)
BUCKETS = {
    "window": ("aw-watcher-window", "currentwindow", "aw-watcher-window"),
    "afk": ("aw-watcher-afk", "afkstatus", "aw-watcher-afk"),
    "web": ("aw-watcher-web-chrome", "web.tab.current", "aw-watcher-web-chrome"),
}


def _iso(dt: datetime) -> str:
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt.astimezone(timezone.utc).isoformat(timespec="milliseconds")


def export_aw(
    conn: sa.Connection,
    tenant_id: str,
    user_id: str | None = None,
    since: datetime | None = None,
    until: datetime | None = None,
) -> dict:
    e = db.events.c
    # Pause markers have no ActivityWatch equivalent; the pipeline reads
    # them from the event store, not from this export.
    q = sa.select(db.events).where(e.tenant_id == tenant_id, e.source.in_(list(BUCKETS)))
    if user_id:
        q = q.where(e.user_id == user_id)
    if since:
        q = q.where(e.timestamp >= since)
    if until:
        q = q.where(e.timestamp < until)
    q = q.order_by(e.device_id, e.source, e.timestamp, e.id)

    buckets: dict[str, dict] = {}
    for row in conn.execute(q):
        prefix, btype, client = BUCKETS[row.source]
        bid = f"{prefix}_{row.device_id}"
        bucket = buckets.get(bid)
        if bucket is None:
            bucket = buckets[bid] = {
                "id": bid,
                "created": _iso(row.timestamp),
                "type": btype,
                "client": client,
                "hostname": row.device_id,
                "data": {"user_id": row.user_id},
                "events": [],
            }
        bucket["events"].append(
            {
                "id": row.id,
                "timestamp": _iso(row.timestamp),
                "duration": row.duration,
                "data": row.data,
            }
        )
    return {"buckets": buckets}
