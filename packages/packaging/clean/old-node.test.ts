// Runs in the container of `Dockerfile`, without a network, with programs of older Nodes in /old-nodes: ./run.sh
import assert from "node:assert/strict";
import { readdirSync } from "node:fs";
import { after, before, test } from "node:test";
import { MANAGERS, newProject } from "./managers.ts";
import { openRegistry, type Registry } from "./registry.ts";
import { TRY } from "./try.ts";

let registry: Registry;
before(async () => void (registry = await openRegistry()));
after(() => registry.close());

const versions = readdirSync("/old-nodes");
assert.ok(versions.length > 0);

// The package has to load there, or the user sees an error of Node about its text.
for (const version of versions) {
  test(`Node ${version}: the error names it and the ones that work`, async () => {
    const project = newProject(MANAGERS[0]!, registry.url);
    await project.does(...MANAGERS[0]!.add);
    project.write("try.mjs", TRY);
    const said = await project.does(`/old-nodes/${version}`, "try.mjs");
    assert.ok(said.startsWith(`ISOTAPE_UNSUPPORTED_NODE: This is Node ${version}. isotape needs Node 24 from `), said);
  });
}
