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

/** What a worker says of itself. Only on its own system. */
export function workerVersion(file: string): string | undefined {
  return execFileSync(file, ["--version"], { encoding: "utf8" }).match(/^isotape-worker (\S+)/)?.[1];
}
