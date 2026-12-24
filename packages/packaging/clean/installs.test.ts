// Runs in the container of `Dockerfile`, without a network: ./run.sh
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { globSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { MANAGERS, newProject } from "./managers.ts";
import { firstExample, openRegistry, type Registry } from "./registry.ts";

const HOSTILE = readFileSync(new URL("hostile.js", import.meta.url), "utf8");

let registry: Registry;
before(async () => void (registry = await openRegistry()));
after(() => registry.close());

test("this machine has no compiler, no Rust, no Python, no workspace and no network", () => {
  for (const tool of ["cc", "gcc", "clang", "c++", "make", "cmake", "python3", "cargo", "rustc", "rustup"]) {
    assert.equal(spawnSync(tool, ["--version"]).error?.message, `spawnSync ${tool} ENOENT`);
  }
  assert.equal(globSync("/**/isotape-worker", { exclude: ["/proc", "/sys"] }).length, 0);
  assert.deepEqual(readFileSync("/proc/net/dev", "utf8").match(/^\s*\w+(?=:)/gm)?.map((name) => name.trim()), ["lo"]);
});

// The other systems differ in the C library and not in the package managers.
const only = process.env["ONLY"];
const managers = MANAGERS.filter(({ name }) => only === undefined || name === only);
if (managers.length === 0) throw new Error(`There is no package manager ${only}.`);
for (const manager of managers) {
  test(`${manager.name}: installs, runs the first example, holds hostile programs`, async () => {
    const project = newProject(manager, registry.url);
    await project.does(...manager.add);
    project.write("first-program.mjs", firstExample());
    project.write("hostile.mjs", HOSTILE);
    const node = manager.node ?? ["node"];
    assert.equal(await project.does(...node, "first-program.mjs"), "Hello, Ada!\n");
    assert.equal(await project.does(...node, "hostile.mjs"), "hostile programs: held\n");
    const workers = globSync("**/isotape-worker", { cwd: project.folder }).concat(
      // Folders whose names begin with a dot have to be named.
      globSync("{node_modules/.pnpm,.yarn}/**/isotape-worker", { cwd: project.folder }),
    );
    assert.ok(workers.length > 0, "no worker in the project");
    for (const worker of workers) assert.equal(statSync(join(project.folder, worker)).mode & 0o111, 0o111, worker);
  });
}
