// Runs in the container of `Dockerfile`, without a network: ./run.sh
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { globSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { MANAGERS, newProject, type Project } from "./managers.ts";
import { firstExample, openRegistry, type Registry } from "./registry.ts";

const HOSTILE = readFileSync(new URL("hostile.js", import.meta.url), "utf8");

let registry: Registry;
before(async () => void (registry = await openRegistry()));
after(() => registry.close());

function does(project: Project, command: readonly string[]): string {
  const { code, output } = project.run(command);
  assert.equal(code, 0, `${command.join(" ")}\n${output}`);
  return output;
}

test("this machine has no compiler, no Rust, no Python, no workspace and no network", () => {
  for (const tool of ["cc", "gcc", "clang", "c++", "ld", "make", "cmake", "python3", "cargo", "rustc", "rustup"]) {
    assert.equal(spawnSync(tool, ["--version"]).error?.message, `spawnSync ${tool} ENOENT`);
  }
  assert.equal(globSync("/**/isotape-worker", { exclude: ["/proc", "/sys"] }).length, 0);
  assert.deepEqual(readFileSync("/proc/net/dev", "utf8").match(/^\s*\w+(?=:)/gm)?.map((name) => name.trim()), ["lo"]);
});

// The other systems differ in the C library and not in the package managers.
const only = process.env["ONLY"];
for (const manager of MANAGERS.filter(({ name }) => only === undefined || name === only)) {
  test(`${manager.name}: installs, runs the first example, holds hostile programs`, () => {
    const project = newProject(manager, registry.url);
    does(project, manager.add);
    project.write("first-program.js", firstExample());
    project.write("hostile.js", HOSTILE);
    const node = manager.node ?? ["node"];
    assert.equal(does(project, [...node, "first-program.js"]), "Hello, Ada!\n");
    assert.equal(does(project, [...node, "hostile.js"]), "hostile programs: held\n");
    const workers = globSync("**/isotape-worker", { cwd: project.folder }).concat(
      globSync(".{pnpm,yarn}/**/isotape-worker", { cwd: project.folder }),
    );
    assert.ok(workers.length > 0, "no worker in the project");
    for (const worker of workers) assert.equal(statSync(join(project.folder, worker)).mode & 0o111, 0o111, worker);
  });
}
