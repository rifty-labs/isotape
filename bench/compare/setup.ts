/**
 * Gets what the harness needs. Everything comes with a pinned checksum. Node and the packages land under
 * `bench/compare`, and no install script runs. What Cargo needs for isotape lands where it does for every build.
 */
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

export const HERE = dirname(fileURLToPath(import.meta.url));
export const ROOT = join(HERE, "../..");
export const CACHE = join(HERE, ".cache");

const PLATFORM = `${process.platform}-${process.arch}`;

/** From https://nodejs.org/dist/v26.15.1/SHASUMS256.txt. isolated-vm's README names Node 26 for its version 7. */
const NODE = { version: "26.15.1", sha256: "1866b4e5a0116e006cdffd40c32980429760613406df18fa5e8900efd0a662cd" };

/** The prebuilt V8 for the `v8` crate, as in `bench/src/main.rs`. After an update the build fails and prints the new one. */
const V8_SHA256 = "9e33787aba63df9abe2e25ab879b110861abb58dfd063228b2abe8a621897375";

export interface Tools {
  readonly node: string;
  /** The baseline of `bench/`. */
  readonly bench: string;
}

/** Nothing of your shell gets to a candidate, a compiler or the package manager, but what they need to start. */
export function environment(more: Record<string, string> = {}): Record<string, string> {
  const kept = ["HOME", "PATH", "TMPDIR", "CARGO_HOME", "RUSTUP_HOME", "HTTPS_PROXY", "https_proxy"];
  return { ...Object.fromEntries(kept.flatMap((name) => (process.env[name] ? [[name, process.env[name]]] : []))), ...more };
}

/** `afresh`: installs the packages and builds isotape again, whatever is there. */
export async function setUp(afresh: boolean): Promise<Tools> {
  if (PLATFORM !== "linux-x64") throw new Error(`The comparison runs on linux-x64 only for now, and this is ${PLATFORM}.`);
  mkdirSync(CACHE, { recursive: true });
  const node = join(await unpacked(`node-v${NODE.version}-${PLATFORM}`), "bin/node");
  installPackages(node, afresh);
  refuseCargoSettings();
  const cargo = (...args: string[]) =>
    execFileSync("cargo", args, { cwd: ROOT, env: environment({ RUSTY_V8_ARCHIVE_SHA256: V8_SHA256 }), stdio: "inherit" });
  // As `bench/` does. Cargo goes by the times of files, and does not see a source dated before the last build. `v8` checks
  // its download only when it is built.
  if (afresh) cargo("clean", "--locked", "--release", "--workspace", "-p", "v8");
  cargo("build", "--locked", "--release", "-p", "isotape-worker", "-p", "isotape-bench");
  return { node, bench: join(ROOT, "target/release/isotape-bench") };
}

/** As `bench/` does: they can change the build, or put it elsewhere, and an older one would be measured as this commit's. */
function refuseCargoSettings(): void {
  const above = [ROOT];
  while (dirname(above[0]!) !== above[0]) above.unshift(dirname(above[0]!));
  const folders = [process.env.CARGO_HOME ?? join(homedir(), ".cargo"), ...above.map((folder) => join(folder, ".cargo"))];
  const found = folders.flatMap((folder) => [join(folder, "config.toml"), join(folder, "config")]).find(existsSync);
  if (found) throw new Error(`${found} can change how isotape is built. Move it away and start again.`);
}

/** The folder with Node in it. It is there only if the checksum was right. */
async function unpacked(name: string): Promise<string> {
  const folder = join(CACHE, name);
  if (existsSync(folder)) return folder;
  const url = `https://nodejs.org/dist/v${NODE.version}/${name}.tar.gz`;
  console.error(`Fetching ${url}`);
  const response = await fetch(url);
  if (!response.ok) throw new Error(`${url} answered ${response.status}`);
  const bytes = Buffer.from(await response.arrayBuffer());
  const found = createHash("sha256").update(bytes).digest("hex");
  if (found !== NODE.sha256) throw new Error(`${url} has the checksum ${found}, not ${NODE.sha256}. It was not unpacked.`);
  const part = `${folder}.part`;
  rmSync(part, { recursive: true, force: true });
  mkdirSync(part);
  execFileSync("tar", ["-xz", "--strip-components=1", "-C", part], { input: bytes });
  renameSync(part, folder);
  return folder;
}

/** `npm ci` checks every package against the hash in the lock file. */
function installPackages(node: string, afresh: boolean): void {
  const lock = readFileSync(join(HERE, "package-lock.json"), "utf8");
  const stamp = join(HERE, "node_modules/.isotape-compare");
  if (!afresh && existsSync(stamp) && readFileSync(stamp, "utf8") === lock) return;
  const npm = join(dirname(node), "../lib/node_modules/npm/bin/npm-cli.js");
  execFileSync(node, [npm, "ci", "--ignore-scripts", "--no-audit", "--no-fund"], {
    cwd: HERE,
    env: environment({ npm_config_cache: join(CACHE, "npm"), npm_config_userconfig: "/dev/null" }),
    stdio: "inherit",
  });
  writeFileSync(stamp, lock);
}
