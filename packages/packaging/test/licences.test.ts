import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { faults, noticeFile, readV8Notices } from "../src/licences.ts";
import { newer, versionInLock } from "../src/new-v8.ts";
import { REPOSITORY } from "../src/version.ts";

const notices = { version: "1.0.0", inside: [{ name: "A", folders: ["third_party/a"], licence: "MIT", texts: [] }], outside: { "third_party/b": "tests" } };

test("a library of V8 that nobody has looked at stops the packing, and so does another version", () => {
  assert.deepEqual(faults(notices, "1.0.0", ["third_party/a", "third_party/b"]), []);
  assert.match(faults(notices, "1.0.0", ["third_party/a", "third_party/b", "third_party/c"]).join(), /does not know third_party\/c/);
  assert.match(faults(notices, "1.0.0", ["third_party/b"]).join(), /no third_party\/a any more/);
  assert.match(faults(notices, "1.0.1", ["third_party/a", "third_party/b"]).join(), /about v8 1\.0\.0, and the worker has 1\.0\.1/);
});

test("the notices are about the V8 of Cargo.lock, and each text is there", () => {
  const { version, inside } = readV8Notices();
  assert.equal(version, versionInLock());
  for (const { name, texts } of inside) {
    assert.ok(texts.length > 0, name);
    for (const text of texts) assert.ok(existsSync(join(REPOSITORY, "packages/packaging/notices", noticeFile(text))), text);
  }
});

test("code of others in V8's own files, which have no folder of their own, is named too", () => {
  const texts = readV8Notices().inside.flatMap(({ texts }) => texts);
  const all = texts.map((text) => readFileSync(join(REPOSITORY, "packages/packaging/notices", noticeFile(text)), "utf8")).join();
  for (const holder of ["Radford M. Neal", "The Go Authors", "Dart project authors", "Deepmind Technologies", "2010-2011 Google", "2008 Apple"]) {
    assert.ok(all.includes(holder), holder);
  }
});

test("a new v8 crate: by number and not by date, no withdrawn one, no preview", () => {
  const release = (num: string, yanked = false) => ({ num, yanked, created_at: "2026-01-01T00:00:00Z" });
  assert.equal(newer("158.1.0", [release("152.3.0"), release("158.1.0")]), undefined);
  assert.equal(newer("158.1.0", [release("158.9.0"), release("158.10.0"), release("9.0.0")])?.num, "158.10.0");
  assert.equal(newer("158.1.0", [release("159.0.0", true), release("160.0.0-rc.1")]), undefined);
});
