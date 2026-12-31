import assert from "node:assert/strict";
import { test } from "node:test";

// @ts-expect-error -- plain JavaScript tool without type declarations
import { allowed } from "../../tools/check_node_licenses.mjs";

test("the Node license gate follows the §4 allow-list", () => {
  for (const ok of ["MIT", "Apache-2.0", "(MIT OR Apache-2.0)", "MIT OR GPL-3.0", "MIT AND ISC"]) {
    assert.equal(allowed(ok), true, ok);
  }
  for (const no of ["GPL-3.0", "MPL-2.0", "LGPL-2.1", "MIT AND MPL-2.0", "UNLICENSED", "SEE LICENSE IN x"]) {
    assert.equal(allowed(no), false, no);
  }
});
