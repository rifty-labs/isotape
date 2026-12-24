// Facts that are written down in more than one place.
import assert from "node:assert/strict";
import { globSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { OLDEST_NODE } from "../../isotape/src/node.ts";
import { releaseVersion, REPOSITORY } from "../src/version.ts";

const read = (file: string): string => readFileSync(join(REPOSITORY, file), "utf8");
const workflows = globSync(".github/workflows/*.yml", { cwd: REPOSITORY });

test("the version of a release comes from [workspace.package]", () => {
  assert.equal(releaseVersion('[workspace]\nversion = "9"\n[workspace.package]\nedition = "2024"\nversion = "1.2.3"\n[x]\n'), "1.2.3");
  assert.throws(() => releaseVersion('[package]\nversion = "1.2.3"\n'), /no version/);
  // No preview such as 1.2.3-beta.1: npm refuses it without `--tag`, and release.yml gives none.
  assert.match(releaseVersion(), /^\d+\.\d+\.\d+$/);
});

test("each package is built with the prebuilt V8 that the tests of its system run with", () => {
  const builds = read(".github/workflows/packaging.yml").matchAll(/- system: (\S+)\n(?: {12}.*\n)*? {12}v8: ([0-9a-f]{64})\n/g);
  // The one for the whole workflow. A single step may take another V8.
  const tested = (workflow: string) => /^ {2}RUSTY_V8_ARCHIVE_SHA256: (\S+)$/m.exec(read(`.github/workflows/${workflow}`))?.[1];
  assert.deepEqual(Object.fromEntries([...builds].map(([, system, hash]) => [system, hash])), {
    "linux-x64": tested("ci.yml"),
    "darwin-arm64": tested("macos.yml"),
  });
});

test("the oldest Node is the one CI runs and the documents name", () => {
  const oldest = /"node": "\^([\d.]+) /.exec(read("packages/isotape/package.json"))?.[1];
  assert.ok(oldest !== undefined);
  assert.equal(JSON.parse(read("packages/isotape/package.json")).engines.node, `^${OLDEST_NODE[0]} || >=${OLDEST_NODE[1]}`);
  assert.ok(read("bench/src/driver.rs").includes(`const OLDEST_NODE: [&str; 2] = ["${OLDEST_NODE.join('", "')}"];`));
  // The last job of release.yml takes a newer one, for its npm.
  for (const file of workflows.filter((name) => !name.endsWith("release.yml"))) {
    for (const [, version] of read(file).matchAll(/node-version: (\S+)/g)) assert.equal(version, oldest, file);
  }
  for (const file of ["README.md", "docs/api.md", "packages/packaging/clean/run.sh"]) assert.ok(read(file).includes(oldest), file);
});

test("CI tests the old C library in the image that the packages are built in", () => {
  const job = /^  old-c-library:\n(?:(?: {3,}.*)?\n)*/m.exec(read(".github/workflows/ci.yml"))?.[0] ?? "";
  const build = read("packages/packaging/linux/build.sh");
  // Lines that set it, and not comments. Each has one, and gives it to Docker.
  const images = [...job.matchAll(/^ +IMAGE: (.+)$/gm), ...build.matchAll(/^IMAGE=(.+)$/gm)].map(([, image]) => image!);
  assert.equal(images.length, 2);
  assert.match(images[0]!, /@sha256:[0-9a-f]{64}$/);
  assert.equal(images[0], images[1]);
  for (const text of [job, build]) assert.match(text, /docker run (?:.*\\\n)+ +"\$IMAGE" /);
});
