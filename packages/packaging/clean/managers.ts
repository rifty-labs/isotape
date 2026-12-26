// How each package manager installs, and how it leaves out optional packages.
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

export interface Manager {
  readonly name: string;
  /** Goes in front of PATH. */
  readonly path?: string;
  readonly add: readonly string[];
  readonly files?: (registry: string) => Record<string, string>;
  /** Starts a program of the project. */
  readonly node?: readonly string[];
}

const YARN4 = "/opt/yarn4/bin";
const yarnrc = (linker: string) => (registry: string) => ({
  "yarn.lock": "",
  ".yarnrc.yml": [
    `nodeLinker: ${linker}`,
    `npmRegistryServer: "${registry}"`,
    "unsafeHttpWhitelist: [127.0.0.1]",
    "enableTelemetry: false",
    "enableGlobalCache: false",
  ].join("\n"),
});

// pnpm takes the address from no variable.
const npmrc = (registry: string) => ({ ".npmrc": `registry=${registry}\n` });

export const MANAGERS: readonly Manager[] = [
  { name: "npm", add: ["npm", "install", "isotape"] },
  { name: "npm --ignore-scripts", add: ["npm", "install", "--ignore-scripts", "isotape"] },
  { name: "pnpm", path: "/opt/pnpm/bin", add: ["pnpm", "add", "isotape"], files: npmrc },
  { name: "yarn 1", add: ["yarn", "add", "isotape"] },
  { name: "yarn 4, node_modules", path: YARN4, add: ["yarn", "add", "isotape"], files: yarnrc("node-modules") },
  { name: "yarn 4, Plug'n'Play", path: YARN4, add: ["yarn", "add", "isotape"], files: yarnrc("pnp"), node: ["yarn", "node"] },
];

/** What the service hears in every container that hands no group down (docs/memory.md). Anything else it hears is a fault. */
const noGroups = /^\(node:\d+\) \[ISOTAPE_NO_MEMORY_GROUPS\] Warning: .*\n\(Use `node --trace-warnings .*\n/m;

export interface Ended {
  readonly code: unknown;
  readonly output: string;
}

export interface Project {
  readonly folder: string;
  /** Not `spawnSync`: the registry it asks lives in this process. */
  run(command: readonly string[]): Promise<Ended>;
  /** The same for one that has to end well. Gives what it wrote. */
  does(...command: string[]): Promise<string>;
  write(file: string, text: string): void;
}

/** An empty project as `npm init -y` makes it, with a home of its own, so that no cache of another one helps. */
export function newProject(manager: Manager, registry: string): Project {
  const root = mkdtempSync(join(tmpdir(), "project-"));
  const folder = join(root, "app");
  const home = join(root, "home");
  for (const made of [folder, home]) mkdirSync(made);
  const write = (file: string, text: string): void => writeFileSync(join(folder, file), text);
  write("package.json", `${JSON.stringify({ name: "app", version: "1.0.0", private: true, type: "commonjs" })}\n`);
  for (const [file, text] of Object.entries(manager.files?.(registry) ?? {})) write(file, text);
  const env = {
    ...process.env,
    HOME: home,
    ...(manager.path === undefined ? {} : { PATH: `${manager.path}:${process.env["PATH"]}` }),
    npm_config_registry: registry,
    npm_config_update_notifier: "false",
    npm_config_audit: "false",
    CI: "1",
  };
  const run = ([program, ...args]: readonly string[]): Promise<Ended> =>
    new Promise((done) => {
      // On Windows npm is a script for its shell. No argument here has a space.
      const options = { cwd: folder, env, timeout: 120_000, shell: process.platform === "win32" };
      execFile(program!, args, options, (error, stdout, stderr) => {
        const said = stderr.replace(noGroups, "");
        done({ code: error === null ? 0 : (error.code ?? error.signal ?? error.message), output: stdout + said });
      });
    });
  const does = async (...command: string[]): Promise<string> => {
    const { code, output } = await run(command);
    assert.equal(code, 0, `${command.join(" ")}\n${output}`);
    return output;
  };
  return { folder, write, run, does };
}
