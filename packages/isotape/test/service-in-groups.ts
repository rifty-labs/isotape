/**
 * A service that says whether its worker process got a memory group of its own. CI starts it in the ways that docs/memory.md
 * names under "A memory group for each worker process":
 *
 *   node packages/isotape/test/service-in-groups.ts yes
 *   node packages/isotape/test/service-in-groups.ts no Delegate=yes MemorySwapMax=0
 *
 * It fails if that is not so, or if the warning does not fit: it has to name all the settings that would bring groups, and none that is there.
 */
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { Isotape } from "../src/index.ts";

const [expected, ...missing] = process.argv.slice(2);
/** Each stands in the warning if one of the three things is missing. */
const settings = ["Delegate=yes", "writable-cgroups=true", "unmask=/sys/fs/cgroup", "MemorySwapMax=0", "--memory-swap", "MemoryMax="];
const thingOf = (setting: string) => (/swap/i.test(setting) ? "no swap" : setting === "MemoryMax=" ? "a limit" : "the right");
const isNamed = (setting: string) => missing.some((one) => thingOf(one) === thingOf(setting));
const warnings: string[] = [];
process.on("warning", (warning) => {
  warnings.push(`${(warning as NodeJS.ErrnoException).code}: ${warning.message}`);
});

// The second `Isotape` finds what the first has made, or does not warn again.
const all = [new Isotape({ memoryGroups: true }), new Isotape({ memoryGroups: true })];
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
  : groups.length === 0 && warnings.length === 1 && warnings[0]!.startsWith("ISOTAPE_NO_MEMORY_GROUPS: ") &&
    settings.every((setting) => warnings[0]!.includes(setting) === isNamed(setting));
process.exitCode = isRight ? 0 : 1;

/** Those with a process in them, beside the group this service was moved into or started in. */
function groupsOfWorkers(): string[] {
  const own = join("/sys/fs/cgroup", readFileSync("/proc/self/cgroup", "utf8").trim().replace("0::", ""));
  const workers = join(own, "../isotape-workers");
  if (!existsSync(workers)) return [];
  const names = readdirSync(workers, { withFileTypes: true }).filter((entry) => entry.isDirectory() && entry.name !== "common");
  return names.map(({ name }) => name).filter((name) => readFileSync(join(workers, name, "cgroup.procs"), "utf8") !== "");
}
