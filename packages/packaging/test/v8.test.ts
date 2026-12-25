// What the scripts that build V8 refuse. Real builds agree, so no run of v8.yml shows that.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { appendFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { REPOSITORY } from "../src/version.ts";

const work = mkdtempSync(join(tmpdir(), "isotape-v8-"));
after(() => rmSync(work, { recursive: true }));

const systems = { linux: "x86_64-unknown-linux-gnu", macos: "aarch64-apple-darwin" };

/** What release-files.sh says to eight builds after `change`. Small files stand in for theirs: it only compares them. */
function said(change: (builds: string) => void): string {
  const folder = mkdtempSync(join(work, "run-"));
  const builds = join(folder, "built");
  for (const twin of ["a", "b"]) {
    for (const [system, target] of Object.entries(systems)) {
      for (const [kind, name] of [["ptrcomp", "_ptrcomp_release"], ["plain", "_release"]]) {
        const build = join(builds, `v8-${system}-${kind}-${twin}`);
        mkdirSync(build, { recursive: true });
        for (const [file, end] of [["args", "gn"], ["librusty_v8", "a.gz"], ["sources", "txt"], ["src_binding", "rs"]]) {
          writeFileSync(join(build, `${file}${name}_${target}.${end}`), `${file} ${kind} ${system}`);
        }
      }
    }
  }
  change(builds);
  // Git may use no network, so it stops where the script gets V8's sources: after all comparisons.
  const env = { ...process.env, GIT_ALLOW_PROTOCOL: "none", GITHUB_OUTPUT: "" };
  const script = join(REPOSITORY, "packages/packaging/v8/release-files.sh");
  const { status, stdout, stderr } = spawnSync("bash", [script, builds, join(folder, "release")], { encoding: "utf8", env });
  assert.notEqual(status, 0);
  return stdout + stderr;
}

const WENT_ON = /transport 'https' not allowed/;
const archive = "librusty_v8_ptrcomp_release_x86_64-unknown-linux-gnu.a.gz";

test("eight builds that agree get past the comparison", () => {
  assert.match(said(() => {}), WENT_ON);
});

test("a build and its twin that differ are no release", () => {
  const refused = (words: RegExp, change: (builds: string) => void) => {
    const answer = said(change);
    assert.match(answer, words);
    assert.doesNotMatch(answer, WENT_ON);
  };
  refused(/^diff -r .*v8-linux-ptrcomp-b/m, (builds) => appendFileSync(join(builds, "v8-linux-ptrcomp-b", archive), "x"));
  refused(/Only in .*v8-linux-ptrcomp-a/, (builds) => rmSync(join(builds, "v8-linux-ptrcomp-b", archive)));
  refused(/Only in .*v8-linux-ptrcomp-b/, (builds) => writeFileSync(join(builds, "v8-linux-ptrcomp-b", "more"), ""));
  refused(/v8-macos-plain-b/, (builds) => rmSync(join(builds, "v8-macos-plain-b"), { recursive: true }));
  refused(/librusty_v8_release_aarch64-apple-darwin/, (builds) => {
    for (const twin of ["a", "b"]) rmSync(join(builds, `v8-macos-plain-${twin}`), { recursive: true });
  });
  // Both twins.
  refused(new RegExp(archive), (builds) => {
    for (const twin of ["a", "b"]) rmSync(join(builds, `v8-linux-ptrcomp-${twin}`, archive));
  });
  refused(/more/, (builds) => {
    for (const twin of ["a", "b"]) writeFileSync(join(builds, `v8-linux-ptrcomp-${twin}`, "more"), "");
  });
  refused(new RegExp(`two builds .*${archive}`), (builds) => {
    for (const twin of ["a", "b"]) writeFileSync(join(builds, `v8-linux-plain-${twin}`, archive), "of another build");
  });
});
