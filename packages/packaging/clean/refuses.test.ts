// Runs in the container of `Dockerfile`, without a network: ./run.sh
// Installs that leave out the worker, and whether what the error says mends them.
import assert from "node:assert/strict";
import { after, before, test } from "node:test";
import { type Manager, MANAGERS, newProject, type Project } from "./managers.ts";
import { openRegistry, type Registry } from "./registry.ts";
import { TRY } from "./try.ts";

let registry: Registry;
before(async () => void (registry = await openRegistry()));
after(() => registry.close());

function manager(name: string): Manager {
  return MANAGERS.find((one) => one.name === name)!;
}

function does(project: Project, ...command: string[]): string {
  const { code, output } = project.run(command);
  assert.equal(code, 0, `${command.join(" ")}\n${output}`);
  return output;
}

const without: readonly [string, string[], string[]][] = [
  ["npm", ["npm", "install", "--omit=optional", "isotape"], ["npm", "install", "--include=optional"]],
  ["pnpm", ["pnpm", "add", "--no-optional", "isotape"], ["pnpm", "install"]],
  ["yarn 1", ["yarn", "add", "--ignore-optional", "isotape"], ["yarn", "install", "--force"]],
];
for (const [name, install, mend] of without) {
  test(`${name}, optional packages left out: the error says so, and what it says helps`, () => {
    const project = newProject(manager(name), registry.url);
    does(project, ...install);
    project.write("try.js", TRY);
    const said = does(project, "node", "try.js");
    assert.match(said, /^ISOTAPE_BROKEN_INSTALL: isotape \S+ needs the package @isotape\/linux-x64-gnu \S+, and it is not/);
    assert.match(said, /npm install --include=optional/);
    does(project, ...mend);
    assert.equal(does(project, "node", "try.js"), "no error\n");
  });
}

test("npm, node_modules of a Mac: the error names the missing package, and what it says helps", () => {
  const project = newProject(manager("npm"), registry.url);
  does(project, "npm", "install", "--os=darwin", "--cpu=arm64", "isotape");
  project.write("try.js", TRY);
  assert.match(does(project, "node", "try.js"), /^ISOTAPE_BROKEN_INSTALL: .*@isotape\/linux-x64-gnu/);
  does(project, "npm", "install", "--include=optional");
  assert.equal(does(project, "node", "try.js"), "no error\n");
});
