import uuid
from datetime import timedelta

import sqlalchemy as sa

from orcapo_ingest import db, service

from conftest import Api, batch, event, post_batch


def test_enroll_returns_token_identity_and_default_policy(api):
    dev = api.enroll(user="u-synthetic")
    assert dev["tenant_id"] == "tenant-a"
    assert dev["user_id"] == "u-synthetic"
    assert dev["device_token"].startswith("odt_")
    assert dev["policy"]["title_only_apps"] == ["Messages", "WhatsApp", "Slack"]
    assert dev["policy"]["work_hours"]["start"] == "08:00"


def test_tokens_and_codes_are_stored_hashed(api, engine):
    dev = api.enroll()
    with engine.connect() as conn:
        dump = " ".join(str(v) for row in conn.execute(sa.select(db.devices)) for v in row)
        codes = " ".join(str(v) for row in conn.execute(sa.select(db.enrollment_codes)) for v in row)
    assert dev["device_token"] not in dump
    assert "oec_" not in codes


def test_code_is_single_use(api, client):
    code, _ = api.code()
    body = {"enrollment_code": code, "device_id": str(uuid.uuid4()), "platform": "windows", "agent_version": "0.1.0"}
    assert client.post("/v1/enroll", json=body).status_code == 200
    body["device_id"] = str(uuid.uuid4())
    r = client.post("/v1/enroll", json=body)
    assert r.status_code == 403


def test_unknown_and_expired_codes_are_refused(api, client, engine):
    body = {"enrollment_code": "oec_not-a-real-code", "device_id": str(uuid.uuid4()), "platform": "macos", "agent_version": "0.1.0"}
    assert client.post("/v1/enroll", json=body).status_code == 403
    code, _ = api.code()
    with engine.begin() as conn:
        conn.execute(db.enrollment_codes.update().values(expires_at=service.now() - timedelta(seconds=1)))
    body["enrollment_code"] = code
    assert client.post("/v1/enroll", json=body).status_code == 403


def test_device_id_must_be_a_uuid(api, client):
    code, _ = api.code()
    body = {"enrollment_code": code, "device_id": "my-laptop-hostname", "platform": "macos", "agent_version": "0.1.0"}
    assert client.post("/v1/enroll", json=body).status_code == 422


def test_reenroll_same_tenant_rotates_token(api, client):
    device_id = str(uuid.uuid4())
    first = api.enroll(device_id=device_id)
    second = api.enroll(device_id=device_id)
    assert first["device_token"] != second["device_token"]
    assert post_batch(client, first, batch(first, [event(first)])).status_code == 401
    assert post_batch(client, second, batch(second, [event(second)])).status_code == 200


def test_device_cannot_move_to_another_tenant(api, client, engine):
    device_id = str(uuid.uuid4())
    api.enroll(device_id=device_id)
    other = Api(client, engine, tenant="tenant-b")
    code, _ = other.code()
    r = client.post("/v1/enroll", json={"enrollment_code": code, "device_id": device_id, "platform": "macos", "agent_version": "0.1.0"})
    assert r.status_code == 409


def test_revoked_device_is_refused(api, client, engine):
    dev = api.enroll()
    with engine.begin() as conn:
        service.revoke_device(conn, dev["device_id"])
    assert post_batch(client, dev, batch(dev, [event(dev)])).status_code == 401
    assert client.get("/v1/policy", headers={"Authorization": f"Bearer {dev['device_token']}"}).status_code == 401
