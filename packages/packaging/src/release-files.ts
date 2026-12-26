// Looks at the tarballs in `dist/` as the last one before npm, and writes beside them what goes with a release:
// a list of what is in each worker, ORDER with the tarballs in the order in which they have to go out, and SHA256SUMS of
// all these. Publishes nothing.
//
//   node src/release-files.ts
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { WORKER_PACKAGES } from "../../isotape/src/binary.ts";
import { rustNotices, thirdPartyNotices } from "./licences.ts";
import { DOCUMENTS, linksToOtherCommits, withLinksOutside } from "./links.ts";
import { sbom } from "./sbom.ts";
import { releaseCommit, releaseVersion, REPOSITORY } from "./version.ts";

const DIST = join(REPOSITORY, "packages/packaging/dist");
const platforms = Object.values(WORKER_PACKAGES).map(({ name }) => name);

/** What is wrong with one package, made from `commit`. `read` gives a file of it, `notices` are those a platform package must have. */
export function faultsOfPackage(
  name: string,
  version: string,
  read: (path: string) => string | undefined,
  notices: Readonly<Record<string, string>>,
  commit: string,
): string[] {
  const wrong: string[] = [];
  const manifest = JSON.parse(read("package.json") ?? "{}");
  if (manifest.name !== name || manifest.version !== version) wrong.push(`${name} ${version} is ${manifest.name} ${manifest.version}`);
  // npm installs peers too.
  for (const field of ["scripts", "dependencies", "peerDependencies", "bundleDependencies", "bundledDependencies"]) {
    if (manifest[field] !== undefined) wrong.push(`${name} has ${field}`);
  }
  const main = name === "isotape";
  const expected = main ? Object.fromEntries(platforms.map((platform) => [platform, version])) : undefined;
  if (JSON.stringify(manifest.optionalDependencies) !== JSON.stringify(expected)) {
    wrong.push(`the optionalDependencies of ${name} are not ${main ? "each worker in its own version" : "empty"}`);
  }
  if (main) {
    for (const file of DOCUMENTS) {
      const text = read(file);
      if (text === undefined) {
        wrong.push(`${name} has no ${file}`);
        continue;
      }
      if (withLinksOutside(text, file, DOCUMENTS, commit) !== text) wrong.push(`${file} of ${name} has a link that leads nowhere, or to another version`);
      for (const link of linksToOtherCommits(text, commit)) wrong.push(`${file} of ${name} links to ${link}, and the package is made from ${commit}`);
    }
  } else {
    for (const [file, text] of Object.entries(notices)) if (read(file) !== text) wrong.push(`${name} has no ${file}, or an old one`);
  }
  return wrong;
}

if (import.meta.main) {
  const version = releaseVersion();
  const commit = releaseCommit();
  const tarball = (name: string): string => `${name.replace("@", "").replace("/", "-")}-${version}.tgz`;
  // The main package last: whoever installs it then finds the others. Yarn fails if only one of them is missing.
  const order = [...platforms, "isotape"].map(tarball);

  const wrong: string[] = [];
  const extra = readdirSync(DIST).filter((file) => file.endsWith(".tgz") && !order.includes(file));
  if (extra.length > 0) wrong.push(`dist/ has more than this release: ${extra.join(", ")}`);
  const look = (name: string, notices: Readonly<Record<string, string>>): void => {
    const file = join(DIST, tarball(name));
    if (!existsSync(file)) return void wrong.push(`${tarball(name)} is missing`);
    const tar = (...args: string[]): string => execFileSync("tar", [...args], { encoding: "utf8", maxBuffer: 2 ** 28 });
    const files = tar("-tzf", file).split("\n");
    const read = (path: string) => (files.includes(`package/${path}`) ? tar("-xzOf", file, `package/${path}`) : undefined);
    wrong.push(...faultsOfPackage(name, version, read, notices, commit));
  };
  look("isotape", {});
  for (const [system, { name }] of Object.entries(WORKER_PACKAGES)) {
    look(name, {
      "THIRD-PARTY-NOTICES.txt": thirdPartyNotices(system),
      "rust-standard-library.html": readFileSync(rustNotices(), "utf8"),
    });
  }
  if (wrong.length > 0) throw new Error(wrong.join("\n"));

  writeFileSync(join(DIST, "ORDER"), order.map((file) => `${file}\n`).join(""));
  const files = [...order, "ORDER"];
  for (const [system, { name }] of Object.entries(WORKER_PACKAGES)) {
    const file = `${tarball(name).replace(/\.tgz$/, "")}.cdx.json`;
    writeFileSync(join(DIST, file), `${JSON.stringify(sbom(system, version), null, 2)}\n`);
    files.push(file);
  }
  const sum = (file: string): string => createHash("sha256").update(readFileSync(join(DIST, file))).digest("hex");
  writeFileSync(join(DIST, "SHA256SUMS"), files.map((file) => `${sum(file)}  ${file}\n`).join(""));
}
