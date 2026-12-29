// Fails if a built worker needs more of a system than the documents say, or is not fit to ship.
//
//   node src/check-worker.ts <linux-x64|darwin-arm64> <file>
import { execFileSync } from "node:child_process";
import { existsSync, statSync } from "node:fs";
import { WORKER_PACKAGES } from "../../isotape/src/binary.ts";
import { sbom } from "./sbom.ts";
import { askWorker, faultsOfVersions, releaseVersion } from "./version.ts";

/** Says what is wrong. Nothing if all is well. */
type Check = (file: string) => string[];

/** What the oldest supported systems have. glibc 2.28 and libgcc of gcc 8: RHEL 8, Debian 10. */
const MOST: Readonly<Record<string, string>> = { GLIBC: "2.28", GCC: "8.0.0" };
/** These come with glibc and with gcc's run-time library, which Node needs as well. */
const LIBRARIES = /^(ld-linux-x86-64\.so\.2|lib(c|m)\.so\.6|lib(pthread|dl)\.so\.[02]|lib(rt|util|gcc_s)\.so\.1)$/;
/** As in macos/build.sh. */
const OLDEST_MACOS = "15.0";

const linux: Check = (file) => {
  const wrong: string[] = [];
  const read = (option: string): string => tool("readelf", "--wide", option, file);
  // One line for each symbol of a library, such as `memcpy@GLIBC_2.14 (3)`.
  const symbols = [...read("--dyn-syms").matchAll(/ (\S+)@([A-Za-z_]+)_([\d.]+)(?= |$)/gm)];
  if (symbols.length === 0) wrong.push("no symbol with a version was found: did readelf change its output?");
  for (const [, symbol, family, version] of symbols) {
    const most = MOST[family!];
    if (most === undefined) wrong.push(`${symbol} needs ${family}, which no supported system promises`);
    else if (isNewer(version!, most)) wrong.push(`${symbol} needs ${family}_${version}, and ${most} is the most allowed`);
  }
  for (const [, library] of read("--dynamic").matchAll(/\(NEEDED\).*\[(.+)\]/g)) {
    if (!LIBRARIES.test(library!)) wrong.push(`it needs the library ${library}`);
  }
  const loader = /interpreter: (.+)\]/.exec(read("--program-headers"))?.[1];
  if (loader !== WORKER_PACKAGES["linux-x64"]!.loader) wrong.push(`its loader is ${loader}, and binary.ts looks for another`);
  const sections = read("--section-headers");
  if (/\s\.symtab\s/.test(sections)) wrong.push("it still has its symbols");
  if (!/\s\.gnu_debuglink\s/.test(sections)) wrong.push("it does not name the file with its symbols");
  if (!/Build ID: [0-9a-f]{16,}/.test(read("--notes"))) wrong.push("it has no build id to find its symbols by");
  // Nothing calls it, so a compiler or a linker could take it out without a word: crates/isotape-sandbox/src/linux/gvisor.rs.
  const debug = `${file}.debug`;
  const isNoted = existsSync(debug) && / OBJECT .*BEFORE_MAIN$/m.test(tool("readelf", "--wide", "--syms", debug));
  if (!isNoted) wrong.push("it does not note before `main` where its environment is, or its symbols are not beside it");
  return wrong;
};

const macos: Check = (file) => {
  const wrong: string[] = [];
  const oldest = /minos ([\d.]+)/.exec(tool("otool", "-l", file))?.[1];
  if (oldest !== OLDEST_MACOS) wrong.push(`it is built for macOS ${oldest} and newer, not ${OLDEST_MACOS}`);
  for (const [, library] of tool("otool", "-L", file).matchAll(/^\t(\S+)/gm)) {
    if (!/^\/(usr\/lib|System\/Library)\//.test(library!)) wrong.push(`it needs the library ${library}`);
  }
  tool("codesign", "--verify", "--strict", file);
  return wrong;
};

const CHECKS: Readonly<Record<string, Check>> = { "linux-x64": linux, "darwin-arm64": macos };

function isNewer(version: string, than: string): boolean {
  const [a, b] = [version, than].map((text) => text.split(".").map(Number)) as [number[], number[]];
  const at = a.findIndex((part, i) => part !== (b[i] ?? 0));
  return at >= 0 && a[at]! > (b[at] ?? 0);
}

function tool(program: string, ...args: string[]): string {
  return execFileSync(program, args, { encoding: "utf8", maxBuffer: 2 ** 28, env: { ...process.env, LC_ALL: "C" } });
}

const [system, file] = process.argv.slice(2);
const check = CHECKS[system ?? ""];
if (check === undefined || file === undefined) throw new Error("usage: check-worker.ts <linux-x64|darwin-arm64> <file>");
const wrong = [...new Set(check(file))];
const version = releaseVersion();
const listed = sbom(system!, version).components.find(({ name }) => name === "V8")?.version;
wrong.push(...faultsOfVersions(askWorker(file), version, listed));
for (const line of wrong) console.error(`${file}: ${line}`);
// Not `process.exit`: it drops what is not written yet, and those are the last lines.
if (wrong.length > 0) process.exitCode = 1;
else console.log(`${file}: fit to ship, ${(statSync(file).size / 2 ** 20).toFixed(1)} MiB`);
