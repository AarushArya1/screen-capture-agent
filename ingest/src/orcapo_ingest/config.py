"""Settings, read from environment variables."""

from __future__ import annotations

import os
from dataclasses import dataclass

# Presidio entities checked by the second-pass redactor. PERSON matters most:
# messaging titles leak contact names (§2).
DEFAULT_ENTITIES = (
    "EMAIL_ADDRESS",
    "PHONE_NUMBER",
    "PERSON",
    "CREDIT_CARD",
    "IBAN_CODE",
    "US_SSN",
    "IP_ADDRESS",
)


@dataclass(frozen=True)
class Settings:
    # postgresql+pg8000://user:pass@host/db in production.
    database_url: str = "sqlite:///./ingest.sqlite3"
    presidio_entities: tuple[str, ...] = DEFAULT_ENTITIES
    # Presidio scores phone numbers without context words at 0.4.
    presidio_min_score: float = 0.4
    presidio_model: str = "en_core_web_sm"
    # Request limits.
    max_body_bytes: int = 2 * 1024 * 1024
    max_decompressed_bytes: int = 16 * 1024 * 1024
    max_events_per_batch: int = 5000
    enrollment_code_ttl_days: int = 14

    @classmethod
    def from_env(cls) -> Settings:
        env = os.environ.get
        entities = env("ORCAPO_PRESIDIO_ENTITIES")
        return cls(
            database_url=env("ORCAPO_DATABASE_URL", cls.database_url),
            presidio_entities=(
                tuple(e.strip() for e in entities.split(",") if e.strip())
                if entities
                else DEFAULT_ENTITIES
            ),
            presidio_min_score=float(env("ORCAPO_PRESIDIO_MIN_SCORE", cls.presidio_min_score)),
            presidio_model=env("ORCAPO_PRESIDIO_MODEL", cls.presidio_model),
        )
