"""Admin CLI. Uses ORCAPO_DATABASE_URL.

    orcapo-ingest-admin create-tenant acme "Acme Inc"
    orcapo-ingest-admin issue-code acme [--user u-19c2]
    orcapo-ingest-admin set-policy acme policy.json
    orcapo-ingest-admin revoke-device <device_id>
    orcapo-ingest-admin export-aw acme [--user U] [--since ISO] [--until ISO] -o out.json
"""

from __future__ import annotations

import argparse
import json
import sys
from datetime import datetime

from . import db, service
from .config import Settings
from .export import export_aw


def _dt(s: str) -> datetime:
    return datetime.fromisoformat(s.replace("Z", "+00:00"))


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(prog="orcapo-ingest-admin")
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("create-tenant")
    p.add_argument("tenant_id")
    p.add_argument("name")
    p = sub.add_parser("issue-code")
    p.add_argument("tenant_id")
    p.add_argument("--user", help="pseudonymous user id; generated if omitted")
    p = sub.add_parser("set-policy")
    p.add_argument("tenant_id")
    p.add_argument("policy_file")
    p = sub.add_parser("revoke-device")
    p.add_argument("device_id")
    p = sub.add_parser("export-aw")
    p.add_argument("tenant_id")
    p.add_argument("--user")
    p.add_argument("--since", type=_dt)
    p.add_argument("--until", type=_dt)
    p.add_argument("-o", "--out", required=True)
    args = ap.parse_args(argv)

    settings = Settings.from_env()
    engine = db.make_engine(settings.database_url)
    db.create_schema(engine)
    try:
        with engine.begin() as conn:
            if args.cmd == "create-tenant":
                service.create_tenant(conn, args.tenant_id, args.name)
                print(f"created tenant {args.tenant_id}")
            elif args.cmd == "issue-code":
                code, user = service.issue_enrollment_code(
                    conn, args.tenant_id, args.user, settings.enrollment_code_ttl_days
                )
                print(json.dumps({"enrollment_code": code, "user_id": user}))
            elif args.cmd == "set-policy":
                with open(args.policy_file) as f:
                    policy = service.set_policy(conn, args.tenant_id, json.load(f))
                print(f"policy_version {policy.policy_version}")
            elif args.cmd == "revoke-device":
                service.revoke_device(conn, args.device_id)
                print(f"revoked {args.device_id}")
            elif args.cmd == "export-aw":
                data = export_aw(conn, args.tenant_id, args.user, args.since, args.until)
                with open(args.out, "w") as f:
                    json.dump(data, f)
                n = sum(len(b["events"]) for b in data["buckets"].values())
                print(f"exported {n} events in {len(data['buckets'])} buckets")
    except service.ServiceError as e:
        print(f"error: {e.message}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
