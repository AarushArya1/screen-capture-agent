"""HTTP API.

    POST /v1/enroll    enrollment code -> device token + policy
    POST /v1/batches   upload a batch of events (Bearer device token)
    GET  /v1/policy    current tenant policy (Bearer device token, ETag)
    GET  /healthz

Error bodies never echo submitted values, and logs hold counts and IDs only
(§8.3).
"""

from __future__ import annotations

import logging
import zlib

import sqlalchemy as sa
from fastapi import FastAPI, Request
from fastapi.exceptions import RequestValidationError
from fastapi.responses import JSONResponse, Response
from pydantic import ValidationError
from sqlalchemy.exc import IntegrityError
from starlette.concurrency import run_in_threadpool

from . import db, service
from .config import Settings
from .redact import PresidioScrubber, Scrubber
from .schemas import Batch, BatchResult, EnrollRequest, EnrollResponse, Policy
from .service import DeviceContext, ServiceError

log = logging.getLogger("orcapo_ingest")


def _errors(e: ValidationError | RequestValidationError) -> list[dict]:
    """Validation errors without the submitted values."""
    if isinstance(e, ValidationError):
        raw = e.errors(include_input=False, include_url=False, include_context=False)
    else:
        raw = e.errors()
    return [{"loc": list(err.get("loc", ())), "msg": err.get("msg"), "type": err.get("type")} for err in raw]


def create_app(
    settings: Settings | None = None,
    engine: sa.Engine | None = None,
    scrubber: Scrubber | None = None,
) -> FastAPI:
    settings = settings or Settings.from_env()
    engine = engine or db.make_engine(settings.database_url)
    db.create_schema(engine)
    scrubber = scrubber or PresidioScrubber(
        settings.presidio_entities, settings.presidio_min_score, settings.presidio_model
    )

    app = FastAPI(title="Orcapo Ingest API", version="0.1.0", docs_url=None, redoc_url=None)
    app.state.engine = engine
    app.state.settings = settings

    @app.exception_handler(ServiceError)
    async def _service_error(_: Request, e: ServiceError) -> JSONResponse:
        return JSONResponse({"error": e.message}, status_code=e.status)

    @app.exception_handler(RequestValidationError)
    async def _validation_error(_: Request, e: RequestValidationError) -> JSONResponse:
        return JSONResponse({"error": "invalid request", "details": _errors(e)}, status_code=422)

    def device_from(request: Request) -> DeviceContext:
        header = request.headers.get("authorization", "")
        scheme, _, token = header.partition(" ")
        if scheme.lower() != "bearer" or not token:
            raise ServiceError(401, "missing bearer token")
        with engine.connect() as conn:
            return service.authenticate(conn, token.strip())

    async def read_body(request: Request) -> bytes:
        """Read the body with size limits; decompress gzip safely."""
        body = bytearray()
        async for chunk in request.stream():
            body += chunk
            if len(body) > settings.max_body_bytes:
                raise ServiceError(413, "request body too large")
        encoding = request.headers.get("content-encoding", "identity").lower()
        if encoding == "identity":
            return bytes(body)
        if encoding != "gzip":
            raise ServiceError(415, "content-encoding must be gzip or identity")
        d = zlib.decompressobj(16 + zlib.MAX_WBITS)
        try:
            out = d.decompress(bytes(body), settings.max_decompressed_bytes + 1)
        except zlib.error as e:
            raise ServiceError(400, "body is not valid gzip") from e
        if len(out) > settings.max_decompressed_bytes or d.unconsumed_tail:
            raise ServiceError(413, "decompressed body too large")
        return out

    @app.get("/healthz")
    def healthz() -> dict:
        with engine.connect() as conn:
            conn.execute(sa.text("SELECT 1"))
        return {"ok": True}

    @app.post("/v1/enroll", response_model=EnrollResponse)
    def enroll(req: EnrollRequest) -> EnrollResponse:
        with engine.begin() as conn:
            token, ctx = service.enroll(conn, req)
            policy = service.get_policy(conn, ctx.tenant_id)
        log.info("device enrolled tenant=%s device=%s", ctx.tenant_id, ctx.device_id)
        return EnrollResponse(
            tenant_id=ctx.tenant_id,
            user_id=ctx.user_id,
            device_id=ctx.device_id,
            device_token=token,
            policy=policy,
        )

    @app.post("/v1/batches", response_model=BatchResult)
    async def upload(request: Request) -> BatchResult:
        ctx = await run_in_threadpool(device_from, request)
        raw = await read_body(request)
        try:
            batch = Batch.model_validate_json(raw)
        except ValidationError as e:
            log.info("batch rejected tenant=%s device=%s errors=%d", ctx.tenant_id, ctx.device_id, e.error_count())
            return JSONResponse({"error": "invalid batch", "details": _errors(e)}, status_code=422)
        return await run_in_threadpool(_store, ctx, batch)

    def _store(ctx: DeviceContext, batch: Batch) -> BatchResult | JSONResponse:
        duplicate = BatchResult(
            status="duplicate", batch_id=batch.batch_id, stored=0, dropped=0, redactions={}
        )
        with engine.connect() as conn:
            if service.is_duplicate(conn, ctx, str(batch.batch_id)):
                return duplicate
        try:
            with engine.begin() as conn:
                result = service.store_batch(
                    conn, ctx, batch, scrubber, settings.max_events_per_batch
                )
        except IntegrityError:
            # Lost a race with a concurrent upload of the same batch.
            return duplicate
        log.info(
            "batch stored tenant=%s device=%s events=%d dropped=%d redactions=%s",
            ctx.tenant_id, ctx.device_id, result.stored, result.dropped, result.redactions,
        )
        return result

    @app.get("/v1/policy", response_model=Policy)
    def policy(request: Request) -> Response:
        ctx = device_from(request)
        with engine.connect() as conn:
            p = service.get_policy(conn, ctx.tenant_id)
        etag = f'"{p.policy_version}"'
        if request.headers.get("if-none-match") == etag:
            return Response(status_code=304, headers={"ETag": etag})
        return JSONResponse(p.model_dump(), headers={"ETag": etag})

    return app
