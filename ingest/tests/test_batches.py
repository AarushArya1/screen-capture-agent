import gzip
import json
import uuid

import sqlalchemy as sa

from orcapo_ingest import db

from conftest import batch, event, post_batch


def stored(engine) -> list:
    with engine.connect() as conn:
        return list(conn.execute(sa.select(db.events).order_by(db.events.c.id)))


def test_batch_is_stored(api, client, engine):
    dev = api.enroll()
    evs = [event(dev), event(dev, "afk"), event(dev, "web")]
    r = post_batch(client, dev, batch(dev, evs))
    assert r.status_code == 200, r.text
    assert r.json()["status"] == "stored" and r.json()["stored"] == 3
    rows = stored(engine)
    assert [r.source for r in rows] == ["window", "afk", "web"]
    assert rows[0].tenant_id == "tenant-a" and rows[0].user_id == dev["user_id"]
    assert rows[0].data == {"app": "Synthetic Editor", "title": "draft.md"}


def test_duplicate_batch_id_is_stored_once(api, client, engine):
    dev = api.enroll()
    body = batch(dev, [event(dev), event(dev)])
    assert post_batch(client, dev, body).json()["status"] == "stored"
    r = post_batch(client, dev, body)
    assert r.status_code == 200 and r.json()["status"] == "duplicate"
    assert len(stored(engine)) == 2


def test_same_batch_id_from_two_devices_is_not_a_duplicate(api, client, engine):
    a, b = api.enroll(), api.enroll()
    bid = str(uuid.uuid4())
    assert post_batch(client, a, batch(a, [event(a)], batch_id=bid)).json()["status"] == "stored"
    assert post_batch(client, b, batch(b, [event(b)], batch_id=bid)).json()["status"] == "stored"
    assert len(stored(engine)) == 2


def test_gzip_body(api, client, engine):
    dev = api.enroll()
    r = post_batch(client, dev, batch(dev, [event(dev)]), gz=True)
    assert r.status_code == 200, r.text
    assert len(stored(engine)) == 1


def test_gzip_bomb_is_refused(api, client):
    dev = api.enroll()
    bomb = gzip.compress(b"{" + b" " * (20 * 1024 * 1024) + b"}")
    r = client.post(
        "/v1/batches",
        content=bomb,
        headers={"Authorization": f"Bearer {dev['device_token']}", "Content-Encoding": "gzip"},
    )
    assert r.status_code == 413


def test_missing_or_bad_token(api, client):
    dev = api.enroll()
    body = json.dumps(batch(dev, [event(dev)]))
    assert client.post("/v1/batches", content=body).status_code == 401
    assert post_batch(client, dev, batch(dev, [event(dev)]), token="odt_wrong").status_code == 401


def test_identity_must_match_token(api, client, engine):
    a, b = api.enroll(), api.enroll()
    # Batch claims to be device b, sent with a's token.
    assert post_batch(client, a, batch(b, [event(b)]), token=a["device_token"]).status_code == 403
    # Event claims another user.
    assert post_batch(client, a, batch(a, [event(a, user_id="u-someone-else")])).status_code == 403
    assert post_batch(client, a, batch(a, [event(a, tenant_id="tenant-b")])).status_code == 403
    assert stored(engine) == []


def test_unredacted_events_are_refused(api, client, engine):
    dev = api.enroll()
    r = post_batch(client, dev, batch(dev, [event(dev), event(dev, redacted=False)]))
    assert r.status_code == 422
    assert stored(engine) == []


def test_schema_rules(api, client, engine):
    dev = api.enroll()
    bad = [
        event(dev, timestamp="2026-06-01T09:00:00.000-07:00"),  # not UTC
        event(dev, timestamp="2026-06-01 16:00:00"),
        event(dev, duration=-1),
        event(dev, schema_version=2),
        event(dev, data={"app": "x", "title": "y", "keystrokes": "nope"}),  # unknown field
        event(dev, source="clipboard", data={"text": "x"}),
        event(dev, "afk", data={"status": "sleeping"}),
        event(dev, timestamp="2999-01-01T00:00:00.000Z"),  # far future
    ]
    for ev in bad:
        r = post_batch(client, dev, batch(dev, [ev]))
        assert r.status_code == 422, (ev, r.text)
    assert post_batch(client, dev, batch(dev, [event(dev)], timezone="PST")).status_code == 422
    assert post_batch(client, dev, batch(dev, [event(dev)], schema_version=0)).status_code == 422
    assert stored(engine) == []


def test_errors_do_not_echo_submitted_values(api, client):
    dev = api.enroll()
    secret = "Synthetic Secret Title 7f3a"
    r = post_batch(client, dev, batch(dev, [event(dev, data={"app": "x", "title": secret, "extra": secret})]))
    assert r.status_code == 422
    assert secret not in r.text


def test_too_many_events(api, client):
    dev = api.enroll()  # client fixture caps batches at 100 events
    r = post_batch(client, dev, batch(dev, [event(dev)] * 101))
    assert r.status_code == 413


def test_incognito_events_are_dropped(api, client, engine):
    dev = api.enroll()
    web = event(dev, "web")
    web["data"]["incognito"] = True
    r = post_batch(client, dev, batch(dev, [event(dev), web]))
    assert r.status_code == 200
    assert r.json()["stored"] == 1 and r.json()["dropped"] == 1
    assert [row.source for row in stored(engine)] == ["window"]


def test_device_last_seen_and_timezone_recorded(api, client, engine):
    dev = api.enroll()
    post_batch(client, dev, batch(dev, [event(dev)], timezone="Europe/Berlin"))
    with engine.connect() as conn:
        row = conn.execute(sa.select(db.devices).where(db.devices.c.id == dev["device_id"])).one()
    assert row.timezone == "Europe/Berlin" and row.last_seen_at is not None
