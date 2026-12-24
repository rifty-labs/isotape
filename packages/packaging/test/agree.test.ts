// Facts that are written down in more than one place.
import assert from "node:assert/strict";
import { globSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { releaseVersion, REPOSITORY } from "../src/version.ts";

const read = (file: string): string => readFileSync(join(REPOSITORY, file), "utf8");
const workflows = globSync(".github/workflows/*.yml", { cwd: REPOSITORY });

test("the version of a release comes from [workspace.package]", () => {
  assert.equal(releaseVersion('[workspace]\nversion = "9"\n[workspace.package]\nedition = "2024"\nversion = "1.2.3"\n[x]\n'), "1.2.3");
  assert.throws(() => releaseVersion('[package]\nversion = "1.2.3"\n'), /no version/);
  assert.match(releaseVersion(), /^\d+\.\d+\.\d+/);
});

test("the packages are built with the prebuilt V8 that the tests run with", () => {
  const hashes = (name: string, text: string) => [...text.matchAll(new RegExp(`\\b${name}: ([0-9a-f]{64})\\b`, "g"))].map(([, hash]) => hash);
  const shipped = hashes("v8", read(".github/workflows/packaging.yml"));
  assert.equal(shipped.length, 2);
  const tested = new Set(workflows.flatMap((file) => hashes("RUSTY_V8_ARCHIVE_SHA256", read(file))));
  assert.deepEqual([...tested].sort(), shipped.sort());
});

test("the oldest Node is the one CI runs and the documents name", () => {
  const oldest = /"node": "\^([\d.]+) /.exec(read("packages/isotape/package.json"))?.[1];
  assert.ok(oldest !== undefined);
  for (const file of workflows) {
    for (const [, version] of read(file).matchAll(/node-version: (\S+)/g)) assert.equal(version, oldest, file);
  }
  for (const file of ["README.md", "docs/api.md", "packages/packaging/clean/run.sh"]) assert.ok(read(file).includes(oldest), file);
});
