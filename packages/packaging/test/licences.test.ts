import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { faults, noticeFile, noticesInFiles, readV8Notices, thirdPartyNotices } from "../src/licences.ts";
import { ahead, newer, standstill, v8InReadme, versionInLock } from "../src/new-v8.ts";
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

test("the notices in the middle of source files are found: each once, with the years it has, wherever it stands", () => {
  const bsd = "Redistribution and use in source and binary forms are permitted.";
  const found = noticesInFiles([
    `// Copyright 2016 the V8 project authors.\n// ${bsd}\n\n#include "a.h"\n// No notice.\n`,
    `// Copyright 2016 the V8 project authors.\n//  ${bsd}\n\nint b;\n`,
    `// Copyright 2013 the V8 project authors.\n// ${bsd}\n`,
    `int c;\n/* From PyTorch.\n * Copyright (c) 2016 Facebook\n *\n * ${bsd}\n */\nint d;\n`,
    "// Copyright 2009 The Go Authors.\n// license that can be found in the LICENSE file [1].\n",
    "// Copyright 2013 Google\n// Licensed under the Apache License, Version 2.0\n",
    "// Copyright 2024 Arm\n// Under the Apache License or:\n// Redistributions of source code must retain it.\n",
    "// Copyright 2026 Python\r\n// All Rights Reserved\r\n\r\n// This file sorts.\r\n",
    "// This copyright is only mentioned.\n",
  ]);
  assert.deepEqual(found, [
    `Copyright 2016 the V8 project authors.\n${bsd}`,
    `Copyright 2013 the V8 project authors.\n${bsd}`,
    `From PyTorch.\nCopyright (c) 2016 Facebook\n\n${bsd}`,
    "Copyright 2009 The Go Authors.\nlicense that can be found in the LICENSE file [1].",
    "Copyright 2024 Arm\nUnder the Apache License or:\nRedistributions of source code must retain it.",
    "Copyright 2026 Python\nAll Rights Reserved",
  ]);
});

test("a new v8 crate: by number and not by date, no withdrawn one, no preview", () => {
  const release = (num: string, yanked = false) => ({ num, yanked, created_at: "2026-01-01T00:00:00Z" });
  assert.equal(newer("158.1.0", [release("152.3.0"), release("158.1.0")]), undefined);
  assert.equal(newer("158.1.0", [release("158.9.0"), release("158.10.0"), release("9.0.0")])?.num, "158.10.0");
  assert.equal(newer("158.1.0", [release("159.0.0", true), release("160.0.0-rc.1")]), undefined);
});

test("a V8 that stands still is noticed, also when new crates come out with the same one", async () => {
  // From crates.io, 2026.
  const crates: Readonly<Record<string, readonly [date: string, v8: string]>> = {
    "152.2.0": ["2026-08-20T18:00:00Z", "15.2.124.1"],
    "152.1.0": ["2026-08-08T00:00:00Z", "15.2.124.1"],
    "152.0.0": ["2026-08-01T14:00:00Z", "15.2.124.1"],
    "150.4.0": ["2026-07-26T00:00:00Z", "15.0.245.2"],
  };
  const releases = Object.entries(crates).map(([num, [created_at]]) => ({ num, yanked: false, created_at }));
  const on = (day: string) => standstill(releases, async (num) => crates[num]![1], new Date(`${day}T12:00:00Z`));
  assert.equal(await on("2026-08-31"), undefined);
  // The newest crate is 13 days old, its V8 is not.
  assert.deepEqual(await on("2026-09-02"), { v8: "15.2.124.1", since: "2026-08-01" });
  // More than 30 days, to the millisecond.
  const at = (time: string) => standstill(releases, async (num) => crates[num]![1], new Date(time));
  assert.equal(await at("2026-08-31T14:00:00.000Z"), undefined);
  assert.ok(await at("2026-08-31T14:00:00.001Z"));
  const broken = [{ num: "152.0.0", yanked: false, created_at: "soon" }];
  await assert.rejects(standstill(broken, async () => "15.2.124.1", new Date()), /v8 152\.0\.0 the date "soon"/);
});

test("a number of V8 that is broken is an error, and not the part of it that can be read", () => {
  for (const number of ["15.8.62.23", "15.8.62"]) assert.equal(v8InReadme("158.1.0", `<h1>V8</h1>\n<p>V8 Version: ${number}</p>\n`), number);
  for (const number of ["15.8.62.bad", "15.8.62.23.1", "15.8.62.", "15.8", ""]) {
    assert.throws(() => v8InReadme("158.1.0", `<p>V8 Version: ${number}</p>`), /README of v8 158\.1\.0/, number);
  }
});

test("the branch we build our V8 from is ahead by number, and another line in it is an error", () => {
  const header = (patch: number, minor = 8) =>
    `#define V8_MAJOR_VERSION 15\n#define V8_MINOR_VERSION ${minor}\n#define V8_BUILD_NUMBER 62\n#define V8_PATCH_LEVEL ${patch}\n`;
  assert.equal(ahead("15.8.62.113", header(113)), undefined);
  assert.equal(ahead("15.8.62.99", header(113)), "15.8.62.113");
  assert.equal(ahead("15.8.62.113", header(99)), undefined);
  // V8 leaves out a last number of 0.
  assert.equal(ahead("15.8.62", header(1)), "15.8.62.1");
  assert.equal(ahead("15.8.62.1", header(0)), undefined);
  assert.throws(() => ahead("15.8.62.113", header(1, 9)), /15\.8-lkgr-denoland has V8 15\.9\.62\.1/);
  assert.throws(() => ahead("15.8.62.113", "404"), /no V8_MAJOR_VERSION/);
});

// With the real sources: each of these was missing once. release-files.ts cannot see that, it makes the same text again.
test("the notices of a worker have those that stand in single files", () => {
  const text = thirdPartyNotices("linux-x64");
  for (const [place, line] of [
    ["the bindings", "Copyright 2019-2026 the Deno authors."],
    ["a file of V8 with terms of its own", "Copyright 2016 the V8 project authors. All rights reserved.\nRedistribution"],
    ["the assembler for arm64", "Copyright 2013 the V8 project authors. All rights reserved.\n\nRedistribution"],
    ["the inspector", "Copyright (C) 2012 Google Inc."],
    ["Math.sumPrecise", "Copyright 2015, 2018, 2021 Radford M. Neal"],
    ["BigInt", "Copyright (c) 2014 the Dart project authors."],
    ["the sort, with its terms elsewhere", "2024, 2025, 2026 Python Software Foundation"],
    ["simdutf", "Deepmind Technologies"],
    ["libm, a crate", "Copyright (c) 2005 David Schultz <das@FreeBSD.ORG>"],
  ] as const) {
    assert.ok(text.includes(line), place);
  }
});
