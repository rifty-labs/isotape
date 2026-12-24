// Runs in the container of `Dockerfile`, without a network, in one that allows less than Docker does by default: ./run.sh
//
// SECCOMP=refused: the container forbids what the sandbox is made of. Otherwise it is a hardened container that has to do.
import assert from "node:assert/strict";
import { after, before, test } from "node:test";
import { MANAGERS, newProject } from "./managers.ts";
import { openRegistry, type Registry } from "./registry.ts";
import { TRY } from "./try.ts";

let registry: Registry;
before(async () => void (registry = await openRegistry()));
after(() => registry.close());

const refused = process.env["SECCOMP"] === "refused";

test(refused ? "a container without seccomp: the first run says what is missing" : "a hardened container: it runs", () => {
  const project = newProject(MANAGERS[0]!, registry.url);
  const added = project.run(MANAGERS[0]!.add);
  assert.equal(added.code, 0, added.output);
  project.write("try.js", TRY);
  const { output } = project.run(["node", "try.js", "run"]);
  if (refused) assert.match(output, /^ISOTAPE_SANDBOX_UNAVAILABLE: .*allows the call `seccomp`/);
  else assert.equal(output, "no error\n");
});
