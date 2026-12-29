import { execFileSync } from "node:child_process";
import { readdirSync, readFileSync } from "node:fs";
import { setTimeout as sleep } from "node:timers/promises";

interface Process {
  id: number;
  program: string;
  parent: number;
  group: number;
}

/**
 * The processes there are. One that has ended is none, even if its parent has not looked yet. On macOS this takes as
 * long as `ps` does, and a process that ends meanwhile may be missing: to see that one was still there, ask `isKnown`.
 */
function processes(): Process[] {
  if (process.platform === "linux") return readdirSync("/proc").flatMap((name) => (/^\d+$/.test(name) ? look(name) : []));
  const lines = execFileSync("/bin/ps", ["-Axo", "pid=,ppid=,pgid=,stat=,ucomm="], { encoding: "utf8" });
  return lines.split("\n").flatMap((line) => {
    const [, id, parent, group, state, program] = /^ *(\d+) +(\d+) +(\d+) +(\S+) +(.*?) *$/.exec(line) ?? [];
    if (program === undefined || state!.startsWith("Z")) return [];
    return [{ id: Number(id), program, parent: Number(parent), group: Number(group) }];
  });
}

/** Without starting `ps`: that takes longer than some of what the tests look at. */
function look(id: string): Process[] {
  let stat: string;
  try {
    stat = readFileSync(`/proc/${id}/stat`, "utf8");
  } catch {
    return []; // It ended meanwhile.
  }
  // `pid (name) state parent group …`. One that is just ending has the group -1.
  const [, program, state, parent, group] = /^\d+ \((.*)\) (\S) (\d+) (-?\d+)/s.exec(stat)!;
  return state === "Z" ? [] : [{ id: Number(id), program: program!, parent: Number(parent), group: Number(group) }];
}

/** Those of isotape's program that were started by one of `parents`. */
function startedBy(parents: readonly number[], all: readonly Process[]): number[] {
  return all.filter(({ program, parent }) => program === "isotape-worker" && parents.includes(parent)).map(({ id }) => id);
}

/** The ids of the processes that start workers for this one. */
export function starters(all = processes()): number[] {
  return startedBy([process.pid], all);
}

/**
 * The ids of the worker processes started for this one that have not ended. One of them may be the spare one, which
 * starts by itself while a tenant has a process, unless `keepReady` is 'nothing'. To be rid of all, see `endAll`.
 */
export function workers(): number[] {
  const all = processes();
  return startedBy(starters(all), all);
}

/** Path of the process's memory group under /sys/fs/cgroup. */
export function memoryGroupPath(cgroups: string): string | undefined {
  const path = cgroups.split("\n").find((line) => line.startsWith("0::"))?.slice(3);
  return path?.startsWith("/") && !path.includes("/..") ? path : undefined;
}

/** The group a process is in. */
export function groupOf(id: number): number | undefined {
  return processes().find((one) => one.id === id)?.group;
}

/** Whether the system still knows a process. It does until the parent has looked how it ended. */
export function isKnown(id: number): boolean {
  try {
    return process.kill(id, 0);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ESRCH") throw error;
    return false;
  }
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
  return threads(worker).includes("isotape-run");
}

/** The names of a process's threads; none if it has ended. */
function threads(id: number): string[] {
  if (process.platform !== "linux") {
    return execFileSync("/usr/bin/python3", ["-I", "-c", THREADS, String(id)], { encoding: "utf8" }).split("\n");
  }
  try {
    return readdirSync(`/proc/${id}/task`).map((thread) => readFileSync(`/proc/${id}/task/${thread}/comm`, "utf8").trimEnd());
  } catch {
    return []; // One of them ended meanwhile.
  }
}

/**
 * The nice value of each thread of a process, by its name and id: the higher, the later its turn on a processor. Only on
 * Linux, where each thread has its own.
 */
export function niceValues(id: number): { name: string; thread: number; nice: number }[] {
  return readdirSync(`/proc/${id}/task`).flatMap((thread) => {
    try {
      const [, name, rest] = /^\d+ \((.*)\) (.*)$/s.exec(readFileSync(`/proc/${id}/task/${thread}/stat`, "utf8"))!;
      // The state is the 3rd field of the file, this the 19th.
      return [{ name: name!, thread: Number(thread), nice: Number(rest!.split(" ")[19 - 3]) }];
    } catch (error) {
      if (!["ENOENT", "ESRCH"].includes((error as NodeJS.ErrnoException).code!)) throw error;
      return []; // It ended meanwhile.
    }
  });
}

/** On macOS no program of the system says the names, only a call: `proc_pidinfo` in `libproc.h`. */
const THREADS = `
import ctypes, sys
def ask(kind, about, size):
    into = ctypes.create_string_buffer(size)
    size = ctypes.CDLL(None).proc_pidinfo(int(sys.argv[1]), kind, ctypes.c_uint64(about), into, size)
    return into.raw[:max(size, 0)]
threads = ask(6, 0, 8 * 1024) # PROC_PIDLISTTHREADS
for at in range(0, len(threads), 8):
    about = ask(5, int.from_bytes(threads[at:at + 8], "little"), 112) # PROC_PIDTHREADINFO
    print(about[48:].split(b"\\0")[0].decode()) # pth_name
`;

/** The real one: some tests put another in its place, where time stands still or runs. */
const now = performance.now.bind(performance);

/**
 * Resolves when `reached` is true, and looks again after each `pause`. A test that waits in vain ends by its own time
 * limit, which does not end this loop. So it gives up later: or else the test file would never end, and nobody would
 * see why the test failed.
 */
export async function until(reached: () => boolean, pause: () => Promise<unknown> = () => sleep(5)): Promise<void> {
  const latest = now() + 60_000;
  while (!reached()) {
    if (now() > latest) throw new Error(`Waited a minute in vain for ${reached}`);
    await pause();
  }
}
