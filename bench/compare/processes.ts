/** Looks at a service and all processes under it from outside, in `/proc`. */
import { readdirSync, readFileSync } from "node:fs";

function read(file: string): string {
  try {
    return readFileSync(file, "utf8");
  } catch {
    // The process has ended.
    return "";
  }
}

/** The process and everything under it. */
export function tree(pid: number): number[] {
  let threads: string[] = [];
  try {
    threads = readdirSync(`/proc/${pid}/task`);
  } catch {
    return [];
  }
  const children = threads.flatMap((thread) => read(`/proc/${pid}/task/${thread}/children`).split(" ").filter(Boolean));
  return [pid, ...children.flatMap((child) => tree(Number(child)))];
}

const kib = (text: string, name: string) => Number(new RegExp(`^${name}:\\s+(\\d+) kB`, "m").exec(text)?.[1] ?? NaN);

/**
 * MiB that the processes have for themselves. Without the pages of program files, which processes of one program share.
 * Not Linux's `Pss`: a process that protects itself, as isotape's worker does, does not let that be read.
 */
export function memory(pid: number): number {
  const parts = tree(pid).map((each) => {
    const status = read(`/proc/${each}/status`);
    return kib(status, "RssAnon") + kib(status, "RssShmem");
  });
  const sum = parts.reduce((all, part) => all + part, 0) / 1024;
  if (Number.isNaN(sum)) throw new Error("a process ended while its memory was read");
  return sum;
}

/**
 * MiB of program files in memory, each page about once: Linux divides a page among all that have it (`Pss_File`), also
 * outside the service. A process
 * that protects itself, as isotape's worker does, does not let that be read. Of those the largest of each program counts,
 * which is only about right: its processes need not have the same pages in memory.
 */
export function files(pid: number): number {
  let sum = 0;
  const closed = new Map<string, number>();
  for (const each of tree(pid)) {
    const once = kib(read(`/proc/${each}/smaps_rollup`), "Pss_File");
    if (!Number.isNaN(once)) {
      sum += once;
      continue;
    }
    const status = read(`/proc/${each}/status`);
    const name = /^Name:\s+(.*)$/m.exec(status)?.[1] ?? "";
    closed.set(name, Math.max(closed.get(name) ?? 0, kib(status, "RssFile")));
  }
  for (const each of closed.values()) sum += each;
  if (Number.isNaN(sum)) throw new Error("a process ended while its memory was read");
  return sum / 1024;
}

function filters(pid: number | "self"): number {
  const count = /^Seccomp_filters:\s+(\d+)$/m.exec(read(`/proc/${pid}/status`))?.[1];
  if (count === undefined) throw new Error(`Linux does not say how many filters on system calls process ${pid} has, or it has ended`);
  return Number(count);
}
/** Whether the process has a filter on system calls of its own. All of a container can have one, the harness too. */
export const filtered = (pid: number) => filters(pid) > filters("self");

/** One number for each table of processes it is in, from the outermost. */
const numbers = (pid: number | "self") => /^NSpid:(.*)$/m.exec(read(`/proc/${pid}/status`))?.[1]!.trim().split(/\s+/).length ?? 0;
/** Whether it does not see the machine's processes: it has "namespaces" of its own, as Linux calls them. */
export const secluded = (pid: number) => numbers(pid) > numbers("self");

/**
 * The most memory a process has had, as Linux keeps it. Looks again and again, because that goes with the process. Ends
 * a process that takes more than `mostMib`: the machine is needed. The others go on, or do not, by themselves.
 */
export class Peak {
  /** MiB of each process, when it was first seen and now. A process that began later began with nothing. */
  readonly #seen = new Map<number, { first: number; most: number }>();
  readonly #timer: NodeJS.Timeout;
  /** Which one it had to end: the service itself, or one under it. */
  tooMuch: "the service" | "another" | undefined;

  constructor(pid: number, mostMib: number) {
    const look = (first: boolean) => {
      for (const each of tree(pid)) {
        const most = kib(read(`/proc/${each}/status`), "VmHWM") / 1024;
        if (Number.isNaN(most)) continue;
        const seen = this.#seen.get(each) ?? { first: first ? most : 0, most };
        this.#seen.set(each, { ...seen, most });
        if (most - seen.first <= mostMib) continue;
        if (each === pid) this.tooMuch = "the service";
        else this.tooMuch ??= "another";
        // A process under it takes those with it that it has started.
        end(each);
      }
    };
    look(true);
    this.#timer = setInterval(look, 20, false);
  }

  /** MiB, of the process that grew most. */
  get grown(): number {
    return Math.max(0, ...[...this.#seen.values()].map(({ first, most }) => most - first));
  }

  stop(): void {
    clearInterval(this.#timer);
  }
}

/** Ends all of it. */
export function end(pid: number): void {
  for (const each of tree(pid).reverse()) {
    try {
      process.kill(each, "SIGKILL");
    } catch {
      // It has ended.
    }
  }
}
