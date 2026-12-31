#!/usr/bin/env node
// License gate for Node packages (CAPTURE_AGENT_CONTEXT.md §4): every package
// installed under <dir>/node_modules must carry an allowed license. A
// disallowed or missing license fails with exit code 1.
//
// Usage: node tools/check_node_licenses.mjs <package dir>
//
// The extension ships no npm packages (only its own compiled code), but §4
// asks for the Node tooling to be checked too. Reads each package.json's
// SPDX `license` (or the old `licenses` array); `A OR B` passes if either
// side is allowed, `A AND B` only if both are.

import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

// §4 allow-list.
const ALLOWED = new Set([
  "MIT",
  "Apache-2.0",
  "BSD-2-Clause",
  "BSD-3-Clause",
  "ISC",
  "Zlib",
  "Unicode-DFS-2016",
]);

/** Evaluate a simple SPDX expression against the allow-list. */
export function allowed(expr) {
  const tokens = expr.replace(/[()]/g, " $& ").trim().split(/\s+/);
  let i = 0;
  const primary = () => {
    const t = tokens[i++];
    if (t === "(") {
      const v = or();
      i++; // ")"
      return v;
    }
    return ALLOWED.has(t);
  };
  const and = () => {
    let v = primary();
    while (tokens[i] === "AND") {
      i++;
      v = primary() && v;
    }
    return v;
  };
  const or = () => {
    let v = and();
    while (tokens[i] === "OR") {
      i++;
      v = and() || v;
    }
    return v;
  };
  const result = or();
  return i === tokens.length && result;
}

function licenseOf(pkg) {
  if (typeof pkg.license === "string") return pkg.license;
  if (pkg.license && typeof pkg.license.type === "string") return pkg.license.type;
  if (Array.isArray(pkg.licenses) && pkg.licenses.length) {
    return pkg.licenses.map((l) => (typeof l === "string" ? l : l.type)).join(" OR ");
  }
  return null;
}

function* packages(nodeModules) {
  if (!existsSync(nodeModules)) return;
  for (const entry of readdirSync(nodeModules, { withFileTypes: true })) {
    if (!entry.isDirectory() || entry.name.startsWith(".")) continue;
    const dir = join(nodeModules, entry.name);
    if (entry.name.startsWith("@")) {
      for (const scoped of readdirSync(dir, { withFileTypes: true })) {
        if (scoped.isDirectory()) yield* pkgAt(join(dir, scoped.name));
      }
    } else {
      yield* pkgAt(dir);
    }
  }
}

function* pkgAt(dir) {
  const manifest = join(dir, "package.json");
  if (existsSync(manifest)) yield JSON.parse(readFileSync(manifest, "utf8"));
  yield* packages(join(dir, "node_modules"));
}

function main() {
  const root = process.argv[2];
  if (!root) {
    console.error("usage: check_node_licenses.mjs <package dir>");
    process.exit(2);
  }
  const nodeModules = join(root, "node_modules");
  if (!existsSync(nodeModules)) {
    console.error(`${nodeModules} not found; run npm ci first`);
    process.exit(2);
  }
  let checked = 0;
  const bad = [];
  for (const pkg of packages(nodeModules)) {
    checked++;
    const lic = licenseOf(pkg);
    if (!lic || !allowed(lic)) bad.push(`${pkg.name}@${pkg.version}: ${lic ?? "no license"}`);
  }
  for (const b of bad) console.log(`NOT ALLOWED  ${b}`);
  console.log(`License gate (§4): ${checked} npm packages checked, ${bad.length} not allowed`);
  process.exit(bad.length ? 1 : 0);
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) main();
