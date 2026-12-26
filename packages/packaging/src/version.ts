import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

export const REPOSITORY = fileURLToPath(new URL("../../../", import.meta.url));

/** The one place with the version of a release: `[workspace.package]` in Cargo.toml. The worker is built with it. */
export function releaseVersion(cargo = readFileSync(join(REPOSITORY, "Cargo.toml"), "utf8")): string {
  const section = cargo.split(/^\[/m).find((part) => part.startsWith("workspace.package]"));
  const version = section?.match(/^version = "([^"]+)"$/m)?.[1];
  if (version === undefined) throw new Error("Cargo.toml has no version in [workspace.package].");
  return version;
}

/** The commit that the packages are made from. npm's proof of where a package comes from names the same one. */
export function releaseCommit(): string {
  return execFileSync("git", ["rev-parse", "HEAD"], { cwd: REPOSITORY, encoding: "utf8" }).trim();
}

/** What a worker says of itself, such as `isotape-worker 1.2.3 (V8 15.8.62.113-rusty)`. Only on its own system. */
export function askWorker(file: string): string {
  return execFileSync(file, ["--version"], { encoding: "utf8" }).trim();
}

export function workerVersion(file: string): string | undefined {
  return askWorker(file).match(/^isotape-worker (\S+)/)?.[1];
}

/** What is wrong with a worker that says this and goes out as `version`, with a list of contents that names this V8. */
export function faultsOfVersions(said: string, version: string, listedV8: string | undefined): string[] {
  const [, own, v8] = /^isotape-worker (\S+) \(V8 (\d+(?:\.\d+)+)-rusty\)$/.exec(said) ?? [];
  const wrong: string[] = [];
  if (own !== version) wrong.push(`it says "${said}", and Cargo.toml has version ${version}`);
  if (v8 === undefined || v8 !== listedV8) {
    wrong.push(
      `it says "${said}", and the list of its contents has ${listedV8 === undefined ? "no V8" : `V8 ${listedV8}`}. The list and the notices are made from the ` +
        "sources of the V8 that .cargo names: this worker was built with another V8. See docs/v8-bump.md",
    );
  }
  return wrong;
}
