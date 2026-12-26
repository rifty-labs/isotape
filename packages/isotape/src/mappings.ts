import { readFileSync } from "node:fs";

/** By our calculation 64 programs in one process stay below it: docs/memory.md, "How many mappings can a process have?". */
const ENOUGH = 1_048_576;
const FILE = "/proc/sys/vm/max_map_count";
let hasLooked = false;

/** Only for a process that strangers share: elsewhere a tenant ends no runs but its own. Once for the service, or once for each thread of Node that uses isotape. */
export function warnOfFewMappings(): void {
  if (hasLooked || process.platform !== "linux") return;
  hasLooked = true;
  const warning = warningFor(allowed());
  if (warning !== undefined) process.emitWarning(warning, { code: "ISOTAPE_FEW_MAPPINGS" });
}

/** `mappings`: how many the system allows a process, or why nobody knows. */
export function warningFor(mappings: number | string): string | undefined {
  if (typeof mappings === "number" && mappings >= ENOUGH) return undefined;
  const known =
    typeof mappings === "number"
      ? `Linux allows a process only ${mappings} memory mappings here.`
      : `isotape does not know how many memory mappings Linux allows a process here (${mappings}). It may be too few.`;
  return (
    `${known} In \`'shared-process'\` hostile programs of one tenant can use up fewer than ${ENOUGH}. Then the process ends, and the runs of all tenants in it are lost. ` +
    "In our tests such programs came to 42,343 with the default limits, and to 66,132 with a larger `cpuMs`. " +
    `To allow enough, run \`sysctl -w vm.max_map_count=${ENOUGH}\` as root, on the machine itself if your service is in a container. ` +
    `To keep it after a restart, write \`vm.max_map_count=${ENOUGH}\` into a file such as /etc/sysctl.d/90-isotape.conf there. ` +
    'More: docs/memory.md, "How many mappings can a process have?".'
  );
}

function allowed(): number | string {
  try {
    const text = readFileSync(FILE, "utf8").trim();
    return /^\d+$/.test(text) ? Number(text) : `${FILE} has no number in it`;
  } catch (error) {
    return (error as Error).message;
  }
}
