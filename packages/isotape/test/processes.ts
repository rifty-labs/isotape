import { readdirSync, readFileSync } from "node:fs";
import { setTimeout as sleep } from "node:timers/promises";

/** The ids of the worker processes this process has started and that have not ended. */
export function workers(): number[] {
  return readdirSync("/proc").flatMap((name) => {
    if (!/^\d+$/.test(name)) return [];
    let stat: string;
    try {
      stat = readFileSync(`/proc/${name}/stat`, "utf8");
    } catch {
      return []; // It ended meanwhile.
    }
    // `pid (name) state parent …`. A zombie has ended: only its parent has not looked yet.
    const [, program, state, parent] = /^\d+ \((.*)\) (\S) (\d+)/s.exec(stat)!;
    return program === "isotape-worker" && state !== "Z" && Number(parent) === process.pid ? [Number(name)] : [];
  });
}

/** Resolves when `reached` is true. A test that waits in vain ends by its own time limit. */
export async function until(reached: () => boolean): Promise<void> {
  while (!reached()) await sleep(5);
}
