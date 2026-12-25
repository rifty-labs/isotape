// The release of this repository with the V8 that isotape is built with: docs/v8-bump.md.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync } from "node:fs";
import { join } from "node:path";
import { REPOSITORY } from "./version.ts";

const read = (file: string): string => readFileSync(join(REPOSITORY, file), "utf8");

/** What `source.env` says, such as `V8` and `TAG`. */
export function sourceOfV8(name: string, file = read("packages/packaging/v8/source.env")): string {
  const value = new RegExp(`^${name}=(\\S+)$`, "m").exec(file)?.[1];
  if (value === undefined) throw new Error(`source.env has no ${name}`);
  return value;
}

/** File: hash. As the release has it. */
export function hashesOfV8(sums = read(".cargo/v8/SHA256SUMS")): ReadonlyMap<string, string> {
  return new Map([...sums.matchAll(/^([0-9a-f]{64}) [ *](.+)$/gm)].map(([, hash, file]) => [file!, hash!]));
}

/**
 * The folder with V8's sources, as our V8 is built from them. Those in the `v8` crate are older. Downloads them once, and takes
 * no others than those whose hash is in this repository.
 */
export function sourcesOfV8(): string {
  const file = `v8-${sourceOfV8("V8")}-sources.tar.gz`;
  const hash = hashesOfV8().get(file);
  if (hash === undefined) throw new Error(`.cargo/v8/SHA256SUMS has no ${file}`);
  const all = join(REPOSITORY, "target/v8-sources");
  const folder = join(all, hash);
  if (existsSync(folder)) return folder;
  mkdirSync(all, { recursive: true });
  const work = mkdtempSync(join(all, "new-"));
  try {
    const url = `https://github.com/rifty-labs/isotape/releases/download/${sourceOfV8("TAG")}/${file}`;
    const archive = join(work, file);
    execFileSync("curl", ["--fail", "--silent", "--show-error", "--location", "--retry", "3", "--output", archive, url]);
    const got = createHash("sha256").update(readFileSync(archive)).digest("hex");
    if (got !== hash) throw new Error(`${url} has the hash ${got}, and .cargo/v8/SHA256SUMS says ${hash}. Somebody has changed one of them.`);
    const unpacked = join(work, "v8");
    mkdirSync(unpacked);
    execFileSync("tar", ["-xzf", archive, "-C", unpacked]);
    try {
      renameSync(unpacked, folder);
    } catch (error) {
      if (!existsSync(folder)) throw error; // Else another process was faster.
    }
    return folder;
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
}
