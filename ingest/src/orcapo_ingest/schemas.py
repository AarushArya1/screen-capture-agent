"""Wire formats: events and batches (§6), enrollment, and tenant policy (§7).

Mirrors `agent/src/schema.rs`. Unknown fields are rejected everywhere.
"""

from __future__ import annotations

import math
import re
import uuid
from datetime import datetime, timezone
from typing import Annotated, Literal, Union
from zoneinfo import available_timezones

from pydantic import BaseModel, ConfigDict, Field, field_validator

# The ingest API accepts the current and the previous schema version (§6.2).
SUPPORTED_SCHEMA_VERSIONS = (1,)

_TS = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d{1,6})?Z$")
_ZONES = frozenset(available_timezones())


class Strict(BaseModel):
    model_config = ConfigDict(extra="forbid", str_max_length=4096)


# ---- Event data -------------------------------------------------------------


class WindowData(Strict):
    app: str = Field(max_length=512)
    title: str = Field(max_length=2048)


class WebData(Strict):
    url: str = Field(max_length=4096)
    title: str = Field(max_length=2048)
    incognito: bool
    audible: bool
    tabCount: int = Field(ge=0, le=100_000)
    browser: str = Field(max_length=64)


class AfkData(Strict):
    status: Literal["afk", "not-afk"]


class PauseData(Strict):
    """Pause markers carry no data: timestamp and duration cover the pause (§7)."""


class _EventBase(Strict):
    schema_version: int
    tenant_id: str = Field(min_length=1, max_length=64)
    device_id: str = Field(min_length=1, max_length=64)
    user_id: str = Field(min_length=1, max_length=64)
    timestamp: datetime
    duration: float = Field(ge=0, le=7 * 24 * 3600)
    redacted: bool
    agent_version: str = Field(min_length=1, max_length=32)

    @field_validator("schema_version")
    @classmethod
    def _version(cls, v: int) -> int:
        if v not in SUPPORTED_SCHEMA_VERSIONS:
            raise ValueError(f"unsupported schema_version; supported: {SUPPORTED_SCHEMA_VERSIONS}")
        return v

    @field_validator("timestamp", mode="before")
    @classmethod
    def _utc(cls, v: object) -> object:
        # §6.2: UTC, ISO 8601 with Z. Never local time.
        if not isinstance(v, str) or not _TS.match(v):
            raise ValueError("timestamp must be UTC ISO 8601 ending in Z")
        return v

    @field_validator("duration")
    @classmethod
    def _finite(cls, v: float) -> float:
        if not math.isfinite(v):
            raise ValueError("duration must be finite")
        return v

    def ts_utc(self) -> datetime:
        return self.timestamp.astimezone(timezone.utc)


class WindowEvent(_EventBase):
    source: Literal["window"]
    data: WindowData


class WebEvent(_EventBase):
    source: Literal["web"]
    data: WebData


class AfkEvent(_EventBase):
    source: Literal["afk"]
    data: AfkData


class PauseEvent(_EventBase):
    source: Literal["pause"]
    data: PauseData


Event = Annotated[
    Union[WindowEvent, WebEvent, AfkEvent, PauseEvent], Field(discriminator="source")
]


class Batch(Strict):
    """Upload envelope (§6.4)."""

    schema_version: int
    device_id: str = Field(min_length=1, max_length=64)
    timezone: str = Field(max_length=64)
    agent_version: str = Field(min_length=1, max_length=32)
    batch_id: uuid.UUID
    events: list[Event]

    @field_validator("schema_version")
    @classmethod
    def _version(cls, v: int) -> int:
        if v not in SUPPORTED_SCHEMA_VERSIONS:
            raise ValueError(f"unsupported schema_version; supported: {SUPPORTED_SCHEMA_VERSIONS}")
        return v

    @field_validator("timezone")
    @classmethod
    def _iana(cls, v: str) -> str:
        if v not in _ZONES:
            raise ValueError("timezone must be an IANA name, e.g. America/Los_Angeles")
        return v


class BatchResult(BaseModel):
    status: Literal["stored", "duplicate"]
    batch_id: uuid.UUID
    stored: int
    dropped: int
    redactions: dict[str, int]


# ---- Enrollment -------------------------------------------------------------


class EnrollRequest(Strict):
    enrollment_code: str = Field(min_length=8, max_length=128)
    device_id: uuid.UUID
    platform: Literal["macos", "windows", "linux"]
    agent_version: str = Field(min_length=1, max_length=32)


class EnrollResponse(BaseModel):
    tenant_id: str
    user_id: str
    device_id: str
    device_token: str
    policy: Policy


# ---- Policy (§7) ------------------------------------------------------------

Day = Literal["mon", "tue", "wed", "thu", "fri", "sat", "sun"]
_HHMM = r"^([01]\d|2[0-3]):[0-5]\d$"


class WorkHours(Strict):
    days: list[Day] = ["mon", "tue", "wed", "thu", "fri"]
    start: str = Field("08:00", pattern=_HHMM)
    end: str = Field("19:00", pattern=_HHMM)


class Policy(Strict):
    """Tenant policy. Defaults are the §7 fallback when no policy is set."""

    policy_version: int = Field(1, ge=1)
    capture_enabled: bool = True
    work_hours: WorkHours = WorkHours()
    blocked_apps: list[str] = []
    blocked_domains: list[str] = []
    title_only_apps: list[str] = ["Messages", "WhatsApp", "Slack"]
    url_param_allowlist: list[str] = []
    idle_threshold_seconds: int = Field(180, ge=30, le=3600)
    upload_interval_seconds: int = Field(300, ge=30, le=86400)
    # Pauses end on their own after this many minutes; None means no limit.
    max_pause_minutes: int | None = Field(None, ge=1, le=1440)


EnrollResponse.model_rebuild()
