// The registry is not ours, so a small program stands in for `docker` here. The real one is asked in packaging.yml and ci.yml.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { REPOSITORY } from "../src/version.ts";

/** What the script does when each image comes only at the `comesAt`th try. */
function fetched(images: string[], comesAt: number) {
  const folder = mkdtempSync(join(tmpdir(), "isotape-"));
  try {
    const docker = join(folder, "docker");
    // Each image has a file with a line for each time it was asked for.
    writeFileSync(docker, `#!/bin/sh\n[ "$1 $2" = "pull --quiet" ] || exit 9\necho >> "${folder}/$3"\n[ "$(wc -l < "${folder}/$3")" -ge ${comesAt} ]\n`);
    chmodSync(docker, 0o755);
    const env = { ...process.env, PATH: `${folder}:${process.env["PATH"]}`, PAUSES: "0 0 0" };
    const { status, stderr } = spawnSync(join(REPOSITORY, "packages/packaging/fetch-images.sh"), images, { env, encoding: "utf8" });
    return { status, stderr, tries: images.map((image) => readFileSync(join(folder, image), "utf8").length) };
  } finally {
    rmSync(folder, { recursive: true });
  }
}

test("an image that comes at once is asked for once", () => {
  assert.deepEqual(fetched(["a", "b"], 1), { status: 0, stderr: "", tries: [1, 1] });
});

test("an image that the registry does not deliver at first is asked for again", () => {
  const { status, tries } = fetched(["a", "b"], 4);
  assert.deepEqual({ status, tries }, { status: 0, tries: [4, 4] });
});

test("an image that never comes is an error that names it", () => {
  const { status, stderr, tries } = fetched(["a"], 5);
  assert.deepEqual({ status, tries }, { status: 1, tries: [4] });
  assert.match(stderr, /The registry did not deliver a\. No test has run with it\.\n$/);
});
