// How each package manager installs, and how it leaves out optional packages.
import { spawnSync } from "node:child_process";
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

export const MANAGERS: readonly Manager[] = [
  { name: "npm", add: ["npm", "install", "isotape"] },
  { name: "npm --ignore-scripts", add: ["npm", "install", "--ignore-scripts", "isotape"] },
  { name: "pnpm", path: "/opt/pnpm/bin", add: ["pnpm", "add", "isotape"] },
  { name: "yarn 1", add: ["yarn", "add", "isotape"] },
  { name: "yarn 4, node_modules", path: YARN4, add: ["yarn", "add", "isotape"], files: yarnrc("node-modules") },
  { name: "yarn 4, Plug'n'Play", path: YARN4, add: ["yarn", "add", "isotape"], files: yarnrc("pnp"), node: ["yarn", "node"] },
];

export interface Project {
  readonly folder: string;
  run(command: readonly string[]): { readonly code: number | null; readonly output: string };
  write(file: string, text: string): void;
}

/** An empty project of its own, with a home of its own, so that no cache of another one helps. */
export function newProject(manager: Manager, registry: string): Project {
  const root = mkdtempSync(join(tmpdir(), "project-"));
  const folder = join(root, "app");
  const home = join(root, "home");
  for (const made of [folder, home]) mkdirSync(made);
  const write = (file: string, text: string): void => writeFileSync(join(folder, file), text);
  write("package.json", `${JSON.stringify({ name: "app", version: "1.0.0", private: true, type: "module" })}\n`);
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
  return {
    folder,
    write,
    run([program, ...args]) {
      // On Windows npm is a script for its shell. No argument here has a space.
      const shell = process.platform === "win32";
      const { status, stdout, stderr, error } = spawnSync(program!, args, { cwd: folder, env, encoding: "utf8", shell });
      return { code: status, output: `${error ?? ""}${stdout}${stderr}` };
    },
  };
}
