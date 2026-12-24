import type { Socket } from "node:net";
import type { TestContext } from "node:test";
import { type Asked, type Asker, Starter } from "../src/starter.ts";
import { isKnown, signalIfThere, until, workers } from "./processes.ts";

/** A worker the service has asked for. */
export class Start {
  /** Undefined until the starter has said it. */
  asked: Asked | undefined;
  /** What the service writes to. */
  stdin: Socket | undefined;
  /** Undefined until the starter has said it. */
  hasFile: boolean | undefined;
  /** How often the service gave the order to kill it. */
  kills = 0;
  /** Whether the system does not end it when told to, as one that hangs in the kernel. `kill` here still does. */
  staysOn = false;
  /** Whether the service has no room for the pipe it would write to. */
  lacksStdin = false;
  /** How many of its three pipes have come. */
  pipes = 0;
  exit: { readonly code: number | null; readonly signal: string | null } | undefined;
  /** Why there is none, or no longer. */
  failure: string | undefined;

  get pid(): number | undefined {
    return this.asked?.pid;
  }

  get hasEnded(): boolean {
    return this.exit !== undefined || this.failure !== undefined;
  }

  /** As someone else on the machine would, once it runs. */
  async kill(signal: NodeJS.Signals = "SIGKILL"): Promise<void> {
    await until(() => this.pid !== undefined);
    process.kill(this.pid!, signal);
  }
}

const listeners = new Set<(start: Start) => void>();
const { start } = Starter.prototype;
Starter.prototype.start = function (whom, asker, file) {
  const seen = new Start();
  for (const listener of [...listeners]) listener(seen);
  const heard: Asker = {
    started: (hasFile) => {
      seen.hasFile = hasFile;
      asker.started(hasFile);
    },
    piped: (name, pipe) => {
      if (seen.lacksStdin && name === "stdin") return void pipe.destroy();
      seen.pipes++;
      if (name === "stdin") seen.stdin = pipe;
      asker.piped(name, pipe);
    },
    ended: (code, signal, why, isUnasked) => {
      seen.exit = { code, signal };
      asker.ended(code, signal, why, isUnasked);
    },
    failed: (reason, unavailable) => {
      seen.failure = reason;
      asker.failed(reason, unavailable);
    },
  };
  const asked = start.call(this, whom, heard, file);
  seen.asked = asked;
  return {
    get pid() {
      return asked.pid;
    },
    get startedAt() {
      return asked.startedAt;
    },
    kill: () => {
      seen.kills++;
      if (!seen.staysOn) asked.kill();
    },
    keepsService: (keeps) => asked.keepsService(keeps),
  };
};

/** Calls it in the middle of asking for a worker, as Node calls hooks of a service. The result ends that. */
export function onStart(listener: (start: Start) => void): () => void {
  listeners.add(listener);
  return () => void listeners.delete(listener);
}

/** The workers asked for from now on. `then` is called in the middle of that. */
export function watchStarts(t: TestContext, then: (start: Start) => void = () => {}): Start[] {
  const all: Start[] = [];
  t.after(
    onStart((start) => {
      all.push(start);
      then(start);
    }),
  );
  return all;
}

/**
 * How many of them are asked for or still known to the system. Ask at each start, in `then` of `watchStarts`: one that has
 * to end first may be gone a moment later. `workers` would take longer than that on macOS.
 */
export function living(starts: readonly Start[]): number {
  return starts.filter(({ pid, hasEnded }) => (pid === undefined ? !hasEnded : isKnown(pid))).length;
}

/**
 * Kills all worker processes, and resolves when the service has heard of the end of each: `starts` has them all. It looks
 * for more until then: when one is gone and another not yet, a spare one may start. And one whose end was not heard of may
 * still be given a run.
 */
export async function endAll(starts: readonly Start[]): Promise<void> {
  const killed = new Set<number>();
  await until(() => {
    for (const worker of workers()) {
      signalIfThere(worker, "SIGKILL");
      killed.add(worker);
    }
    return [...killed].every((id) => starts.some(({ pid, hasEnded }) => pid === id && hasEnded));
  });
}
