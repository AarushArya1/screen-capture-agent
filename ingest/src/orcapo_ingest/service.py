"""Business logic: tenants, enrollment, batches, policy.

Functions take a SQLAlchemy connection inside a transaction. Every query that
touches tenant data filters on `tenant_id`.
"""

from __future__ import annotations

import hashlib
import secrets
from collections import Counter
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone

import sqlalchemy as sa
from sqlalchemy.exc import IntegrityError

from . import db
from .redact import Scrubber, scrub_event_data
from .schemas import Batch, BatchResult, EnrollRequest, Policy

DEVICE_TOKEN_PREFIX = "odt_"
ENROLL_CODE_PREFIX = "oec_"


class ServiceError(Exception):
    """An error with an HTTP status. `message` never contains event data."""

    def __init__(self, status: int, message: str) -> None:
        super().__init__(message)
        self.status = status
        self.message = message


@dataclass(frozen=True)
class DeviceContext:
    tenant_id: str
    device_id: str
    user_id: str


def now() -> datetime:
    return datetime.now(timezone.utc)


def _hash(secret: str) -> str:
    return hashlib.sha256(secret.encode()).hexdigest()


def _aware(dt: datetime | None) -> datetime | None:
    # SQLite returns naive datetimes; everything stored is UTC.
    if dt is not None and dt.tzinfo is None:
        return dt.replace(tzinfo=timezone.utc)
    return dt


# ---- Tenants and policy -----------------------------------------------------


def create_tenant(conn: sa.Connection, tenant_id: str, name: str) -> None:
    policy = Policy()
    try:
        conn.execute(
            db.tenants.insert().values(
                id=tenant_id,
                name=name,
                policy=policy.model_dump(),
                policy_version=policy.policy_version,
                created_at=now(),
            )
        )
    except IntegrityError as e:
        raise ServiceError(409, "tenant already exists") from e


def get_policy(conn: sa.Connection, tenant_id: str) -> Policy:
    row = conn.execute(
        sa.select(db.tenants.c.policy).where(db.tenants.c.id == tenant_id)
    ).one_or_none()
    if row is None:
        raise ServiceError(404, "unknown tenant")
    return Policy.model_validate(row.policy)


def set_policy(conn: sa.Connection, tenant_id: str, policy: dict) -> Policy:
    """Replace the tenant policy; `policy_version` is bumped by the server."""
    current = get_policy(conn, tenant_id)
    new = Policy.model_validate({**policy, "policy_version": current.policy_version + 1})
    conn.execute(
        db.tenants.update()
        .where(db.tenants.c.id == tenant_id)
        .values(policy=new.model_dump(), policy_version=new.policy_version)
    )
    return new


# ---- Enrollment -------------------------------------------------------------


def issue_enrollment_code(
    conn: sa.Connection, tenant_id: str, user_id: str | None, ttl_days: int
) -> tuple[str, str]:
    """Create a single-use code. Returns (code, user_id). The user_id is
    pseudonymous; its mapping to a person stays with the client's admin."""
    get_policy(conn, tenant_id)  # tenant must exist
    user_id = user_id or f"u-{secrets.token_hex(6)}"
    code = ENROLL_CODE_PREFIX + secrets.token_urlsafe(18)
    conn.execute(
        db.enrollment_codes.insert().values(
            code_hash=_hash(code),
            tenant_id=tenant_id,
            user_id=user_id,
            expires_at=now() + timedelta(days=ttl_days),
        )
    )
    return code, user_id


def enroll(conn: sa.Connection, req: EnrollRequest) -> tuple[str, DeviceContext]:
    code = conn.execute(
        sa.select(db.enrollment_codes).where(
            db.enrollment_codes.c.code_hash == _hash(req.enrollment_code)
        )
    ).one_or_none()
    # One message for unknown, used and expired codes.
    if code is None or code.used_at is not None or _aware(code.expires_at) < now():
        raise ServiceError(403, "invalid or expired enrollment code")

    device_id = str(req.device_id)
    existing = conn.execute(
        sa.select(db.devices.c.tenant_id).where(db.devices.c.id == device_id)
    ).one_or_none()
    if existing is not None and existing.tenant_id != code.tenant_id:
        raise ServiceError(409, "device is enrolled in another tenant")

    token = DEVICE_TOKEN_PREFIX + secrets.token_urlsafe(32)
    values = dict(
        tenant_id=code.tenant_id,
        user_id=code.user_id,
        token_hash=_hash(token),
        platform=req.platform,
        agent_version=req.agent_version,
        enrolled_at=now(),
        revoked_at=None,
    )
    if existing is None:
        conn.execute(db.devices.insert().values(id=device_id, **values))
    else:
        # Re-enrollment in the same tenant replaces the old token.
        conn.execute(db.devices.update().where(db.devices.c.id == device_id).values(**values))
    conn.execute(
        db.enrollment_codes.update()
        .where(db.enrollment_codes.c.code_hash == code.code_hash)
        .values(used_at=now())
    )
    return token, DeviceContext(code.tenant_id, device_id, code.user_id)


def authenticate(conn: sa.Connection, token: str) -> DeviceContext:
    row = conn.execute(
        sa.select(db.devices.c.id, db.devices.c.tenant_id, db.devices.c.user_id).where(
            db.devices.c.token_hash == _hash(token),
            db.devices.c.revoked_at.is_(None),
        )
    ).one_or_none()
    if row is None:
        raise ServiceError(401, "invalid or revoked device token")
    return DeviceContext(row.tenant_id, row.id, row.user_id)


def revoke_device(conn: sa.Connection, device_id: str) -> None:
    res = conn.execute(
        db.devices.update()
        .where(db.devices.c.id == device_id, db.devices.c.revoked_at.is_(None))
        .values(revoked_at=now())
    )
    if res.rowcount == 0:
        raise ServiceError(404, "no active device with that id")


# ---- Batches ----------------------------------------------------------------


def check_batch(ctx: DeviceContext, batch: Batch, max_events: int) -> None:
    """Identity and privacy checks that reject the whole batch."""
    if batch.device_id != ctx.device_id:
        raise ServiceError(403, "batch device_id does not match the device token")
    if len(batch.events) > max_events:
        raise ServiceError(413, f"at most {max_events} events per batch")
    for i, ev in enumerate(batch.events):
        if (ev.tenant_id, ev.device_id, ev.user_id) != (ctx.tenant_id, ctx.device_id, ctx.user_id):
            raise ServiceError(403, f"event {i}: tenant, device or user does not match the token")
        if not ev.redacted:
            # The agent must redact before upload (§8.2). Fail closed.
            raise ServiceError(422, f"event {i}: unredacted events are refused")
        if ev.ts_utc() > now() + timedelta(days=1):
            raise ServiceError(422, f"event {i}: timestamp is more than a day in the future")


def store_batch(
    conn: sa.Connection, ctx: DeviceContext, batch: Batch, scrubber: Scrubber, max_events: int
) -> BatchResult:
    check_batch(ctx, batch, max_events)
    counts: Counter[str] = Counter()
    rows = []
    for ev in batch.events:
        data = ev.data.model_dump()
        if ev.source == "web" and data["incognito"]:
            # The agent should never send these (§8.2 rule 1); drop if it does.
            counts["dropped_incognito"] += 1
            continue
        data, c = scrub_event_data(ev.source, data, scrubber)
        counts.update(c)
        rows.append(
            dict(
                tenant_id=ctx.tenant_id,
                user_id=ctx.user_id,
                device_id=ctx.device_id,
                batch_id=str(batch.batch_id),
                source=ev.source,
                timestamp=ev.ts_utc(),
                duration=ev.duration,
                data=data,
                schema_version=ev.schema_version,
                agent_version=ev.agent_version,
            )
        )
    dropped = len(batch.events) - len(rows)
    redactions = {k: v for k, v in counts.items() if k != "dropped_incognito"}

    # Idempotency (§6.4): the batch row's primary key is (device_id, batch_id).
    # A duplicate fails this insert, and the caller's transaction rolls back.
    conn.execute(
        db.batches.insert().values(
            device_id=ctx.device_id,
            batch_id=str(batch.batch_id),
            tenant_id=ctx.tenant_id,
            received_at=now(),
            timezone=batch.timezone,
            agent_version=batch.agent_version,
            event_count=len(rows),
            redaction_counts=dict(counts),
        )
    )
    if rows:
        conn.execute(db.events.insert(), rows)
    conn.execute(
        db.devices.update()
        .where(db.devices.c.id == ctx.device_id, db.devices.c.tenant_id == ctx.tenant_id)
        .values(last_seen_at=now(), timezone=batch.timezone, agent_version=batch.agent_version)
    )
    return BatchResult(
        status="stored",
        batch_id=batch.batch_id,
        stored=len(rows),
        dropped=dropped,
        redactions=redactions,
    )


def is_duplicate(conn: sa.Connection, ctx: DeviceContext, batch_id: str) -> bool:
    return (
        conn.execute(
            sa.select(sa.literal(1)).where(
                db.batches.c.device_id == ctx.device_id,
                db.batches.c.tenant_id == ctx.tenant_id,
                db.batches.c.batch_id == batch_id,
            )
        ).first()
        is not None
    )
