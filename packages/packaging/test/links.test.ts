import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { withLinksOutside } from "../src/links.ts";
import { REPOSITORY } from "../src/version.ts";

const PACKED = ["README.md", "LICENSE", "docs/api.md"];
const GITHUB = "https://github.com/rifty-labs/isotape/blob/main";

test("a link to a file that is not in the package leads to GitHub, and every other one stays", () => {
  const change = (text: string, document = "README.md") => withLinksOutside(text, document, PACKED);
  assert.equal(change("[a](GOAL.md) [b](docs/v8-bump.md#steps)"), `[a](${GITHUB}/GOAL.md) [b](${GITHUB}/docs/v8-bump.md#steps)`);
  assert.equal(change("[a](v8-bump.md) [b](../SECURITY.md)", "docs/api.md"), `[a](${GITHUB}/docs/v8-bump.md) [b](${GITHUB}/SECURITY.md)`);
  for (const link of ["[a](docs/api.md#limits)", "[a](#more)", "[a](https://v8.dev/x.md)", "[Symbol.asyncDispose]()"]) assert.equal(change(link), link);
  assert.equal(change("[a](../README.md#more)", "docs/api.md"), "[a](../README.md#more)");
  // Every other way to write one.
  assert.equal(change('[a](GOAL.md "Goal") [b](GOAL.md#v8 \'Goal\')'), `[a](${GITHUB}/GOAL.md "Goal") [b](${GITHUB}/GOAL.md#v8 'Goal')`);
  assert.equal(change("[a](/docs/api.md)", "docs/api.md"), `[a](${GITHUB}/docs/api.md)`);
  assert.equal(change("[a][b]\n\n[b]: GOAL.md#v8\n[c]: docs/api.md\n"), `[a][b]\n\n[b]: ${GITHUB}/GOAL.md#v8\n[c]: docs/api.md\n`);
  assert.throws(() => change("[b]: docs/gone.md"), /no such file/);
  assert.throws(() => change("[a](docs/gone.md)"), /README\.md has a link to docs\/gone\.md, and there is no such file/);
});

test("the README of the package says how to report a hole", () => {
  const text = withLinksOutside(readFileSync(join(REPOSITORY, "README.md"), "utf8"), "README.md", PACKED);
  assert.ok(text.includes(`](${GITHUB}/SECURITY.md)`));
});
