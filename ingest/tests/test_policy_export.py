import sqlalchemy as sa
import pytest

from orcapo_ingest import service
from orcapo_ingest.export import export_aw

from conftest import Api, batch, event, post_batch


def auth(dev):
    return {"Authorization": f"Bearer {dev['device_token']}"}


def test_policy_etag_and_update(api, client, engine):
    dev = api.enroll()
    r = client.get("/v1/policy", headers=auth(dev))
    assert r.status_code == 200 and r.headers["etag"] == '"1"'
    assert client.get("/v1/policy", headers={**auth(dev), "If-None-Match": '"1"'}).status_code == 304

    with engine.begin() as conn:
        p = service.set_policy(conn, "tenant-a", {"blocked_apps": ["Synthetic Vault"], "policy_version": 99})
    assert p.policy_version == 2  # the server owns the version
    r = client.get("/v1/policy", headers={**auth(dev), "If-None-Match": '"1"'})
    assert r.status_code == 200 and r.json()["blocked_apps"] == ["Synthetic Vault"]


def test_invalid_policy_is_rejected(api, engine):
    from pydantic import ValidationError

    with engine.begin() as conn, pytest.raises(ValidationError):
        service.set_policy(conn, "tenant-a", {"work_hours": {"start": "25:00"}})


def test_two_devices_dedup_and_export_for_pipeline(api, client, engine):
    """Phase 3 'done when': events from two devices arrive, deduplicated,
    and come out in the pipeline's input format."""
    a, b = api.enroll(user="u-one"), api.enroll(user="u-two")
    body_a = batch(a, [event(a), event(a, "afk", timestamp="2026-06-01T16:00:12.500Z")])
    post_batch(client, a, body_a)
    post_batch(client, a, body_a)  # retry after a lost response
    post_batch(client, b, batch(b, [event(b, "web")]))

    with engine.connect() as conn:
        out = export_aw(conn, "tenant-a")
    buckets = out["buckets"]
    assert set(buckets) == {
        f"aw-watcher-window_{a['device_id']}",
        f"aw-watcher-afk_{a['device_id']}",
        f"aw-watcher-web-chrome_{b['device_id']}",
    }
    win = buckets[f"aw-watcher-window_{a['device_id']}"]
    assert win["type"] == "currentwindow" and win["hostname"] == a["device_id"]
    assert len(win["events"]) == 1
    ev = win["events"][0]
    assert ev["timestamp"] == "2026-06-01T16:00:00.000+00:00"
    assert ev["duration"] == 12.5 and ev["data"]["app"] == "Synthetic Editor"

    with engine.connect() as conn:
        only_two = export_aw(conn, "tenant-a", user_id="u-two")
    assert list(only_two["buckets"]) == [f"aw-watcher-web-chrome_{b['device_id']}"]


def test_tenants_are_isolated(api, client, engine):
    a = api.enroll()
    other = Api(client, engine, tenant="tenant-b").enroll()
    post_batch(client, a, batch(a, [event(a)]))
    post_batch(client, other, batch(other, [event(other)]))
    with engine.connect() as conn:
        mine = export_aw(conn, "tenant-a")
    hosts = {bk["hostname"] for bk in mine["buckets"].values()}
    assert hosts == {a["device_id"]}
