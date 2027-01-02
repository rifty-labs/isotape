// Writes the npm packages into `dist/`, as folders and as tarballs. Publishes nothing.
//
//   node src/pack.ts [--worker <system>=<file>]...
//
// <system> is `linux-x64` or `darwin-arm64`. Only the platform packages whose worker is given are written; the main
// package names all of them in any case.
import { execFileSync } from "node:child_process";
import { chmodSync, copyFileSync, cpSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { parseArgs } from "node:util";
import { WORKER_PACKAGES } from "../../isotape/src/binary.ts";
import { rustNotices, thirdPartyNotices } from "./licences.ts";
import { DOCUMENTS, withLinksOutside } from "./links.ts";
import { releaseCommit, releaseVersion, REPOSITORY, workerVersion } from "./version.ts";

const HERE = join(REPOSITORY, "packages/packaging");
const DIST = join(HERE, "dist");
const CLIENT = join(REPOSITORY, "packages/isotape");

const { values } = parseArgs({ options: { worker: { type: "string", multiple: true, default: [] } } });
const version = releaseVersion();
const common = {
  version,
  license: "MIT",
  repository: { type: "git", url: "git+https://github.com/rifty-labs/isotape.git" },
  homepage: "https://github.com/rifty-labs/isotape#readme",
  bugs: "https://github.com/rifty-labs/isotape/issues",
};

rmSync(DIST, { recursive: true, force: true });
mainPackage();
for (const argument of values.worker) {
  const [system, file] = argument.split("=", 2);
  if (system === undefined || file === undefined) throw new Error(`--worker <system>=<file>, not ${argument}`);
  platformPackage(system, resolve(file));
}

function mainPackage(): void {
  const { engines } = JSON.parse(readFileSync(join(CLIENT, "package.json"), "utf8"));
  const folder = join(DIST, "isotape");
  execFileSync(process.execPath, [tsc(), "-p", join(HERE, "tsconfig.client.json"), "--outDir", join(folder, "dist")], {
    stdio: "inherit",
  });
  copy(folder, ...DOCUMENTS);
  const commit = releaseCommit();
  for (const file of DOCUMENTS) {
    writeFileSync(join(folder, file), withLinksOutside(readFileSync(join(folder, file), "utf8"), file, DOCUMENTS, commit));
  }
  pack(folder, {
    name: "isotape",
    description: "Runs JavaScript you do not trust, in V8 isolates outside your service's process, with hard limits",
    keywords: ["sandbox", "untrusted code", "javascript", "v8", "isolate", "vm", "ai agent"],
    ...common,
    type: "module",
    exports: { ".": { types: "./dist/index.d.ts", default: "./dist/index.js" } },
    engines,
    // Exactly this version: client and worker of two versions do not fit.
    optionalDependencies: Object.fromEntries(Object.values(WORKER_PACKAGES).map(({ name }) => [name, version])),
  });
}

function platformPackage(system: string, file: string): void {
  const worker = WORKER_PACKAGES[system];
  if (worker === undefined) throw new Error(`There is no platform package for ${system}.`);
  // The worker of another system cannot be asked here. check-worker.ts did, where it was built.
  const said = system === `${process.platform}-${process.arch}` ? workerVersion(file) : version;
  if (said !== version) throw new Error(`${file} is version ${said}, and this release is ${version}.`);
  const [os, cpu] = system.split("-") as [string, string];
  const folder = join(DIST, worker.name.replace("@isotape/", ""));
  mkdirSync(folder, { recursive: true });
  copy(folder, "LICENSE");
  writeFileSync(join(folder, "THIRD-PARTY-NOTICES.txt"), thirdPartyNotices(system));
  copyFileSync(rustNotices(), join(folder, "rust-standard-library.html"));
  const program = join(folder, "isotape-worker");
  copyFileSync(file, program);
  chmodSync(program, 0o755);
  writeFileSync(
    join(folder, "README.md"),
    `# ${worker.name}\n\nThe worker process of [isotape](https://www.npmjs.com/package/isotape) for ${worker.system}.\n` +
      "Install `isotape`, which brings this package where it fits.\n\n" +
      "isotape has the MIT license. The worker also contains V8 and other code of others: THIRD-PARTY-NOTICES.txt and\n" +
      "rust-standard-library.html have their licences.\n",
  );
  pack(folder, {
    name: worker.name,
    description: `The worker process of isotape for ${worker.system}`,
    ...common,
    os: [os],
    cpu: [cpu],
    ...(os === "linux" ? { libc: ["glibc"] } : {}),
    // Yarn keeps packages in archives, and a program has to be a file.
    preferUnplugged: true,
  });
}

function copy(folder: string, ...files: string[]): void {
  for (const file of files) {
    mkdirSync(dirname(join(folder, file)), { recursive: true });
    cpSync(join(REPOSITORY, file), join(folder, file));
  }
}

function pack(folder: string, manifest: object): void {
  writeFileSync(join(folder, "package.json"), `${JSON.stringify(manifest, null, 2)}\n`);
  execFileSync("npm", ["pack", "--ignore-scripts", "--pack-destination", DIST], { cwd: folder, stdio: "inherit" });
}

function tsc(): string {
  return join(HERE, "node_modules/typescript/bin/tsc");
}
