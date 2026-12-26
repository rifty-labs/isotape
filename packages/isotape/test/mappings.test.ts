import assert from "node:assert/strict";
import fs from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { allowed, warningFor } from "../src/mappings.ts";
import { open } from "./open.ts";

test("a service whose tenants share processes hears once that Linux allows a process few mappings, and no other service does", (t) => {
  const read = fs.readFileSync;
  let looks = 0;
  t.mock.method(fs, "readFileSync", (...args: Parameters<typeof read>) => {
    if (args[0] !== "/proc/sys/vm/max_map_count") return read(...args);
    looks++;
    return "65530\n";
  });
  const warnings = t.mock.method(process, "emitWarning", () => {});
  syncBuiltinESMExports();
  t.after(() => {
    t.mock.restoreAll();
    syncBuiltinESMExports();
  });
  open(t);
  assert.deepEqual([looks, warnings.mock.callCount()], [0, 0]);
  for (let i = 0; i < 2; i++) open(t, { placement: "shared-process" });
  // Nothing of this is on other systems.
  const once = process.platform === "linux" ? 1 : 0;
  assert.deepEqual([looks, warnings.mock.callCount()], [once, once]);
  if (once === 0) return;
  assert.deepEqual(warnings.mock.calls[0]!.arguments as unknown[], [warningFor(65_530), { code: "ISOTAPE_FEW_MAPPINGS" }]);
});

test("the warning says how many mappings there are, or that nobody knows, and how to allow enough", () => {
  assert.equal(warningFor(1_048_576), undefined);
  assert.equal(warningFor(2_147_483_647), undefined);
  for (const [mappings, begin] of [
    [1_048_575, "Linux allows a process only 1048575 memory mappings here. "],
    ["EACCES: permission denied", "isotape does not know how many memory mappings Linux allows a process here (EACCES: permission denied). It may be too few. "],
  ] as const) {
    const warning = warningFor(mappings)!;
    assert.ok(warning.startsWith(begin), warning);
    assert.ok(warning.includes("`sysctl -w vm.max_map_count=1048576`"), warning);
  }
});

test("what is in the file is a number, or a reason", (t) => {
  const folder = fs.mkdtempSync(join(tmpdir(), "isotape-mappings-"));
  t.after(() => fs.rmSync(folder, { recursive: true }));
  const file = join(folder, "max_map_count");
  assert.match(allowed(file) as string, /^ENOENT/);
  for (const [text, expected] of [
    ["65530\n", 65_530],
    ["2147483647\n", 2_147_483_647],
    ...["", "\n", "65530 of them\n", "-1\n"].map((strange) => [strange, `${file} has no number in it`] as const),
  ] as const) {
    fs.writeFileSync(file, text);
    assert.equal(allowed(file), expected, JSON.stringify(text));
  }
});
