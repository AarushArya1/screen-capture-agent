"""License gate for Python services (CAPTURE_AGENT_CONTEXT.md §4).

Walks the *runtime* dependency tree of a root package (dev tools excluded) in
the current environment and fails if any package's license is not allowed.

    python tools/check_python_licenses.py orcapo-ingest [--allow-file FILE]

A license is read from, in order: the `License-Expression` metadata field
(PEP 639), the `License` field, then `License ::` trove classifiers.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from importlib import metadata

from packaging.markers import default_environment
from packaging.requirements import Requirement
from packaging.utils import canonicalize_name

# §4 allow-list, as SPDX ids plus the spellings packages commonly use.
ALLOWED = {
    "MIT", "MIT License",
    "Apache-2.0", "Apache Software License", "Apache License 2.0", "Apache 2.0",
    "Apache License, Version 2.0",
    "BSD-2-Clause", "BSD-3-Clause", "BSD License", "BSD", "3-Clause BSD License",
    "BSD 3-Clause License",
    "ISC", "ISC License (ISCL)", "ISC License",
    "Zlib",
    "Unicode-DFS-2016", "Unicode-3.0",
    # Approved by Aarush 2026-12-19 for Python services (DECISIONS.md): as
    # permissive as MIT or more.
    "PSF-2.0", "CNRI-Python", "MIT-0", "0BSD", "CC0-1.0",
}

CLASSIFIER_MAP = {
    "License :: OSI Approved :: MIT License": "MIT",
    "License :: OSI Approved :: Apache Software License": "Apache-2.0",
    "License :: OSI Approved :: BSD License": "BSD",
    "License :: OSI Approved :: ISC License (ISCL)": "ISC",
    "License :: OSI Approved :: zlib/libpng License": "Zlib",
    "License :: OSI Approved :: Mozilla Public License 2.0 (MPL 2.0)": "MPL-2.0",
    "License :: OSI Approved :: Python Software Foundation License": "PSF-2.0",
    "License :: OSI Approved :: The Unlicense (Unlicense)": "Unlicense",
    "License :: OSI Approved :: MIT No Attribution License (MIT-0)": "MIT-0",
}


def license_of(dist: metadata.Distribution) -> str:
    md = dist.metadata
    expr = md.get("License-Expression")
    if expr:
        return expr.strip()
    lic = (md.get("License") or "").strip()
    # Some packages paste the whole license text into `License`.
    if lic and "\n" not in lic and len(lic) < 80 and lic.upper() != "UNKNOWN":
        return lic
    found = sorted({CLASSIFIER_MAP.get(c, c.split("::")[-1].strip())
                    for c in md.get_all("Classifier") or [] if c.startswith("License ::")})
    return " AND ".join(found) if found else "UNKNOWN"


def is_allowed(expr: str, allowed: set[str]) -> bool:
    """Every AND-term must be allowed; an OR-group needs one allowed option."""
    if expr in allowed:
        return True
    for term in re.split(r"\s+AND\s+", expr.strip("() ")):
        options = re.split(r"\s+OR\s+", term.strip("() "))
        if not any(o.strip("() ") in allowed for o in options):
            return False
    return True


def runtime_closure(root: str) -> dict[str, metadata.Distribution]:
    env = default_environment()
    seen: dict[str, metadata.Distribution] = {}
    stack = [(root, frozenset())]
    while stack:
        name, extras = stack.pop()
        key = canonicalize_name(name)
        if key in seen:
            continue
        try:
            dist = metadata.distribution(name)
        except metadata.PackageNotFoundError:
            sys.exit(f"error: {name} is required but not installed")
        seen[key] = dist
        for spec in dist.requires or []:
            req = Requirement(spec)
            if req.marker and not any(
                req.marker.evaluate({**env, "extra": e}) for e in (extras or {""})
            ):
                continue
            stack.append((req.name, frozenset(req.extras)))
    return seen


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("root")
    ap.add_argument("--allow-file", help="JSON: {\"exceptions\": {\"name==version\": \"license\"}}")
    ap.add_argument("--list", action="store_true", help="print every package")
    args = ap.parse_args()

    exceptions: dict[str, str] = {}
    if args.allow_file:
        with open(args.allow_file) as f:
            exceptions = json.load(f).get("exceptions", {})

    closure = runtime_closure(args.root)
    root_key = canonicalize_name(args.root)
    bad = []
    for key, dist in sorted(closure.items()):
        if key == root_key:
            continue
        lic = license_of(dist)
        pinned = f"{key}=={dist.version}"
        ok = is_allowed(lic, ALLOWED) or exceptions.get(pinned) == lic
        if args.list or not ok:
            print(f"{'ok ' if ok else 'BAD'} {pinned:<36} {lic}")
        if not ok:
            bad.append(pinned)
    print(f"{len(closure) - 1} runtime packages checked, {len(bad)} not allowed")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
