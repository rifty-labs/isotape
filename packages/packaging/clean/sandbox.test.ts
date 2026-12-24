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

test(refused ? "a container without seccomp: the first run says what is missing" : "a hardened container: it runs", async () => {
  const project = newProject(MANAGERS[0]!, registry.url);
  await project.does(...MANAGERS[0]!.add);
  project.write("try.js", TRY);
  const said = await project.does("node", "try.js", "run");
  if (refused) return assert.match(said, /^ISOTAPE_SANDBOX_UNAVAILABLE: .*allows the call `seccomp`/);
  assert.equal(said, "no error\n");
  // Hardened from the side of Node: it may read the project and nothing else.
  const permissions = ["--permission", "--allow-child-process", `--allow-fs-read=${project.folder}`];
  assert.match(await project.does("node", ...permissions, "try.js", "run"), /^no error$/m);
});
