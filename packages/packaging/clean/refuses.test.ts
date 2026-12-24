// Runs in the container of `Dockerfile`, without a network: ./run.sh
// Installs that leave out the worker, and whether what the error says mends them.
import assert from "node:assert/strict";
import { after, before, test } from "node:test";
import { type Manager, MANAGERS, newProject } from "./managers.ts";
import { openRegistry, type Registry } from "./registry.ts";
import { TRY } from "./try.ts";

let registry: Registry;
before(async () => void (registry = await openRegistry()));
after(() => registry.close());

function manager(name: string): Manager {
  return MANAGERS.find((one) => one.name === name)!;
}

const without: readonly [string, string[], string[]][] = [
  ["npm", ["npm", "install", "--omit=optional", "isotape"], ["npm", "install", "--include=optional"]],
  ["pnpm", ["pnpm", "add", "--no-optional", "isotape"], ["pnpm", "install"]],
  ["yarn 1", ["yarn", "add", "--ignore-optional", "isotape"], ["yarn", "install", "--force"]],
];
for (const [name, install, mend] of without) {
  test(`${name}, optional packages left out: the error says so, and what it says helps`, async () => {
    const project = newProject(manager(name), registry.url);
    await project.does(...install);
    project.write("try.js", TRY);
    const said = await project.does("node", "try.js");
    assert.match(said, /^ISOTAPE_BROKEN_INSTALL: isotape \S+ needs the package @isotape\/linux-x64-gnu \S+, and it is not/);
    assert.ok(said.includes(mend.join(" ")), said);
    await project.does(...mend);
    assert.equal(await project.does("node", "try.js", "run"), "no error\n");
  });
}

test("npm, node_modules of a Mac: the error names the missing package, and what it says helps", async () => {
  const project = newProject(manager("npm"), registry.url);
  await project.does("npm", "install", "--os=darwin", "--cpu=arm64", "isotape");
  project.write("try.js", TRY);
  assert.match(await project.does("node", "try.js"), /^ISOTAPE_BROKEN_INSTALL: .*@isotape\/linux-x64-gnu/);
  await project.does("npm", "install", "--include=optional");
  assert.equal(await project.does("node", "try.js", "run"), "no error\n");
});

test("yarn 4, set to install for a Mac only: the error says so, and what it says helps", async () => {
  const yarn = manager("yarn 4, node_modules");
  const project = newProject(yarn, registry.url);
  const settings = yarn.files!(registry.url)[".yarnrc.yml"]!;
  project.write(".yarnrc.yml", `${settings}\nsupportedArchitectures: { os: [darwin], cpu: [arm64] }\n`);
  await project.does(...yarn.add);
  project.write("try.js", TRY);
  const said = await project.does("node", "try.js");
  assert.match(said, /^ISOTAPE_BROKEN_INSTALL: .*With yarn 4: yarn install\. If supportedArchitectures is set/);
  project.write(".yarnrc.yml", settings);
  await project.does("yarn", "install");
  assert.equal(await project.does("node", "try.js", "run"), "no error\n");
});
