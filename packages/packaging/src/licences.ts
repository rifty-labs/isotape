// The licences of everything whose code is in the worker.
//
// Three sources: the crates, which bring theirs; the standard library of Rust, whose notices come with the compiler; and
// V8 with its libraries, whose texts the `v8` crate leaves out. Those are in `notices/`, taken by `take-notices.ts` from
// the sources of one version of the crate. Another version, or a library nobody has looked at, is an error.
//
// V8 and its libraries also have notices in the middle of their files, for code of others or for one file. Those are taken
// from the sources: of V8 from those we build it from, of the libraries from those in the crate, which are the same. Where such a notice only links to its licence, the text is `by-hand/…`: docs/v8-bump.md.
import { execFileSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { sourcesOfV8 } from "./own-v8.ts";
import { REPOSITORY } from "./version.ts";

const NOTICES = join(REPOSITORY, "packages/packaging/notices");
const TARGETS: Readonly<Record<string, string>> = {
  "linux-x64": "x86_64-unknown-linux-gnu",
  "darwin-arm64": "aarch64-apple-darwin",
};

/** `notices/v8.json`. */
export interface V8Notices {
  /** The version of the `v8` crate that this describes. */
  readonly version: string;
  readonly inside: readonly {
    readonly name: string;
    /** Folders of the crate, from its root. */
    readonly folders: readonly string[];
    readonly licence: string;
    /** Where the texts are in the sources, or `by-hand/…`. */
    readonly texts: readonly string[];
  }[];
  /** Folder: why nothing of it is in the worker. */
  readonly outside: Readonly<Record<string, string>>;
}

interface Package {
  readonly id: string;
  readonly name: string;
  readonly version: string;
  readonly license: string | null;
  readonly repository: string | null;
  readonly source: string | null;
  readonly manifest_path: string;
  readonly targets: readonly { readonly kind: readonly string[] }[];
}

interface Metadata {
  readonly packages: readonly Package[];
  readonly resolve: {
    readonly nodes: readonly {
      readonly id: string;
      readonly deps: readonly { readonly pkg: string; readonly dep_kinds: readonly { readonly kind: string | null }[] }[];
    }[];
  };
}

export function readV8Notices(): V8Notices {
  return JSON.parse(readFileSync(join(NOTICES, "v8.json"), "utf8"));
}

/** The name of the file in `notices/` for a text of the sources. */
export function noticeFile(text: string): string {
  return `${text.replaceAll("/", "__")}.txt`;
}

/** The crates whose code goes into the worker: not what only runs while it is built. */
export function cratesInside(system: string): Package[] {
  const args = ["metadata", "--locked", "--format-version", "1", "--filter-platform", TARGETS[system]!];
  const metadata: Metadata = JSON.parse(
    execFileSync("cargo", args, { cwd: REPOSITORY, encoding: "utf8", maxBuffer: 2 ** 28 }),
  );
  const packages = new Map(metadata.packages.map((one) => [one.id, one]));
  const nodes = new Map(metadata.resolve.nodes.map((one) => [one.id, one]));
  const inside = new Set<Package>();
  const add = (id: string): void => {
    const crate = packages.get(id)!;
    if (inside.has(crate) || crate.targets.some(({ kind }) => kind.includes("proc-macro"))) return;
    inside.add(crate);
    for (const { pkg, dep_kinds } of nodes.get(id)!.deps) if (dep_kinds.some(({ kind }) => kind === null)) add(pkg);
  };
  add(metadata.packages.find(({ name }) => name === "isotape-worker")!.id);
  return [...inside].filter(({ source }) => source !== null).sort((a, b) => (a.name < b.name ? -1 : 1));
}

/** Where a folder of the `v8` crate really is: ours is not the V8 that the crate has in `v8/`. */
function place(crate: string, folder: string): string {
  return folder.startsWith("v8/") ? join(sourcesOfV8(), folder.slice("v8/".length)) : join(crate, folder);
}

/** The libraries that V8 is built with: the folders `third_party/*` and `v8/third_party/*`. */
export function librariesOfV8(crate: string): string[] {
  return ["third_party", "v8/third_party"].flatMap((parent) =>
    readdirSync(place(crate, parent), { withFileTypes: true })
      .filter((entry) => entry.isDirectory())
      .map(({ name }) => `${parent}/${name}`),
  );
}

/** The comments with a copyright or the terms of one, each once and without the signs of a comment. */
export function noticesInFiles(files: Iterable<string>): string[] {
  const found = new Map<string, string>();
  for (const file of files) {
    for (const [comment] of file.matchAll(/\/\*[\s\S]*?\*\/|(?:^[ \t]*\/\/.*\r?\n?)+/gm)) {
      // The two may stand in different comments, and the terms in another file.
      const terms = /copyright/i.test(comment) && /redistribut|permission|licen[sc]e/i.test(comment);
      if (!terms && !/copyright\s*(\(c\)|©|\d{4})/i.test(comment)) continue;
      // Apache's licence wants its text, which is there, and no line of each file.
      if (/Apache License/.test(comment) && !/Redistributions? |Permission is hereby/.test(comment)) continue;
      const lines = comment.split("\n").map((line) => line.replace(/^\s*(\/\/+|\/\*+|\*+(?!\/))? ?/, "").replace(/\s*\*+\/\s*$/, ""));
      const text = lines.map((line) => line.trimEnd()).join("\n").trim();
      const words = text.replace(/\s+/g, " ");
      if (!found.has(words)) found.set(words, text);
    }
  }
  return [...found.values()];
}

/** The sources in these folders, without what only their tests use. */
function* sources(folders: readonly string[]): Generator<string> {
  for (const folder of folders) {
    for (const file of readdirSync(folder, { recursive: true, encoding: "utf8" }).sort()) {
      if (!/\.(c|cc|cpp|h|hh|hpp|inc|rs|S|tq)$/.test(file) || /(^|\/)tests?\/|_(unit)?test\./.test(file)) continue;
      yield readFileSync(join(folder, file), "utf8");
    }
  }
}

/** What is wrong with `notices/v8.json` for this crate. */
export function faults(notices: V8Notices, version: string, libraries: readonly string[]): string[] {
  const wrong: string[] = [];
  if (notices.version !== version) wrong.push(`notices/v8.json is about v8 ${notices.version}, and the worker has ${version}`);
  const known = new Set([...notices.inside.flatMap(({ folders }) => folders), ...Object.keys(notices.outside)]);
  for (const folder of libraries) if (!known.has(folder)) wrong.push(`notices/v8.json does not know ${folder} of V8`);
  for (const folder of known) if (!libraries.includes(folder) && folder !== "v8") wrong.push(`V8 has no ${folder} any more`);
  return wrong;
}

/** The text of THIRD-PARTY-NOTICES.txt for one platform package. */
export function thirdPartyNotices(system: string): string {
  const crates = cratesInside(system);
  const v8 = crates.find(({ name }) => name === "v8")!;
  const notices = readV8Notices();
  const wrong = faults(notices, v8.version, librariesOfV8(dirname(v8.manifest_path)));
  if (wrong.length > 0) throw new Error(`${wrong.join("\n")}\nSee docs/v8-bump.md.`);

  const parts = [
    "isotape-worker contains code of others. Here are their licences. Those of the standard library of Rust are in\n" +
      "rust-standard-library.html.\n",
  ];
  const part = (title: string, licence: string, texts: readonly string[]): void => {
    if (texts.length === 0) throw new Error(`There is no licence text for ${title} (${licence}).`);
    parts.push(`${"=".repeat(100)}\n${title}\nLicence: ${licence}\n${"=".repeat(100)}\n\n${texts.join("\n\n")}\n`);
  };
  for (const { name, licence, texts } of notices.inside) {
    part(name, licence, texts.map((text) => readFileSync(join(NOTICES, noticeFile(text)), "utf8").trimEnd()));
  }
  const libraries = notices.inside.flatMap(({ folders }) => folders).filter((folder) => folder !== "v8");
  const folders = ["src", "v8/src", "v8/include", ...libraries].map((folder) => place(dirname(v8.manifest_path), folder));
  const inFiles = noticesInFiles(sources(folders));
  part("Notices in single files of V8 and of its libraries", "as each says", inFiles);
  for (const { name, version, license, repository, manifest_path } of crates) {
    if (name === "v8") continue; // Above.
    const folder = dirname(manifest_path);
    const files = readdirSync(folder).filter((file) => /^(licen[cs]e|copying|copyright|notice|unlicense)/i.test(file));
    const texts = files.sort().map((file) => readFileSync(join(folder, file), "utf8").trimEnd());
    if (texts.length > 0) texts.push(...noticesInFiles(sources([join(folder, "src")])));
    part(`${name} ${version}${repository === null ? "" : `, ${repository}`}`, license ?? "see below", texts);
  }
  return parts.join("\n");
}

/** What comes with the compiler about its standard library, which is in every Rust program. */
export function rustNotices(): string {
  const sysroot = execFileSync("rustc", ["--print", "sysroot"], { cwd: REPOSITORY, encoding: "utf8" }).trim();
  const file = join(sysroot, "share/doc/rust/COPYRIGHT-library.html");
  if (!existsSync(file)) throw new Error(`The compiler has no notices about its standard library: ${file}`);
  return file;
}
