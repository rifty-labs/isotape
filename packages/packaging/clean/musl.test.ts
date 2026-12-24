// Runs in the container of `Dockerfile` on Alpine, without a network: ./run.sh
import assert from "node:assert/strict";
import { after, before, test } from "node:test";
import { MANAGERS, newProject } from "./managers.ts";
import { openRegistry, type Registry } from "./registry.ts";
import { TRY } from "./try.ts";

let registry: Registry;
before(async () => void (registry = await openRegistry()));
after(() => registry.close());

// Some leave the package for glibc out here and some install it. The error is the same.
for (const manager of MANAGERS) {
  test(`${manager.name} on Alpine with gcompat: the error names glibc and what to take instead`, async () => {
    const project = newProject(manager, registry.url);
    await project.does(...manager.add);
    project.write("try.js", TRY);
    const { output } = await project.run([...(manager.node ?? ["node"]), "try.js"]);
    assert.match(output, /^ISOTAPE_UNSUPPORTED_PLATFORM: The isotape worker needs glibc, and this Node is built for musl.*node:24-slim/);
  });
}
