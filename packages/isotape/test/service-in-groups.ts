/**
 * A service that says whether its worker process got a memory group of its own. CI starts it in the ways that docs/memory.md
 * names under "A memory group for each worker process":
 *
 *   node packages/isotape/test/service-in-groups.ts yes|no
 *
 * It fails if that is not so, or if the warning does not fit.
 */
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { Isotape } from "../src/index.ts";

const expected = process.argv[2];
const warnings: string[] = [];
process.on("warning", (warning) => {
  warnings.push(`${(warning as NodeJS.ErrnoException).code}: ${warning.message}`);
});

// The second `Isotape` finds what the first has made, or does not warn again.
const all = [new Isotape(), new Isotape()];
let groups: string[] = [];
const host = { look: () => (groups = groupsOfWorkers()) };
for (const isotape of all) {
  const result = await isotape.run({ tenant: "a", code: "export default (_, host) => host.look().then(() => 1)", host });
  if (result.status !== "ok") throw new Error(`the program did not run: ${JSON.stringify(result)}`);
}
for (const isotape of all) await isotape.close();
await new Promise(setImmediate);

console.log({ expected, groups, warnings });
const isRight = expected === "yes"
  ? groups.length > 0 && warnings.length === 0
  : groups.length === 0 && warnings.length === 1 && warnings[0]!.startsWith("ISOTAPE_NO_MEMORY_GROUPS: ");
process.exitCode = isRight ? 0 : 1;

/** Those with a process in them, beside the group this service was moved into or started in. */
function groupsOfWorkers(): string[] {
  const own = join("/sys/fs/cgroup", readFileSync("/proc/self/cgroup", "utf8").trim().replace("0::", ""));
  const workers = join(own, "../isotape-workers");
  if (!existsSync(workers)) return [];
  const names = readdirSync(workers, { withFileTypes: true }).filter((entry) => entry.isDirectory() && entry.name !== "common");
  return names.map(({ name }) => name).filter((name) => readFileSync(join(workers, name, "cgroup.procs"), "utf8") !== "");
}
