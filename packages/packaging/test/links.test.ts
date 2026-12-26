import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { DOCUMENTS as PACKED, withLinksOutside } from "../src/links.ts";
import { REPOSITORY } from "../src/version.ts";

const COMMIT = "c7c9af8600000000000000000000000000000000";
const GITHUB = `https://github.com/rifty-labs/isotape/blob/${COMMIT}`;
const NEWEST = "https://github.com/rifty-labs/isotape/blob/main";

test("a link to a file that is not in the package leads to GitHub as of the commit, and every other one stays", () => {
  const change = (text: string, document = "README.md") => withLinksOutside(text, document, PACKED, COMMIT);
  assert.equal(change("[a](GOAL.md) [b](docs/v8-bump.md#steps)"), `[a](${GITHUB}/GOAL.md) [b](${GITHUB}/docs/v8-bump.md#steps)`);
  assert.equal(change("[a](v8-bump.md) [b](../GOAL.md)", "docs/api.md"), `[a](${GITHUB}/docs/v8-bump.md) [b](${GITHUB}/GOAL.md)`);
  for (const link of ["[a](memory.md#limits)", "[a](#more)", "[a](https://v8.dev/x.md)", "[Symbol.asyncDispose]()", "[a](../README.md#more)"]) {
    assert.equal(change(link, "docs/api.md"), link);
  }
  // More ways to write one.
  assert.equal(change('[a](GOAL.md "Goal") [b](GOAL.md#v8 \'Goal\')'), `[a](${GITHUB}/GOAL.md "Goal") [b](${GITHUB}/GOAL.md#v8 'Goal')`);
  assert.equal(change("[a](/docs/api.md)", "docs/api.md"), `[a](${GITHUB}/docs/api.md)`);
  assert.equal(change("[a][b]\n\n[b]: ../GOAL.md#v8\n[c]: api.md\n", "docs/memory.md"), `[a][b]\n\n[b]: ${GITHUB}/GOAL.md#v8\n[c]: api.md\n`);
  assert.throws(() => change("[b]: docs/gone.md"), /no such file/);
  assert.throws(() => change("[a](docs/gone.md)"), /README\.md has a link to docs\/gone\.md, and there is no such file/);
});

test("the README, which npmjs.com shows too, leads to the documents of its own version", () => {
  const change = (text: string) => withLinksOutside(text, "README.md", PACKED, COMMIT);
  assert.equal(change("[a](docs/api.md#limits) [b](docs/memory.md)"), `[a](${GITHUB}/docs/api.md#limits) [b](${GITHUB}/docs/memory.md)`);
  assert.equal(change("[a](#more)"), "[a](#more)");
  const once = change(readFileSync(join(REPOSITORY, "README.md"), "utf8"));
  assert.equal(change(once), once);
});

test("the README of the package says how to report a hole, and an old one leads to what holds today", () => {
  const text = withLinksOutside(readFileSync(join(REPOSITORY, "README.md"), "utf8"), "README.md", PACKED, COMMIT);
  assert.ok(text.includes(`](${NEWEST}/SECURITY.md)`));
});
