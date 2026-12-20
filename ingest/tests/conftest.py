"""Fixtures. Synthetic data only (§12).

Runs on SQLite by default; set ORCAPO_TEST_DATABASE_URL to a Postgres URL
(postgresql+pg8000://...) to run the same tests against Postgres.
"""

from __future__ import annotations

import gzip
import json
import os
import uuid

import pytest
from fastapi.testclient import TestClient

from orcapo_ingest import db, service
from orcapo_ingest.app import create_app
from orcapo_ingest.config import Settings
from orcapo_ingest.redact import PresidioScrubber


@pytest.fixture(scope="session")
def scrubber():
    s = Settings()
    return PresidioScrubber(s.presidio_entities, s.presidio_min_score, s.presidio_model)


@pytest.fixture
def engine(tmp_path):
    url = os.environ.get("ORCAPO_TEST_DATABASE_URL") or f"sqlite:///{tmp_path}/test.sqlite3"
    eng = db.make_engine(url)
    db.metadata.drop_all(eng)
    db.metadata.create_all(eng)
    yield eng
    eng.dispose()


@pytest.fixture
def client(engine, scrubber):
    app = create_app(Settings(max_events_per_batch=100), engine=engine, scrubber=scrubber)
    return TestClient(app)


class Api:
    """Helpers for an enrolled synthetic device."""

    def __init__(self, client: TestClient, engine, tenant: str = "tenant-a"):
        self.client = client
        self.engine = engine
        self.tenant = tenant
        with engine.begin() as conn:
            if not conn.execute(db.tenants.select().where(db.tenants.c.id == tenant)).first():
                service.create_tenant(conn, tenant, f"Synthetic {tenant}")

    def code(self, user: str | None = None) -> tuple[str, str]:
        with self.engine.begin() as conn:
            return service.issue_enrollment_code(conn, self.tenant, user, ttl_days=14)

    def enroll(self, device_id: str | None = None, user: str | None = None) -> dict:
        code, _ = self.code(user)
        r = self.client.post(
            "/v1/enroll",
            json={
                "enrollment_code": code,
                "device_id": device_id or str(uuid.uuid4()),
                "platform": "macos",
                "agent_version": "0.1.0",
            },
        )
        assert r.status_code == 200, r.text
        return r.json()


def event(dev: dict, source: str = "window", data: dict | None = None, **over) -> dict:
    default = {
        "window": {"app": "Synthetic Editor", "title": "draft.md"},
        "afk": {"status": "not-afk"},
        "web": {
            "url": "https://docs.example.com/guide",
            "title": "Guide",
            "incognito": False,
            "audible": False,
            "tabCount": 3,
            "browser": "chrome",
        },
    }.get(source, {})
    ev = {
        "schema_version": 1,
        "tenant_id": dev["tenant_id"],
        "device_id": dev["device_id"],
        "user_id": dev["user_id"],
        "source": source,
        "timestamp": "2026-06-01T16:00:00.000Z",
        "duration": 12.5,
        "data": data or default,
        "redacted": True,
        "agent_version": "0.1.0",
    }
    ev.update(over)
    return ev


def batch(dev: dict, events: list[dict], batch_id: str | None = None, **over) -> dict:
    b = {
        "schema_version": 1,
        "device_id": dev["device_id"],
        "timezone": "America/Los_Angeles",
        "agent_version": "0.1.0",
        "batch_id": batch_id or str(uuid.uuid4()),
        "events": events,
    }
    b.update(over)
    return b


def post_batch(client: TestClient, dev: dict, body: dict, gz: bool = False, token: str | None = None):
    headers = {"Authorization": f"Bearer {token or dev['device_token']}"}
    raw = json.dumps(body).encode()
    if gz:
        raw = gzip.compress(raw)
        headers["Content-Encoding"] = "gzip"
    headers["Content-Type"] = "application/json"
    return client.post("/v1/batches", content=raw, headers=headers)


@pytest.fixture
def api(client, engine) -> Api:
    return Api(client, engine)
