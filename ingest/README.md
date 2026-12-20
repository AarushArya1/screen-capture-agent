# Orcapo ingest API

Receives redacted events from capture agents (CAPTURE_AGENT_CONTEXT.md §5, component 10): device enrollment, batch upload with a Presidio second-pass redaction, per-tenant storage, and tenant policy. Python 3.12, FastAPI, SQLAlchemy; Postgres in production, SQLite for local work and tests.

## Run locally

```sh
cd ingest
uv sync
export ORCAPO_DATABASE_URL=sqlite:///./ingest.sqlite3      # or postgresql+pg8000://user:pass@host/db
uv run orcapo-ingest-admin create-tenant acme "Acme Inc"
uv run orcapo-ingest-admin issue-code acme                  # prints a single-use enrollment code
uv run uvicorn --factory orcapo_ingest.app:create_app --port 8000
```

Run behind a TLS-terminating proxy; the API itself speaks plain HTTP.

## Endpoints

| Method | Path | Auth | Purpose |
| --- | --- | --- | --- |
| POST | `/v1/enroll` | enrollment code | Register a device; returns tenant, pseudonymous user, device token, policy |
| POST | `/v1/batches` | device token | Upload a batch (§6.4), optionally gzip. Idempotent on `(device_id, batch_id)` |
| GET | `/v1/policy` | device token | Current tenant policy (§7); `ETag` = policy version |
| GET | `/healthz` | none | Database check |

A batch is rejected whole (4xx) if it fails validation, does not match the device token, or contains an event with `redacted: false`. The agent should treat 4xx as permanent and retry only network errors and 5xx.

## Admin CLI

```
orcapo-ingest-admin create-tenant <tenant_id> <name>
orcapo-ingest-admin issue-code <tenant_id> [--user <pseudonymous id>]
orcapo-ingest-admin set-policy <tenant_id> policy.json
orcapo-ingest-admin revoke-device <device_id>
orcapo-ingest-admin export-aw <tenant_id> [--user U] [--since ISO] [--until ISO] -o out.json
```

`export-aw` writes ActivityWatch's export format, which the reconstruction pipeline reads.

## Settings

| Variable | Default |
| --- | --- |
| `ORCAPO_DATABASE_URL` | `sqlite:///./ingest.sqlite3` |
| `ORCAPO_PRESIDIO_ENTITIES` | `EMAIL_ADDRESS,PHONE_NUMBER,PERSON,CREDIT_CARD,IBAN_CODE,US_SSN,IP_ADDRESS` |
| `ORCAPO_PRESIDIO_MIN_SCORE` | `0.4` |
| `ORCAPO_PRESIDIO_MODEL` | `en_core_web_sm` |

## Tests

```sh
uv run pytest                                                   # SQLite
ORCAPO_TEST_DATABASE_URL=postgresql+pg8000://... uv run pytest  # Postgres
uv run python ../tools/check_python_licenses.py orcapo-ingest --allow-file license-exceptions.json
```

Never import PM4Py (AGPL-3.0) into this service.
