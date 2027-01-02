import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { WORKER_PACKAGES } from "../../isotape/src/binary.ts";
import { DOCUMENTS as PACKED, withLinksOutside } from "../src/links.ts";
import { faultsOfPackage } from "../src/release-files.ts";
import { versionOfV8 } from "../src/sbom.ts";
import { faultsOfVersions, REPOSITORY } from "../src/version.ts";

const WORKER = "@isotape/linux-x64-gnu";
const COMMIT = "c7c9af8600000000000000000000000000000000";
const NOTICES = { "THIRD-PARTY-NOTICES.txt": "V8 and ICU", "rust-standard-library.html": "Rust" };
const DOCUMENTS = { "README.md": "[a](#install)", LICENSE: "MIT", "docs/api.md": "[a](#limits)", "docs/memory.md": "[a](api.md)", "docs/neighbours.md": "[a](memory.md)" };
const main = {
  name: "isotape",
  version: "1.2.3",
  optionalDependencies: { "@isotape/linux-x64-gnu": "1.2.3", "@isotape/darwin-arm64": "1.2.3" },
};
const worker = { name: WORKER, version: "1.2.3" };

function faults(name: string, manifest: object, files: Readonly<Record<string, string>> = {}): string {
  const all: Readonly<Record<string, string>> = { ...files, "package.json": JSON.stringify(manifest) };
  return faultsOfPackage(name, "1.2.3", (path) => all[path], NOTICES, COMMIT).join("\n");
}

test("a package that fits has no faults", () => {
  assert.equal(faults("isotape", main, DOCUMENTS), "");
  assert.equal(faults(WORKER, worker, NOTICES), "");
});

const RAW = "https://raw.githubusercontent.com/rifty-labs/isotape";

test("the documents we pack pass the release check and the README shows the logo of this commit", () => {
  const files = Object.fromEntries(PACKED.map((file) => {
    const text = readFileSync(join(REPOSITORY, file), "utf8");
    return [file, withLinksOutside(text, file, PACKED, COMMIT)];
  }));
  assert.equal(faults("isotape", main, files), "");
  assert.ok(existsSync(join(REPOSITORY, "docs/isotape.png")));
  assert.ok(files["README.md"].includes(`<img src="${RAW}/${COMMIT}/docs/isotape.png"`));
});

test("only the exact raw logo at the build commit passes the release check", () => {
  for (const path of [
    "main/docs/isotape.png", "9b7c1e49/docs/isotape.png", `${COMMIT}0/docs/isotape.png`,
    `${COMMIT}/docs/isotape.png.old`, `${COMMIT}/GOAL.md`, "issues/docs/isotape.png", "releases/latest/GOAL.md",
  ]) {
    const url = `${RAW}/${path}`;
    const files = { ...DOCUMENTS, "README.md": `<img src="${url}">` };
    assert.ok(faults("isotape", main, files).includes(url), url);
  }
});

test("no package of a release has scripts or a dependency that nobody named, and each is of its version", () => {
  for (const [name, manifest, files] of [["isotape", main, DOCUMENTS], [WORKER, worker, NOTICES]] as const) {
    // npm installs peers too.
    for (const field of ["dependencies", "peerDependencies", "bundleDependencies", "bundledDependencies"]) {
      assert.match(faults(name, { ...manifest, [field]: { other: "1.0.0" } }, files), new RegExp(`has ${field}`));
    }
    assert.match(faults(name, { ...manifest, optionalDependencies: { other: "1.0.0" } }, files), /optionalDependencies/);
    assert.match(faults(name, { ...manifest, scripts: { install: "x" } }, files), /has scripts/);
    assert.match(faults(name, { ...manifest, version: "1.2.4" }, files), /1\.2\.4/);
  }
});

test("a platform package without one of its two notices, or with others, is no release", () => {
  for (const file of Object.keys(NOTICES)) {
    const { [file as keyof typeof NOTICES]: _, ...rest } = NOTICES;
    assert.ok(faults(WORKER, worker, rest).includes(file));
    assert.ok(faults(WORKER, worker, { ...NOTICES, [file]: "ICU" }).includes(file));
  }
});

test("the main package has its documents, and no link in them leads to a file that is only in the repository", () => {
  for (const file of Object.keys(DOCUMENTS)) {
    const { [file as keyof typeof DOCUMENTS]: _, ...rest } = DOCUMENTS;
    assert.equal(faults("isotape", main, rest), `isotape has no ${file}`);
  }
  const linked = { ...DOCUMENTS, "docs/api.md": "[a](../SECURITY.md)" };
  assert.equal(faults("isotape", main, linked), "docs/api.md of isotape has a link that leads nowhere, or to another version");
  const relative = { ...DOCUMENTS, "README.md": "[a](docs/api.md)" };
  assert.equal(faults("isotape", main, relative), "README.md of isotape has a link that leads nowhere, or to another version");
});

test("no document of a release links to this repository as it is on main, or in another commit", () => {
  const github = "https://github.com/rifty-labs/isotape";
  const withLink = (link: string) => faults("isotape", main, { ...DOCUMENTS, "docs/memory.md": `[a](${link})` });
  const wrong = (link: string) => `docs/memory.md of isotape links to ${link}, and the package is made from ${COMMIT}`;
  for (const place of [
    "blob/main/GOAL.md", "tree/main/bench", "blame/main/GOAL.md", "blob/main/SECURITY.md5",
    "blob/9b7c1e49/GOAL.md", `blob/${COMMIT}0/GOAL.md`, "issues-old/GOAL.md",
  ]) {
    assert.equal(withLink(`${github}/${place}`), wrong(`${github}/${place}`));
  }
  const raw = "https://raw.githubusercontent.com/rifty-labs/isotape/main/GOAL.md";
  assert.equal(withLink(raw), wrong(raw));
  for (const right of [
    `blob/${COMMIT}/GOAL.md#v8`, "blob/main/SECURITY.md#report-a-hole", "issues/101", "issues?q=v8", "pull/1", "releases", "security", "",
  ]) assert.equal(withLink(`${github}/${right}`), "");
});

test("the list of what is in a worker names V8 by its own version, which programs that know its holes look for", () => {
  const header = "#define V8_MAJOR_VERSION 15\n#define V8_MINOR_VERSION 8\n#define V8_BUILD_NUMBER 62\n#define V8_PATCH_LEVEL 23\n";
  assert.equal(versionOfV8(header), "15.8.62.23");
  // V8 and its tags leave out a 0 at the end, and only there.
  assert.equal(versionOfV8(header.replace("LEVEL 23", "LEVEL 0")), "15.8.62");
  assert.equal(versionOfV8(header.replace("NUMBER 62", "NUMBER 0")), "15.8.0.23");
  assert.throws(() => versionOfV8("#define V8_MAJOR_VERSION 15\n"), /V8_MINOR_VERSION/);
});

test("a worker with another V8 than the list of its contents names does not go out", () => {
  const said = "isotape-worker 1.2.3 (V8 15.8.62.23-rusty)";
  assert.deepEqual(faultsOfVersions(said, "1.2.3", "15.8.62.23"), []);
  assert.match(faultsOfVersions(said, "1.2.4", "15.8.62.23").join(), /Cargo\.toml has version 1\.2\.4/);
  // In a trial only the archive of V8 was another one. Its number was in the worker, the old one in the list, and CI was green.
  for (const listed of ["15.8.62.112", "15.8.62.2"]) {
    assert.match(faultsOfVersions(said, "1.2.3", listed).join(), /the list of its contents has V8 15/, listed);
  }
  assert.match(faultsOfVersions(said, "1.2.3", undefined).join(), /the list of its contents has no V8/);
  // Only the whole answer counts.
  for (const other of ["isotape-worker 1.2.3", said.slice(0, -1), `${said}\n${said}`, `${said} and more`, `an ${said}`]) {
    assert.equal(faultsOfVersions(other, "1.2.3", "15.8.62.23").length, 2, other);
  }
});

const system = `${process.platform}-${process.arch}`;
test("check-worker.ts asks the program itself for its V8", { skip: system in WORKER_PACKAGES ? false : `no worker for ${system}` }, () => {
  // Node is a real program for this system, and no worker.
  const check = spawnSync(process.execPath, [join(REPOSITORY, "packages/packaging/src/check-worker.ts"), system, process.execPath], {
    encoding: "utf8",
  });
  assert.equal(check.status, 1, check.stderr);
  assert.ok(check.stderr.includes(`it says "${process.version}", and the list of its contents has V8 `), check.stderr);
});
