// Runs in the container of `Dockerfile`, without a network: ./run.sh
// Installs without the worker, and whether what the error says mends them.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { cpSync, globSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { type Manager, MANAGERS, newProject, type Project } from "./managers.ts";
import { openRegistry, PACKED, type Registry } from "./registry.ts";
import { TRY } from "./try.ts";

let registry: Registry;
before(async () => void (registry = await openRegistry()));
after(() => registry.close());

function manager(name: string): Manager {
  return MANAGERS.find((one) => one.name === name)!;
}

/** The first use fails with this error, and does not after what the error says to do. */
async function refusesAndIsMended({ name, node = ["node"] }: Manager, project: Project, why: RegExp): Promise<void> {
  const install = { npm: "npm install --include=optional", pnpm: "pnpm install" }[name] ?? "yarn install";
  project.write("try.mjs", TRY);
  const said = await project.does(...node, "try.mjs");
  assert.match(said, /^ISOTAPE_BROKEN_INSTALL: isotape \S+ needs the package @isotape\/linux-x64-gnu /);
  assert.match(said, why);
  assert.ok(said.includes("delete every node_modules of the project (with Yarn Plug'n'Play: .yarn/unplugged) and install again"), said);
  assert.ok(said.includes(install), said);
  for (const made of ["node_modules", ".yarn/unplugged"]) rmSync(join(project.folder, made), { recursive: true, force: true });
  await project.does(...install.split(" "));
  assert.equal(await project.does(...node, "try.mjs", "run"), "no error\n");
}

const NOT_INSTALLED = /, and it is not installed\./;

const without: readonly [name: string, ...install: string[]][] = [
  ["npm", "npm", "install", "--omit=optional", "isotape"],
  ["npm", "npm", "install", "--os=darwin", "--cpu=arm64", "isotape"],
  ["pnpm", "pnpm", "add", "--no-optional", "isotape"],
  ["yarn 1", "yarn", "add", "--ignore-optional", "isotape"],
];
for (const [name, ...install] of without) {
  test(`${install.join(" ")}: the error says what is missing, and what it says helps`, async () => {
    const project = newProject(manager(name), registry.url);
    await project.does(...install);
    await refusesAndIsMended(manager(name), project, NOT_INSTALLED);
  });
}

test("yarn 4, set to install for a Mac only: the error names the setting", async () => {
  const yarn = manager("yarn 4, node_modules");
  const project = newProject(yarn, registry.url);
  const settings = yarn.files!(registry.url)[".yarnrc.yml"]!;
  project.write(".yarnrc.yml", `${settings}\nsupportedArchitectures: { os: [darwin], cpu: [arm64] }\n`);
  await project.does(...yarn.add);
  project.write("try.mjs", TRY);
  assert.match(await project.does("node", "try.mjs"), /a setting leaves the package out, such as .*supportedArchitectures/);
  project.write(".yarnrc.yml", settings);
  await refusesAndIsMended(yarn, project, NOT_INSTALLED);
});

// Another run of the package manager alone takes it for installed.
for (const manager of MANAGERS.filter(({ name }) => name !== "npm --ignore-scripts")) {
  test(`${manager.name}, the worker's file is gone: the error says so, and what it says helps`, async () => {
    const project = newProject(manager, registry.url);
    await project.does(...manager.add);
    const workers = globSync(["**/isotape-worker", "{node_modules/.pnpm,.yarn}/**/isotape-worker"], { cwd: project.folder });
    assert.ok(workers.length > 0, "no worker in the project");
    for (const worker of workers) rmSync(join(project.folder, worker), { force: true });
    await refusesAndIsMended(manager, project, /It is there, but without its program /);
  });
}

test("npm, the worker of another version forced on it: the error names both versions, and nothing runs", async () => {
  const folder = mkdtempSync(join(tmpdir(), "packages-"));
  for (const file of globSync("*.tgz", { cwd: PACKED })) cpSync(join(PACKED, file), join(folder, file));
  const [ours] = globSync("isotape-linux-x64-gnu-*.tgz", { cwd: folder });
  execFileSync("tar", ["-xzf", ours!], { cwd: folder });
  const manifest = join(folder, "package/package.json");
  writeFileSync(manifest, JSON.stringify({ ...JSON.parse(readFileSync(manifest, "utf8")), version: "99.0.0" }));
  execFileSync("tar", ["-czf", ours!, "package"], { cwd: folder });
  const other = await openRegistry(folder);
  after(() => other.close());

  const project = newProject(manager("npm"), other.url);
  const overrides = { "@isotape/linux-x64-gnu": "99.0.0" };
  project.write("package.json", JSON.stringify({ name: "app", private: true, type: "module", overrides }));
  await project.does("npm", "install", "isotape");
  project.write("try.js", TRY);
  const said = await project.does("node", "try.js", "run");
  assert.match(said, /^ISOTAPE_BROKEN_INSTALL: isotape (\S+) needs the package @isotape\/linux-x64-gnu \1, and found 99\.0\.0 in /);
  assert.match(said, /overrides the version/);
});

test("a client and a worker that speak another protocol: a run is refused, and the error says what to install", async () => {
  const project = newProject(manager("npm"), registry.url);
  await project.does("npm", "install", "isotape");
  // Somebody has copied one of the two from another release, and the versions in the packages do not show it.
  const file = join(project.folder, "node_modules/isotape/dist/protocol/messages.js");
  const text = readFileSync(file, "utf8");
  const other = text.replace("const PROTOCOL_VERSION = 1;", "const PROTOCOL_VERSION = 2;");
  assert.notEqual(other, text);
  writeFileSync(file, other);
  project.write("try.js", TRY);
  const said = await project.does("node", "try.js", "run");
  assert.match(said, /^ISOTAPE_WORKER_START_FAILED: /);
  assert.match(said, /different releases of isotape; install both from the same one/);
});
