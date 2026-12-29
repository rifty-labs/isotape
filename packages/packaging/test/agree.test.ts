// Facts that are written down in more than one place.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { globSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { OLDEST_NODE } from "../../isotape/src/node.ts";
import { versionInLock } from "../src/new-v8.ts";
import { hashesOfV8, sourceOfV8, v8InUse } from "../src/own-v8.ts";
import { releaseVersion, REPOSITORY } from "../src/version.ts";

const read = (file: string): string => readFileSync(join(REPOSITORY, file), "utf8");
const workflows = globSync(".github/workflows/*.yml", { cwd: REPOSITORY });

test("the version of a release comes from [workspace.package]", () => {
  assert.equal(releaseVersion('[workspace]\nversion = "9"\n[workspace.package]\nedition = "2024"\nversion = "1.2.3"\n[x]\n'), "1.2.3");
  assert.throws(() => releaseVersion('[package]\nversion = "1.2.3"\n'), /no version/);
  // No preview such as 1.2.3-beta.1: npm refuses it without `--tag`, and release.yml gives none.
  assert.match(releaseVersion(), /^\d+\.\d+\.\d+$/);
});

const LINUX = "x86_64-unknown-linux-gnu";
const MACOS = "aarch64-apple-darwin";

test("every build and every test takes the V8 of the one release that .cargo names", () => {
  const settings = read(".cargo/config.toml");
  const { tag, version } = v8InUse();
  assert.equal(tag.replace(/-\d+$/, ""), `v8-${version}`);
  const hash = (library: string, target: string) => hashesOfV8().get(`${library}_release_${target}.a.gz`) ?? assert.fail(library + target);
  const [linux, macos] = [LINUX, MACOS].map((target) => hash("librusty_v8_ptrcomp", target));
  const plain = hash("librusty_v8", LINUX);
  // Each hash in the workflows, in its order.
  const pinned = (file: string) => [...read(`.github/workflows/${file}`).matchAll(/(?:RUSTY_V8_ARCHIVE_SHA256|v8): (.+)$/gm)].map(([, value]) => value);
  assert.deepEqual(pinned("ci.yml"), [linux, plain]);
  assert.deepEqual(pinned("macos.yml"), [macos]);
  assert.deepEqual(pinned("macos-node.yml"), [macos]);
  assert.deepEqual(pinned("packaging.yml"), [linux, macos, "${{ matrix.v8 }}"]);
  // The build script of the `v8` crate would take any other server, or the crate's own V8, without a word if these were gone.
  assert.match(settings, /^RUSTY_V8_MIRROR = "https:\/\/github\.com\/rifty-labs\/isotape\/releases\/download"$/m);
  assert.match(settings, /^RUSTY_V8_SRC_BINDING_PATH = \{ value = "\.cargo\/v8\/src_binding\.rs", relative = true \}$/m);
});

test("the bindings are those of that release", () => {
  for (const target of [LINUX, MACOS]) {
    const here = createHash("sha256").update(read(`.cargo/v8/src_binding_${target}.rs`)).digest("hex");
    for (const kind of ["", "_ptrcomp"]) assert.equal(hashesOfV8().get(`src_binding${kind}_release_${target}.rs`), here, kind + target);
  }
});

test("our V8 was built with the sources of the `v8` crate we use", () => {
  // Another crate has other C++ around V8, and the two would not fit.
  assert.equal(v8InUse().crate, versionInLock());
});

test("source.env is about the V8 in use, or already about the next one", () => {
  const { tag, crate } = v8InUse();
  const fits = (source?: string) => sourceOfV8("TAG", source) !== tag || sourceOfV8("CRATE", source) === crate;
  assert.ok(fits());
  // The release is made from `main` only, so the next one is in there before anything takes it: docs/v8-bump.md.
  assert.ok(fits("CRATE=1.2.3\nTAG=v8-99.0.0.1\n"));
  assert.ok(!fits(`CRATE=1.2.3\nTAG=${tag}\n`));
});

test("the oldest Node is the one CI runs and the documents name", () => {
  const oldest = /"node": "\^([\d.]+) /.exec(read("packages/isotape/package.json"))?.[1];
  assert.ok(oldest !== undefined);
  assert.equal(JSON.parse(read("packages/isotape/package.json")).engines.node, `^${OLDEST_NODE[0]} || >=${OLDEST_NODE[1]}`);
  assert.ok(read("bench/src/driver.rs").includes(`const OLDEST_NODE: [&str; 2] = ["${OLDEST_NODE.join('", "')}"];`));
  // The last job of release.yml takes a newer one, for its npm.
  for (const file of workflows.filter((name) => !name.endsWith("release.yml"))) {
    for (const [, version] of read(file).matchAll(/node-version: (\S+)/g)) assert.equal(version, oldest, file);
  }
  for (const file of ["README.md", "docs/api.md", "packages/packaging/clean/run.sh"]) assert.ok(read(file).includes(oldest), file);
});

test("CI tests the old C library in the image that the packages are built in", () => {
  const job = /^  old-c-library:\n(?:(?: {3,}.*)?\n)*/m.exec(read(".github/workflows/ci.yml"))?.[0] ?? "";
  const build = read("packages/packaging/linux/build.sh");
  // Lines that set it, and not comments. Each has one, and gives it to Docker.
  const images = [...job.matchAll(/^ +IMAGE: (.+)$/gm), ...build.matchAll(/^IMAGE=(.+)$/gm)].map(([, image]) => image!);
  assert.equal(images.length, 2);
  assert.match(images[0]!, /@sha256:[0-9a-f]{64}$/);
  assert.equal(images[0], images[1]);
  for (const text of [job, build]) assert.match(text, /docker run (?:.*\\\n)+ +"\$IMAGE" /);
});

test("a pull request builds the packages once, for all the paths that build them on main", () => {
  const paths = (file: string) => {
    const list = /^    paths:\n(?:      - .*\n)+/m.exec(read(`.github/workflows/${file}`))?.[0] ?? assert.fail(file);
    return [...list.matchAll(/- "([^"]+)"/g)].map(([, path]) => path);
  };
  const packaging = read(".github/workflows/packaging.yml");
  assert.doesNotMatch(packaging, /^  pull_request:/m);
  assert.match(packaging, /^  push:\n    branches: \[main\]\n    paths:/m);
  const release = read(".github/workflows/release.yml");
  assert.match(release, /^  workflow_dispatch:\n  pull_request:/m);
  assert.equal(release.match(/uses: \.\/\.github\/workflows\/packaging\.yml/g)?.length, 1);
  assert.deepEqual(paths("release.yml").sort(), [...paths("packaging.yml"), ".github/workflows/release.yml"].sort());
  // A missing output must never turn off the release checks. Manual runs always keep them.
  assert.ok(packaging.includes("skip-release-checks: ${{ steps.changes.outputs.skip }}"));
  assert.ok(packaging.includes("value: ${{ jobs.pack.outputs.skip-release-checks }}"));
  assert.match(release, /^  dry-run:\n    needs: packages\n    if: github\.event_name != 'pull_request' \|\| needs\.packages\.outputs\.skip-release-checks != 'yes'$/m);
});

test("release checks follow the pull request from its merge base, even if main made the same change", (t) => {
  const workflow = read(".github/workflows/packaging.yml");
  const script = /- id: changes\n +if: github.event_name == 'pull_request'\n +run: \|\n((?: {10}.*\n)+)/.exec(workflow)?.[1]
    ?? assert.fail("missing changes step");
  const dir = mkdtempSync(join(tmpdir(), "isotape-"));
  t.after(() => rmSync(dir, { recursive: true }));
  const cwd = join(dir, "repo");
  mkdirSync(cwd);
  const git = (...args: string[]) => execFileSync("git", args, { cwd, encoding: "utf8", stdio: "pipe" }).trim();
  function commit(file: string) {
    mkdirSync(dirname(join(cwd, file)), { recursive: true });
    writeFileSync(join(cwd, file), "change\n");
    git("add", file);
    git("commit", "-m", file);
  }
  function skip(repo: string) {
    const output = join(dir, "output");
    writeFileSync(output, "");
    execFileSync("bash", ["-eo", "pipefail", "-c", script], { cwd: repo, stdio: "pipe", env: { ...process.env, GITHUB_OUTPUT: output } });
    return readFileSync(output, "utf8").trim();
  }
  git("init", "-b", "main");
  git("config", "user.name", "Test");
  git("config", "user.email", "test@example.com");
  git("config", "commit.gpgsign", "false");
  commit("README.md");
  const fork = git("rev-parse", "HEAD");
  const source = "packages/packaging/src/pack.ts";
  commit(source);
  const tests = "packages/packaging/test/agree.test.ts";
  for (const file of [tests, ".github/workflows/release.yml", ".github/workflows/packaging.yml", "packages/packaging/notices/LICENSE.txt", source]) {
    git("switch", "--detach", fork);
    if (file === source) commit("Cargo.toml"); // The same edit as main, in a distinct commit.
    commit(file);
    const head = git("rev-parse", "HEAD");
    git("switch", "main");
    git("merge", "--no-ff", "--no-edit", head);
    assert.equal(skip(cwd), file === tests ? "skip=yes" : "", file);
  }
  // Both parents are available, but their common ancestor is missing.
  const shallow = join(dir, "shallow");
  git("clone", "--no-local", "--depth=2", cwd, shallow);
  assert.equal(skip(shallow), "");
});
