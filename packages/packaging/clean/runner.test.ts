// The same without a container, for the systems that have none: on a runner of CI.
//
//   PACKED=<folder with the tarballs> EXPECT=<runs|refuses> node --test clean/runner.test.ts
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { after, before, test } from "node:test";
import { MANAGERS, newProject } from "./managers.ts";
import { firstExample, openRegistry, type Registry } from "./registry.ts";
import { TRY } from "./try.ts";

let registry: Registry;
before(async () => void (registry = await openRegistry()));
after(() => registry.close());

const system = `${process.platform}-${process.arch}`;
const expected = process.env["EXPECT"];

test(`npm on ${system}: ${expected}`, async () => {
  const project = newProject(MANAGERS[0]!, registry.url);
  await project.does(...MANAGERS[0]!.add);
  if (expected === "runs") {
    project.write("first-program.mjs", firstExample());
    project.write("hostile.mjs", readFileSync(new URL("hostile.js", import.meta.url), "utf8"));
    assert.equal(await project.does("node", "first-program.mjs"), "Hello, Ada!\n");
    assert.equal(await project.does("node", "hostile.mjs"), "hostile programs: held\n");
  } else {
    assert.equal(expected, "refuses");
    project.write("try.mjs", TRY);
    const said = await project.does("node", "try.mjs");
    const why =
      system === "darwin-x64"
        ? "This Node is the build for Intel, and this Mac has Apple silicon. Install Node for arm64"
        : `There is no isotape worker for ${system}. Supported: `;
    assert.ok(said.startsWith(`ISOTAPE_UNSUPPORTED_PLATFORM: ${why}`), said);
  }
});
