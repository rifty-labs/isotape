import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { faults, noticeFile, noticesInFiles, readV8Notices } from "../src/licences.ts";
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
    "// This copyright is only mentioned.\n",
  ]);
  assert.deepEqual(found, [
    `Copyright 2016 the V8 project authors.\n${bsd}`,
    `Copyright 2013 the V8 project authors.\n${bsd}`,
    `From PyTorch.\nCopyright (c) 2016 Facebook\n\n${bsd}`,
    "Copyright 2009 The Go Authors.\nlicense that can be found in the LICENSE file [1].",
    "Copyright 2024 Arm\nUnder the Apache License or:\nRedistributions of source code must retain it.",
  ]);
});

test("a new v8 crate: by number and not by date, no withdrawn one, no preview", () => {
  const release = (num: string, yanked = false) => ({ num, yanked, created_at: "2026-01-01T00:00:00Z" });
  assert.equal(newer("158.1.0", [release("152.3.0"), release("158.1.0")]), undefined);
  assert.equal(newer("158.1.0", [release("158.9.0"), release("158.10.0"), release("9.0.0")])?.num, "158.10.0");
  assert.equal(newer("158.1.0", [release("159.0.0", true), release("160.0.0-rc.1")]), undefined);
});
