import type { ChildProcess } from "node:child_process";
import { closeSync, openSync } from "node:fs";
import type { Socket } from "node:net";
import { constants } from "node:os";
import { getSystemErrorName } from "node:util";
import { NOTE_SHOWN, Note, Patience, reasonOf, STALL_MS } from "./end.ts";
import { launch } from "./launch.ts";

/**
 * Whom a worker is for: one tenant or setup that waits for it, one tenant that is not there yet, or tenants who do
 * not trust each other. It gives programs of the last coarse clocks, and does some work ahead for the second.
 */
export type Whom = "one" | "later" | "all";

/** The orders. docs/protocol.md, "The starter". */
const KILL = 0;
const START = { one: 1, later: 2, all: 3 } as const satisfies Record<Whom, number>;

const NAME = "process that starts the workers";

/** The pipes of a worker. The service has the other ends. */
export type PipeName = "stdin" | "stdout" | "stderr";
const PIPES = 3;
const NO_ROOM = "The service could not open its pipes. It may have too many files open (`ulimit -n`).";
/** What the rest of the service may open between the order for a worker and its pipes. */
const ROOM_FOR_OTHERS = 8;

/** Who asked for a worker. Hears nothing before `start` has returned, and nothing after `ended` or `failed`. */
export interface Asker {
  /** Three times. Each one can close at any time from now on, also before the next one comes. */
  piped(name: PipeName, pipe: Socket): void;
  /** Its pipes may still hold something. `why` if the starter has ended it by itself. */
  ended(code: number | null, signal: NodeJS.Signals | null, why?: string): void;
  /**
   * It could not be started, or lacks a pipe and was killed, or the starter has ended. Linux ends all its workers then.
   * On macOS one ends when its pipes close, unless a program has taken it over.
   * `unavailable` is what the system lacks for the sandbox, if it is that.
   */
  failed(reason: string, unavailable: string | undefined): void;
}

/** A worker that was asked for. */
export interface Asked {
  /** For the tests. None before it has started. */
  readonly pid: number | undefined;
  kill(): void;
  /** Whether the service may not end before the next thing is heard of it. Has to be said once it is asked for. */
  keepsService(keeps: boolean): void;
}

/** What the starter says. Node adds the socket to one with a `pipe`. */
type Message =
  | { readonly started: number; readonly pid: number }
  | { readonly of: number; readonly pipe: PipeName }
  | { readonly refused: number; readonly error: number }
  | { readonly killed: number }
  | { readonly ended: number; readonly code: number | null; readonly signal: number | null; readonly memory?: number }
  | { readonly unavailable: string };

/**
 * Starts workers by way of a small process, because the event loop would stand still while the system copies the tables
 * of the service's memory: the longer, the larger the service is. That process comes with the first worker, stays until
 * `close`, and is replaced if it ends. What becomes of its workers then: see `failed` of {@link Asker}.
 */
export class Starter {
  readonly #binary: string;
  readonly #program: string;
  #process: StarterProcess | undefined;

  /** `binary` is the program of isotape, and `program` what it starts: the same but in tests. */
  constructor(binary: string, program = binary) {
    this.#binary = binary;
    this.#program = program;
  }

  /** Costs one write, and on macOS a look whether there is room for its pipes. Only the first one starts a process here. May throw. */
  start(whom: Whom, asker: Asker): Asked {
    if (this.#process?.takesOrders !== true) this.#process = new StarterProcess(this.#binary, this.#program);
    return this.#process.start(whom, asker);
  }

  /** Ends the process if it does not answer. Called from time to time. */
  check(now: number): void {
    this.#process?.check(now);
  }

  /** Resolves when the process has ended. There must be no worker any more. */
  async close(): Promise<void> {
    await this.#process?.close();
  }

  /** For the tests. */
  get pid(): number | undefined {
    return this.#process?.takesOrders === true ? this.#process.pid : undefined;
  }
}

interface Entry {
  readonly asker: Asker;
  pid: number | undefined;
  /** How many have arrived. */
  pipes: number;
}

class StarterProcess {
  readonly #process: ChildProcess;
  readonly #program: string;
  readonly #askers = new Map<number, Entry>();
  #last = 0;
  /** When the orders were given that it has not answered, the oldest first. By the worker, one to kill it with a minus. */
  readonly #unanswered = new Map<number, number>();
  readonly #patience = new Patience();
  /** Those that keep the service alive. */
  readonly #keepers = new Set<number>();
  readonly #note = new Note();
  #unavailable: string | undefined;
  /** For so many files there was room in this turn of the event loop. */
  #room = 0;
  /** Why it was ended. */
  #why: string | undefined;
  readonly #gone = Promise.withResolvers<void>();
  /** For one that does not end when it should. */
  #deadline: NodeJS.Timeout | undefined;
  isGone = false;

  constructor(binary: string, program: string) {
    this.#program = program;
    const child = (this.#process = launch(binary, ["start", program], ["pipe", "ignore", "pipe", "ipc"]));
    child.on("error", (error) => {
      if (child.pid === undefined) this.#end(error.message);
    });
    if (child.pid === undefined) return;
    child.on("close", (code, signal) => {
      this.#end(reasonOf(NAME, code, signal, this.#why) + this.#note.lastLine(NOTE_SHOWN));
    });
    child.on("message", (message, socket) => this.#hear(message as Message, socket as Socket | undefined));
    child.stdin!.on("error", () => this.#kill());
    child.stderr!.on("error", () => {});
    child.stderr!.on("data", (chunk: Buffer) => void (this.#note.add(chunk) || this.#kill("It wrote too much to its error output.")));
    (child.stdin as Socket).unref();
    // Before there is a worker that says so: the first start may fail for want of room.
    this.#keepService(false);
  }

  get pid(): number | undefined {
    return this.#process.pid;
  }

  /** Not from the moment it was told to end, or ended by itself. */
  get takesOrders(): boolean {
    const { exitCode, signalCode, killed } = this.#process;
    return !this.isGone && !killed && exitCode === null && signalCode === null;
  }

  start(whom: Whom, asker: Asker): Asked {
    // On Linux Node says so if it cannot take a pipe, and only that worker is lost. On macOS it closes the socket, which
    // ends the starter and all its workers. So there nothing is asked for that would not fit.
    if (process.platform === "darwin") {
      const missing = [...this.#askers.values()].reduce((sum, { pipes }) => sum + PIPES - pipes, PIPES);
      this.#findRoom(missing + ROOM_FOR_OTHERS);
    }
    const number = ++this.#last;
    const entry: Entry = { asker, pid: undefined, pipes: 0 };
    this.#askers.set(number, entry);
    this.#order(START[whom], number);
    return {
      get pid() {
        return entry.pid;
      },
      kill: () => {
        if (this.#askers.has(number)) this.#order(KILL, number);
      },
      keepsService: (keeps) => {
        if (keeps && this.#askers.has(number)) this.#keepers.add(number);
        else this.#keepers.delete(number);
        this.#keepService(this.#keepers.size > 0);
      },
    };
  }

  /**
   * Throws if there is none. Each of many starts in one turn would try for all before it again, so from the second on it
   * tries for twice as much as it needs. No pipe arrives before the turn is over.
   */
  #findRoom(files: number): void {
    if (files <= this.#room) return;
    if (this.#room === 0) setImmediate(() => (this.#room = 0)).unref();
    this.#room = roomFor(files, this.#room === 0 ? files : 2 * files);
  }

  /** Until the end of the process is told: that is when its last pipe has closed. */
  #keepService(keeps: boolean): void {
    // There are no pipes if the process could not be started, and no channel any more once it has ended.
    const { channel, stderr } = this.#process;
    for (const part of [this.#process, channel, stderr as Socket | null]) {
      if (keeps) part?.ref();
      else part?.unref();
    }
  }

  #order(what: number, number: number): void {
    if (this.#process.pid === undefined) return;
    const order = Buffer.alloc(8);
    order.writeUInt32LE(what, 0);
    order.writeUInt32LE(number, 4);
    this.#unanswered.set(what === KILL ? -number : number, performance.now());
    this.#process.stdin!.write(order);
  }

  #hear(message: Message, socket: Socket | undefined): void {
    if ("pipe" in message) {
      const entry = this.#askers.get(message.of)!;
      entry.pipes++;
      entry.asker.piped(message.pipe, socket!);
    } else if ("ended" in message) {
      const { ended, code, signal, memory } = message;
      const { asker, pipes } = this.#take(ended);
      if (pipes === PIPES) return asker.ended(code, nameOf(signal), memory === undefined ? undefined : outOfControl(memory));
      asker.failed(NO_ROOM, undefined);
    } else if ("unavailable" in message) {
      // Its end follows.
      this.#unavailable = message.unavailable;
    } else if ("killed" in message) {
      this.#unanswered.delete(-message.killed);
    } else if ("started" in message) {
      this.#unanswered.delete(message.started);
      this.#askers.get(message.started)!.pid = message.pid;
    } else {
      this.#unanswered.delete(message.refused);
      this.#take(message.refused).asker.failed(`spawn ${this.#program} ${getSystemErrorName(-message.error)}`, undefined);
    }
  }

  /** Nothing more is heard of it. */
  #take(number: number): Entry {
    const entry = this.#askers.get(number)!;
    this.#askers.delete(number);
    this.#keepers.delete(number);
    this.#keepService(this.#keepers.size > 0);
    return entry;
  }

  check(now: number): void {
    const [oldest = Infinity] = this.#unanswered.values();
    if (this.#patience.isOver(now, now - oldest > STALL_MS)) this.#kill("It did not answer.");
  }

  #kill(why?: string): void {
    this.#why ??= why;
    this.#process.kill("SIGKILL");
  }

  close(): Promise<void> {
    if (!this.isGone && this.#process.stdin?.writableEnded === false) {
      this.#keepService(true);
      this.#process.stdin!.end();
      // It does nothing else then, so this is for one that somebody has stopped.
      this.#deadline = setTimeout(() => this.#kill(), STALL_MS).unref();
    }
    return this.#gone.promise;
  }

  #end(reason: string): void {
    if (this.isGone) return;
    this.isGone = true;
    // It holds what the caller of `close` has in its `AsyncLocalStorage`.
    clearTimeout(this.#deadline);
    const askers = [...this.#askers.values()];
    this.#askers.clear();
    this.#keepers.clear();
    this.#gone.resolve();
    // Each by itself: one may call a hook of the service that throws.
    for (const { asker } of askers) process.nextTick(() => asker.failed(reason, this.#unavailable));
  }
}

/** How many files more this process can have, up to `most`. Throws if not even `least`. Nothing but trying says so. */
function roomFor(least: number, most: number): number {
  const open: number[] = [];
  try {
    while (open.length < most) open.push(openSync("/dev/null", "r"));
    return most;
  } catch (error) {
    if (open.length >= least) return open.length;
    const { code } = error as NodeJS.ErrnoException;
    throw code === "EMFILE" || code === "ENFILE" ? new Error(NO_ROOM) : error;
  } finally {
    for (const file of open) closeSync(file);
  }
}

/** No limit of a program: each has kept its own, unless one has broken out. */
function outOfControl(bytes: number): string {
  const mib = Math.round(bytes / 2 ** 20);
  return (
    `It was out of control: macOS counts ${mib} MiB of memory for it, more than a worker process may have while the machine is short of it. ` +
    "If no program has broken out, its runs had too much together: their limits, and shared bytes once for each run."
  );
}

function nameOf(signal: number | null): NodeJS.Signals | null {
  if (signal === null) return null;
  const known = Object.entries(constants.signals).find(([, number]) => number === signal);
  return (known?.[0] ?? `number ${signal}`) as NodeJS.Signals;
}
