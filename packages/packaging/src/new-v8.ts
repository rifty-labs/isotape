// Asks crates.io about the `v8` crate, and GitHub about the branch we build our V8 from. Prints nothing if all is well.
//
//   node src/new-v8.ts newer       # The version and date of a newer crate than the one in Cargo.lock.
//   node src/new-v8.ts standstill  # The V8 in the newest crate and since when it is there, if that is long ago.
//   node src/new-v8.ts branch      # The branch and its V8, if that is newer than ours.
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { setTimeout } from "node:timers/promises";
import { v8InUse } from "./own-v8.ts";
import { versionOfV8 } from "./sbom.ts";
import { REPOSITORY } from "./version.ts";

interface Release {
  readonly num: string;
  readonly created_at: string;
  readonly yanked: boolean;
}

function compare(a: string, b: string): number {
  // V8 leaves out a last number of 0.
  const [x, y] = [a, b].map((version) => [...version.split(".").map(Number), 0].slice(0, 4));
  return x!.map((part, i) => part - (y![i] ?? 0)).find((difference) => difference !== 0) ?? 0;
}

/** Those that were not withdrawn and are no preview, the newest first. */
function usable(releases: readonly Release[]): Release[] {
  return releases
    .filter(({ num, yanked }) => !yanked && /^\d+\.\d+\.\d+$/.test(num))
    .sort((a, b) => compare(b.num, a.num));
}

/** The newest version, if it is newer than `ours`. */
export function newer(ours: string, releases: readonly Release[]): Release | undefined {
  const [newest] = usable(releases);
  return newest !== undefined && compare(newest.num, ours) > 0 ? newest : undefined;
}

/**
 * The V8 of the newest crate, if crates.io has had it for more than 30 days. The date of that crate would not do: most new
 * crates have the V8 of the one before.
 */
export async function standstill(
  releases: readonly Release[],
  v8Of: (crate: string) => Promise<string>,
  now: Date,
): Promise<{ readonly v8: string; readonly since: string } | undefined> {
  const [newest, ...older] = usable(releases);
  if (newest === undefined) return undefined;
  const v8 = await v8Of(newest.num);
  let first = newest;
  for (const release of older) {
    if ((await v8Of(release.num)) !== v8) break;
    first = release;
  }
  if (Number.isNaN(Date.parse(first.created_at))) throw new Error(`crates.io gives v8 ${first.num} the date "${first.created_at}"`);
  const days = (now.getTime() - Date.parse(first.created_at)) / 86_400_000;
  return days > 30 ? { v8, since: first.created_at.slice(0, 10) } : undefined;
}

export function versionInLock(lock = readFileSync(join(REPOSITORY, "Cargo.lock"), "utf8")): string {
  const version = /name = "v8"\nversion = "([^"]+)"/.exec(lock)?.[1];
  if (version === undefined) throw new Error("Cargo.lock has no v8.");
  return version;
}

async function ask(path: string): Promise<Response> {
  await setTimeout(1000); // crates.io allows one request a second.
  // And it wants a name of who asks.
  const answer = await fetch(`https://crates.io/api/v1/crates/v8${path}`, { headers: { "user-agent": "v8-crate-watch" } });
  if (!answer.ok) throw new Error(`crates.io answered ${answer.status} for v8${path}`);
  return answer;
}

/** The number of V8 itself, from the README of a crate, which crates.io gives as HTML. */
export function v8InReadme(crate: string, readme: string): string {
  const v8 = /V8 Version: ([^\s<]*)/.exec(readme)?.[1];
  if (v8 === undefined || !/^\d+(\.\d+){2,3}$/.test(v8)) throw new Error(`the README of v8 ${crate} does not say which V8 it has`);
  return v8;
}

async function v8Of(crate: string): Promise<string> {
  return v8InReadme(crate, await (await ask(`/${crate}/readme`)).text());
}

/** Where Deno keeps the V8 of a line, such as 15.8, with its patches on top. */
export function branchOf(v8: string): string {
  return `${v8.split(".").slice(0, 2).join(".")}-lkgr-denoland`;
}

/** The V8 of this branch, if it is newer than `ours`. Its last number goes up with each fix that V8 takes into the line. */
export function ahead(ours: string, header: string): string | undefined {
  const there = versionOfV8(header);
  if (branchOf(there) !== branchOf(ours)) throw new Error(`the branch ${branchOf(ours)} has V8 ${there}`);
  return compare(there, ours) > 0 ? there : undefined;
}

async function lookAtBranch(): Promise<void> {
  const { version: ours } = v8InUse();
  const url = `https://raw.githubusercontent.com/denoland/v8/${branchOf(ours)}/include/v8-version.h`;
  const answer = await fetch(url);
  if (!answer.ok) throw new Error(`${url} answered ${answer.status}`);
  const found = ahead(ours, await answer.text());
  if (found !== undefined) console.log(`${branchOf(ours)} ${found} ${ours}`);
}

async function askCratesIo(question: string | undefined): Promise<void> {
  const { versions } = (await (await ask("")).json()) as { versions: Release[] };
  if (usable(versions).length === 0) throw new Error("crates.io knows no version of v8");
  if (question === "newer") {
    const found = newer(versionInLock(), versions);
    if (found !== undefined) console.log(`${found.num} ${found.created_at.slice(0, 10)}`);
  } else if (question === "standstill") {
    const found = await standstill(versions, v8Of, new Date());
    if (found !== undefined) console.log(`${found.v8} ${found.since}`);
  } else throw new Error("usage: new-v8.ts newer|standstill|branch");
}

if (import.meta.main) {
  const [question] = process.argv.slice(2);
  await (question === "branch" ? lookAtBranch() : askCratesIo(question));
}
