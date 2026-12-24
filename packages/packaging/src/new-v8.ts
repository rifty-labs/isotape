// Says whether there is a newer `v8` crate than the one in Cargo.lock: prints its version and date, or nothing.
//
//   node src/new-v8.ts
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { REPOSITORY } from "./version.ts";

interface Release {
  readonly num: string;
  readonly created_at: string;
  readonly yanked: boolean;
}

/** The newest version that was not withdrawn and is no preview, if it is newer than `ours`. */
export function newer(ours: string, releases: readonly Release[]): Release | undefined {
  const parts = (version: string): number[] => version.split(".").map(Number);
  const compare = (a: string, b: string): number => {
    const [x, y] = [parts(a), parts(b)];
    return x.map((part, i) => part - y[i]!).find((difference) => difference !== 0) ?? 0;
  };
  const [newest] = releases
    .filter(({ num, yanked }) => !yanked && /^\d+\.\d+\.\d+$/.test(num))
    .sort((a, b) => compare(b.num, a.num));
  return newest !== undefined && compare(newest.num, ours) > 0 ? newest : undefined;
}

export function versionInLock(lock = readFileSync(join(REPOSITORY, "Cargo.lock"), "utf8")): string {
  const version = /name = "v8"\nversion = "([^"]+)"/.exec(lock)?.[1];
  if (version === undefined) throw new Error("Cargo.lock has no v8.");
  return version;
}

if (import.meta.main) {
  // crates.io wants a name of who asks.
  const headers = { "user-agent": "v8-crate-watch" };
  const answer = await fetch("https://crates.io/api/v1/crates/v8", { headers });
  if (!answer.ok) throw new Error(`crates.io answered ${answer.status}`);
  const { versions } = (await answer.json()) as { versions: Release[] };
  if (versions.length === 0) throw new Error("crates.io knows no version of v8");
  const found = newer(versionInLock(), versions);
  if (found !== undefined) console.log(`${found.num} ${found.created_at.slice(0, 10)}`);
}
