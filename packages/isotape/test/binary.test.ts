import assert from "node:assert/strict";
import { chmodSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { pathToFileURL } from "node:url";
import { installed, noWorkerFor, workerBinary } from "../src/binary.ts";

// The real path: on macOS the folder for such files is reached by a link.
const root = realpathSync(mkdtempSync(join(tmpdir(), "isotape-binary-")));
after(() => rmSync(root, { recursive: true }));

const worker = { name: "@isotape/some-system", system: "some-system" };

/** A node_modules with isotape 1.2.3 and what the test says of the platform package. */
function project(platform?: { version: string; mode?: number }): { from: string; folder: string } {
  const modules = join(mkdtempSync(join(root, "app-")), "node_modules");
  const folder = join(modules, worker.name);
  const write = (file: string, text: string): void => {
    mkdirSync(join(file, ".."), { recursive: true });
    writeFileSync(file, text);
  };
  write(join(modules, "isotape/package.json"), '{ "version": "1.2.3" }');
  write(join(modules, "isotape/dist/binary.js"), "");
  if (platform !== undefined) {
    write(join(folder, "package.json"), JSON.stringify({ version: platform.version }));
    if (platform.mode !== undefined) {
      write(join(folder, "isotape-worker"), "");
      chmodSync(join(folder, "isotape-worker"), platform.mode);
    }
  }
  return { from: pathToFileURL(join(modules, "isotape/dist/binary.js")).href, folder };
}

function refusal(what: () => unknown): { code: string; message: string } {
  try {
    what();
  } catch (error) {
    return error as { code: string; message: string };
  }
  throw new Error("nothing was thrown");
}

test("the worker of the platform package is used", () => {
  const { from, folder } = project({ version: "1.2.3", mode: 0o755 });
  assert.equal(installed(worker, from), join(folder, "isotape-worker"));
});

test("a missing platform package: which one, which version, and what to run", () => {
  const { code, message } = refusal(() => installed(worker, project().from));
  assert.equal(code, "ISOTAPE_BROKEN_INSTALL");
  assert.match(message, /isotape 1\.2\.3 needs the package @isotape\/some-system 1\.2\.3, and it is not installed/);
  assert.match(message, /npm install --include=optional/);
});

test("a platform package of another version is not used", () => {
  const { from, folder } = project({ version: "1.2.4", mode: 0o755 });
  const { code, message } = refusal(() => installed(worker, from));
  assert.equal(code, "ISOTAPE_BROKEN_INSTALL");
  assert.ok(message.includes(`needs the package @isotape/some-system 1.2.3, and found 1.2.4 in ${folder}.`), message);
  assert.match(message, /overrides/);
});

test("a platform package without its program", () => {
  const { from, folder } = project({ version: "1.2.3" });
  const { code, message } = refusal(() => installed(worker, from));
  assert.equal(code, "ISOTAPE_BROKEN_INSTALL");
  assert.ok(message.includes(`without its program ${join(folder, "isotape-worker")}`), message);
});

test("a program that lost its executable bit", () => {
  const { from, folder } = project({ version: "1.2.3", mode: 0o644 });
  const { code, message } = refusal(() => installed(worker, from));
  assert.equal(code, "ISOTAPE_BROKEN_INSTALL");
  assert.ok(message.includes(`chmod +x '${join(folder, "isotape-worker")}'`), message);
});

test("a Linux without glibc is not supported, whether the package is there or not", () => {
  const { from } = project({ version: "1.2.3", mode: 0o755 });
  const { code, message } = refusal(() => installed({ ...worker, loader: "/no/such/ld-linux.so.2" }, from));
  assert.equal(code, "ISOTAPE_UNSUPPORTED_PLATFORM");
  assert.match(message, /needs glibc, and this system has no \/no\/such\/ld-linux\.so\.2/);
  assert.match(message, /linux-x64 with glibc 2\.28 or newer, darwin-arm64 \(macOS 15\.8 or newer\)/);
});

test("other systems: an error that names them and says which ones there are", () => {
  const real = { platform: process.platform, arch: process.arch };
  const on = (platform: string, arch: string) => {
    Object.defineProperties(process, { platform: { value: platform }, arch: { value: arch } });
    try {
      return refusal(workerBinary);
    } finally {
      Object.defineProperties(process, { platform: { value: real.platform }, arch: { value: real.arch } });
    }
  };
  for (const [platform, arch] of [["linux", "arm64"], ["win32", "x64"], ["freebsd", "x64"]] as const) {
    const { code, message } = on(platform, arch);
    assert.equal(code, "ISOTAPE_UNSUPPORTED_PLATFORM");
    assert.ok(message.startsWith(`There is no isotape worker for ${platform}-${arch}. Supported: linux-x64`), message);
  }
  assert.match(on("win32", "x64").message, /WSL 2/);
});

test("Node for Intel on a Mac with Apple silicon: another Node is what helps", () => {
  // As `os.cpus()` names the processor there.
  for (const processor of ["Apple M1", "VirtualApple @ 2.50GHz"]) {
    const { code, message } = noWorkerFor("darwin-x64", processor);
    assert.equal(code, "ISOTAPE_UNSUPPORTED_PLATFORM");
    assert.match(message, /^This Node is the build for Intel, and this Mac has Apple silicon\. Install Node for arm64/);
    assert.doesNotMatch(message, /no isotape worker|Supported/);
  }
  const { message } = noWorkerFor("darwin-x64", "Intel(R) Core(TM) i7-9750H CPU @ 2.60GHz");
  assert.match(message, /^There is no isotape worker for darwin-x64\. Supported: /);
  assert.doesNotMatch(message, /Install Node/);
});
