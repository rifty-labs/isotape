import { Buffer } from "node:buffer";
import { accessSync, closeSync, constants, existsSync, openSync, readFileSync, readSync, statSync } from "node:fs";
import { createRequire } from "node:module";
import { cpus } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { IsotapeError } from "./errors.ts";

export interface WorkerPackage {
  /** The npm package with the worker for this system. */
  readonly name: string;
  /** The system in words, with the oldest version that works. */
  readonly system: string;
  /** What starts a program here. Without it the system says only that the worker, which is there, is not. */
  readonly loader?: string;
}

/** The systems there is a worker for, as Node names them. */
export const WORKER_PACKAGES: Readonly<Record<string, WorkerPackage>> = {
  "linux-x64": {
    name: "@isotape/linux-x64-gnu",
    system: "linux-x64 with glibc 2.28 or newer",
    loader: "/lib64/ld-linux-x86-64.so.2",
  },
  "darwin-arm64": { name: "@isotape/darwin-arm64", system: "darwin-arm64 (macOS 15.8 or newer)" },
};

/** The worker's program file. */
export function workerBinary(): string {
  const system = `${process.platform}-${process.arch}`;
  const worker = WORKER_PACKAGES[system];
  if (worker === undefined) throw noWorkerFor(system, cpus()[0]?.model ?? "");
  // Node runs no TypeScript from node_modules. So this is a checkout of the repository, or else the package.
  return import.meta.url.endsWith(".ts") ? builtHere() : installed(worker, import.meta.url);
}

/** The error for a system that is not in the list. `processor` is what Node calls it. */
export function noWorkerFor(system: string, processor: string): IsotapeError {
  // Node for Intel runs on Apple silicon too, by Rosetta, and takes the Mac for one with Intel.
  if (system === "darwin-x64" && processor.includes("Apple")) {
    return new IsotapeError(
      "ISOTAPE_UNSUPPORTED_PLATFORM",
      "This Node is the build for Intel, and this Mac has Apple silicon. Install Node for arm64, " +
        "delete node_modules and run your installation again with it.",
    );
  }
  const hint = system === "win32-x64" ? "On Windows, run your service in WSL 2." : undefined;
  return unsupported(`There is no isotape worker for ${system}.`, hint);
}

/** Of the two builds of this repository, the newer one. */
function builtHere(): string {
  const [debug, release] = ["debug", "release"].map((build) => {
    const file = fileURLToPath(new URL(`../../../target/${build}/isotape-worker`, import.meta.url));
    return { file, built: statSync(file, { throwIfNoEntry: false })?.mtimeMs ?? 0 };
  }) as [{ file: string; built: number }, { file: string; built: number }];
  return release.built > debug.built ? release.file : debug.file;
}

/** The worker of the platform package that belongs to the isotape package in which `from`, a module, lies. */
export function installed(worker: WorkerPackage, from: string): string {
  const { name, loader } = worker;
  if (loader !== undefined && isForMusl(process.execPath)) {
    throw unsupported(
      "The isotape worker needs glibc, and this Node is built for musl.",
      "Alpine has musl, and adding gcompat there is not enough: take an image with Debian, such as node:24-slim.",
    );
  }
  if (loader !== undefined && isMissing(loader)) throw unsupported(`The isotape worker needs glibc, and this system has no ${loader}.`);
  const { version } = manifest(fileURLToPath(new URL("../package.json", from)));
  const wanted = `isotape ${version} needs the package ${name} ${version}`;
  let found: string;
  try {
    found = createRequire(from).resolve(`${name}/package.json`);
  } catch (cause) {
    // It may be there. Node names what it may not read, and the option that allows it.
    if ((cause as NodeJS.ErrnoException).code === "ERR_ACCESS_DENIED") throw cause;
    throw broken(`${wanted}, and it is not installed. ${INSTALL}`, cause);
  }
  const other = manifest(found).version;
  if (other !== version) {
    const overrides = `If your package.json overrides the version of ${name}, take that out.`;
    throw broken(`${wanted}, and found ${other} in ${dirname(found)}. ${INSTALL} ${overrides}`);
  }
  const file = join(dirname(found), "isotape-worker");
  if (!existsSync(file)) throw broken(`${wanted}. It is there, but without its program ${file}. ${INSTALL}`);
  try {
    accessSync(file, constants.X_OK);
  } catch (cause) {
    throw broken(
      `This process may not execute ${file}. Run: chmod +x '${file}'. ` +
        "If that does not help, the file system may be mounted with `noexec`: install on another one.",
      cause,
    );
  }
  return file;
}

/**
 * Whether the loader of musl starts a program: the path of its loader stands near its beginning. The loader of glibc may
 * be there all the same, from `gcompat`. `process.report` knows it too, but waits for every busy thread of the service.
 */
function isForMusl(program: string): boolean {
  const start = Buffer.alloc(4096);
  try {
    const file = openSync(program, "r");
    try {
      readSync(file, start);
    } finally {
      closeSync(file);
    }
  } catch {
    return false; // It may be executed and not read. That is no reason to refuse.
  }
  return start.includes("/ld-musl-");
}

/** Not `existsSync`: that throws if Node runs with `--permission` and may not look there. The worker may start all the same. */
function isMissing(file: string): boolean {
  try {
    accessSync(file);
    return false;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code === "ENOENT";
  }
}

/** One way for all causes and package managers: most of them do not look again at what they have installed once. */
const INSTALL =
  "To mend it, delete every node_modules of the project (with Yarn Plug'n'Play: .yarn/unplugged) and install again on this " +
  "system, with optional packages: npm install --include=optional, pnpm install or yarn install. If this error stays, a setting " +
  "leaves the package out, such as omit, optional, ignore-optional, os, cpu, libc or supportedArchitectures, or the lockfile " +
  "does: delete that too.";

function manifest(file: string): { readonly version: string } {
  return JSON.parse(readFileSync(file, "utf8"));
}

function unsupported(what: string, hint?: string): IsotapeError {
  const systems = Object.values(WORKER_PACKAGES).map(({ system }) => system);
  const parts = [what, `Supported: ${systems.join(", ")}.`, hint];
  return new IsotapeError("ISOTAPE_UNSUPPORTED_PLATFORM", parts.filter((part) => part !== undefined).join(" "));
}

function broken(message: string, cause?: unknown): IsotapeError {
  return new IsotapeError("ISOTAPE_BROKEN_INSTALL", message, cause === undefined ? undefined : { cause });
}
