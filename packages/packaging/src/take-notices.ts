// Brings `notices/` up to one version of the `v8` crate and to our V8: takes the licence texts that `notices/v8.json` names from the
// sources of the two. Run it after a bump, and read what git shows as changed: see docs/v8-bump.md.
//
//   node src/take-notices.ts 158.1.0
import { execFileSync } from "node:child_process";
import { copyFileSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { noticeFile, readV8Notices } from "./licences.ts";
import { sourcesOfV8 } from "./own-v8.ts";
import { REPOSITORY } from "./version.ts";

const [version] = process.argv.slice(2);
if (version === undefined || !/^[\d.]+$/.test(version)) throw new Error("usage: take-notices.ts <version of the v8 crate>");
const folder = join(REPOSITORY, "packages/packaging/notices");
const notices = readV8Notices();
const texts = notices.inside.flatMap((one) => one.texts).filter((text) => !text.startsWith("by-hand/"));

const sources = mkdtempSync(join(tmpdir(), "rusty_v8-"));
const git = (...args: string[]): string => execFileSync("git", args, { cwd: sources, encoding: "utf8" });
try {
  git("clone", "--quiet", "--depth", "1", "--branch", `v${version}`, "https://github.com/denoland/rusty_v8", ".");
  const modules = [...readFileSync(join(sources, ".gitmodules"), "utf8").matchAll(/^\s*path = (.+)$/gm)].map(([, path]) => path!);
  // Not V8 itself: rusty_v8 has an older one.
  const needed = modules.filter((module) => module !== "v8" && texts.some((text) => text.startsWith(`${module}/`)));
  git("submodule", "update", "--quiet", "--init", "--depth", "1", "--filter=blob:none", "--jobs", "4", ...needed);
  const old = readdirSync(folder).filter((file) => file.endsWith(".txt") && !file.startsWith("by-hand__"));
  for (const file of old) rmSync(join(folder, file));
  for (const text of texts) {
    const from = text.startsWith("v8/") ? join(sourcesOfV8(), text.slice("v8/".length)) : join(sources, text);
    copyFileSync(from, join(folder, noticeFile(text)));
  }
} finally {
  rmSync(sources, { recursive: true, force: true });
}
const file = join(folder, "v8.json");
writeFileSync(file, readFileSync(file, "utf8").replace(/"version": "[^"]*"/, `"version": "${version}"`));
console.log(`${texts.length} texts of v8 ${version}`);
