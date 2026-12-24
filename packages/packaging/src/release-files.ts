// Looks at the tarballs in `dist/` as the last one before npm, and writes beside them what goes with a release:
// SHA256SUMS and a list of what is in each worker. Publishes nothing. Prints the tarballs in the order in which they have
// to go out.
//
//   node src/release-files.ts [--to-publish]
//
// With --to-publish the version must be one that may be published.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { WORKER_PACKAGES } from "../../isotape/src/binary.ts";
import { sbom } from "./sbom.ts";
import { releaseVersion, REPOSITORY } from "./version.ts";

const DIST = join(REPOSITORY, "packages/packaging/dist");
const version = releaseVersion();
const platforms = Object.values(WORKER_PACKAGES).map(({ name }) => name);
const tarball = (name: string): string => `${name.replace("@", "").replace("/", "-")}-${version}.tgz`;
// The main package last: whoever installs it then finds the others. Yarn fails if only one of them is missing.
const order = [...platforms, "isotape"];

const wrong: string[] = [];
const extra = readdirSync(DIST).filter((file) => file.endsWith(".tgz") && !order.map(tarball).includes(file));
if (extra.length > 0) wrong.push(`dist/ has more than this release: ${extra.join(", ")}`);
for (const name of order) {
  const file = join(DIST, tarball(name));
  if (!existsSync(file)) {
    wrong.push(`${tarball(name)} is missing`);
    continue;
  }
  const read = (path: string): string => execFileSync("tar", ["-xzOf", file, `package/${path}`], { encoding: "utf8", maxBuffer: 2 ** 28 });
  const manifest = JSON.parse(read("package.json"));
  if (manifest.name !== name || manifest.version !== version) wrong.push(`${file} is ${manifest.name} ${manifest.version}`);
  if (manifest.scripts !== undefined) wrong.push(`${name} has scripts`);
  if (name === "isotape") {
    const expected = JSON.stringify(Object.fromEntries(platforms.map((platform) => [platform, version])));
    if (JSON.stringify(manifest.optionalDependencies) !== expected) wrong.push("isotape does not name each worker of its own version");
    if (manifest.dependencies !== undefined) wrong.push("isotape has dependencies, and their licences are in no notice");
  } else if (!read("THIRD-PARTY-NOTICES.txt").includes("ICU")) wrong.push(`${name} has no notices`);
}
if (process.argv.includes("--to-publish") && version === "0.0.0") wrong.push("0.0.0 is no release: set the version in Cargo.toml");
if (wrong.length > 0) throw new Error(wrong.join("\n"));

const files = order.map(tarball);
for (const [system, { name }] of Object.entries(WORKER_PACKAGES)) {
  const file = `${tarball(name).replace(/\.tgz$/, "")}.cdx.json`;
  writeFileSync(join(DIST, file), `${JSON.stringify(sbom(system, version), null, 2)}\n`);
  files.push(file);
}
const sum = (file: string): string => createHash("sha256").update(readFileSync(join(DIST, file))).digest("hex");
writeFileSync(join(DIST, "SHA256SUMS"), files.map((file) => `${sum(file)}  ${file}\n`).join(""));
console.log(order.map(tarball).join("\n"));
