import { readdirSync, readFileSync } from "node:fs";
import { setTimeout as sleep } from "node:timers/promises";
import { HAS_STARTER } from "../src/starter.ts";

/** The ids and parents of the processes of isotape's program that have not ended. */
function processes(): { readonly id: number; readonly parent: number }[] {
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
    return program === "isotape-worker" && state !== "Z" ? [{ id: Number(name), parent: Number(parent) }] : [];
  });
}

/** For a test about the starter, where there is none. */
export const needsStarter = { skip: !HAS_STARTER && "here the service starts its workers itself" };

/** The ids of the processes that start workers for this one. */
export function starters(all = processes()): number[] {
  if (!HAS_STARTER) return [];
  return all.filter(({ parent }) => parent === process.pid).map(({ id }) => id);
}

/** The ids of the worker processes started for this one that have not ended. */
export function workers(): number[] {
  const all = processes();
  const parents = HAS_STARTER ? starters(all) : [process.pid];
  return all.filter(({ parent }) => parents.includes(parent)).map(({ id }) => id);
}

/**
 * Sends a signal to a worker that may just have ended. It is no child of this process, so its id is gone at any moment and
 * does not wait for us to look.
 */
export function signalIfThere(worker: number, signal: NodeJS.Signals): void {
  try {
    process.kill(worker, signal);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ESRCH") throw error;
  }
}

/** Whether a worker process has begun its setup: only then it has a thread for programs. What it said before that is on its way to us. */
export function hasBegunSetup(worker: number): boolean {
  try {
    const threads = readdirSync(`/proc/${worker}/task`);
    return threads.some((id) => readFileSync(`/proc/${worker}/task/${id}/comm`, "utf8") === "isotape-run\n");
  } catch {
    return false; // One of them ended meanwhile.
  }
}

/** Resolves when `reached` is true. A test that waits in vain ends by its own time limit. */
export async function until(reached: () => boolean): Promise<void> {
  while (!reached()) await sleep(5);
}
