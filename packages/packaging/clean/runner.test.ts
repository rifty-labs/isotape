// The same without a container, for the systems that have none: on a runner of CI.
//
//   PACKED=<folder with the tarballs> EXPECT=<runs|refuses> node --test clean/runner.test.ts
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { after, before, test } from "node:test";
import { MANAGERS, newProject } from "./managers.ts";
import { firstExample, openRegistry, type Registry } from "./registry.ts";
import { TRY } from "./try.ts";

let registry: Registry;
before(async () => void (registry = await openRegistry()));
after(() => registry.close());

const system = `${process.platform}-${process.arch}`;
const expected = process.env["EXPECT"];

test(`npm on ${system}: ${expected}`, () => {
  const project = newProject(MANAGERS[0]!, registry.url);
  const does = (...command: string[]): string => {
    const { code, output } = project.run(command);
    assert.equal(code, 0, `${command.join(" ")}\n${output}`);
    return output;
  };
  does(...MANAGERS[0]!.add);
  if (expected === "runs") {
    project.write("first-program.js", firstExample());
    project.write("hostile.js", readFileSync(new URL("hostile.js", import.meta.url), "utf8"));
    assert.equal(does("node", "first-program.js"), "Hello, Ada!\n");
    assert.equal(does("node", "hostile.js"), "hostile programs: held\n");
  } else {
    assert.equal(expected, "refuses");
    project.write("try.js", TRY);
    const said = does("node", "try.js");
    assert.ok(said.startsWith(`ISOTAPE_UNSUPPORTED_PLATFORM: There is no isotape worker for ${system}. Supported: `), said);
  }
});
