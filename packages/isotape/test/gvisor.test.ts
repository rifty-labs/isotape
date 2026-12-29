// What a service hears where it runs, of gVisor. CI runs this in gVisor and, with all other tests, on Linux and macOS.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { release } from "node:os";
import { test } from "node:test";

const inGvisor = release().endsWith("-gvisor");

test("in gVisor, and only there, a service hears once what is missing, with or without memory groups, and its programs run", { timeout: 60_000 }, () => {
  // A service of its own: a warning comes once for each process.
  const service = `
    const { Isotape } = await import(${JSON.stringify(new URL("../src/index.ts", import.meta.url).href)});
    for (const options of [{}, { placement: "shared-process" }, { memoryGroups: { keepForServiceMiB: 512 } }]) {
      const isotape = new Isotape(options);
      console.log((await isotape.run({ tenant: "a", code: "export default 1" })).status);
      await isotape.close();
    }
  `;
  const { stdout, stderr } = spawnSync(process.execPath, ["--input-type=module", "-e", service], { encoding: "utf8" });
  assert.equal(stdout, "ok\nok\nok\n", stderr);
  const codes = [...stderr.matchAll(/\[(ISOTAPE_\w+)\]/g)].map(([, code]) => code);
  if (!inGvisor) return assert.ok(!codes.includes("ISOTAPE_IN_GVISOR"), stderr);
  // Nothing else: what isotape asks of this system succeeds, and one warning names all that it does not do.
  assert.deepEqual(codes, ["ISOTAPE_IN_GVISOR", "ISOTAPE_NO_MEMORY_GROUPS"], stderr);
  assert.match(stderr, /ISOTAPE_NO_MEMORY_GROUPS.* Why: this container runs in gVisor, /);
});
