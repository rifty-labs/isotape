import type { ChildProcess } from "node:child_process";
import { closeSync, openSync } from "node:fs";
import type { Socket } from "node:net";
import { constants } from "node:os";
import { getSystemErrorName } from "node:util";
import { goByMemory } from "./bytes-file.ts";
import { NOTE_SHOWN, Note, Patience, printable, reasonOf, STALL_MS } from "./end.ts";
import { inNoContext, launch } from "./launch.ts";
import { MAX_ERROR_TEXT } from "./protocol/index.ts";

/**
 * Whom a worker is for: one tenant or setup that waits for it, one tenant that is not there yet, or tenants who do
 * not trust each other. It does some work ahead for the second. For the last it gives programs coarse clocks, and lets
 * no run wait for a program that does not stop.
 */
export type Whom = "one" | "later" | "all";

/** The orders. docs/protocol.md, "The starter". */
const KILL = 0;
/** Instead of the descriptor of a file. */
const NO_FILE = 0xffff_ffff;
/** Its pipes are closed, after it has ended. For macOS, where the starter gives only some workers pipes with more room. */
const PIPES_CLOSED = 5;
const START = { one: 1, later: 2, all: 3 } as const satisfies Record<Whom, number>;

const NAME = "process that starts the workers";

/** The pipes of a worker. The service has the other ends. */
export type PipeName = "stdin" | "stdout" | "stderr";
const PIPES = 3;
const NO_ROOM = "The service could not open its pipes. It, or all processes of this user together, may have too many files open (`ulimit -n`).";
const NO_TASKS =
  "The system lets this user or container have no more processes and threads (`ulimit -u`, or `pids.max` of a container). " +
  'How many isotape can need: docs/memory.md, "How many processes and threads can there be?"';
/** What the rest of the service may open between the order for a worker and its pipes. */
const ROOM_FOR_OTHERS = 8;

/** Who asked for a worker. Hears nothing before `start` has returned, and nothing after `ended` or `failed`. */
export interface Asker {
  /** The system has started it, before its pipes come. `hasFile` if it has the one that was given to `start`. */
  started(hasFile: boolean): void;
  /** Three times. Each one can close at any time from now on, also before the next one comes. */
  piped(name: PipeName, pipe: Socket): void;
  /** Its pipes may still hold something. `why` if the starter has ended it by itself. */
  ended(code: number | null, signal: NodeJS.Signals | null, why?: string, isUnasked?: boolean): void;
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
  /** When it had started, as far as is known here. Undefined until then. */
  readonly startedAt: number | undefined;
  kill(): void;
  /** Whether the service may not end before the next thing is heard of it. Has to be said once it is asked for. */
  keepsService(keeps: boolean): void;
}

/** What the starter says. Node adds the socket to one with a `pipe`. */
type Message =
  | { readonly started: number; readonly pid: number; readonly file: boolean }
  | { readonly of: number; readonly pipe: PipeName }
  | { readonly refused: number; readonly error: number }
  | { readonly killed: number }
  | { readonly total: number }
  | { readonly gap: "service" | "end-first" | "look" | "limit" | "groups" | "group" | "unlimited" | "reserve" | "floor" | "reclaim" | "priority" | "gvisor"; readonly why: string }
  | { readonly ended: number; readonly code: number | null; readonly signal: number | null; readonly memory?: number; readonly threads?: number; readonly headless?: number; readonly unasked?: true; readonly filled?: number }
  | { readonly unavailable: string };

/**
 * Starts workers by way of a small process, because the event loop would stand still while the system copies the tables
 * of the service's memory: the longer, the larger the service is. That process comes with the first worker, stays until
 * `close`, and is replaced if it ends. What becomes of its workers then: see `failed` of {@link Asker}.
 */
export class Starter {
  readonly #binary: string;
  readonly #program: string;
  readonly #runs: number;
  readonly #keepForServiceMiB: number | undefined;
  #process: StarterProcess | undefined;

  /**
   * `binary` is the program of isotape, and `program` what it starts: the same but in tests. `runs` is how many one worker
   * may have at a time. The starter ends one that has more threads than these can need. With
   * `keepForServiceMiB` it gives each worker a memory group, or says why it cannot.
   */
  constructor(binary: string, program = binary, runs = 32, keepForServiceMiB?: number) {
    this.#binary = binary;
    this.#program = program;
    this.#runs = runs;
    this.#keepForServiceMiB = keepForServiceMiB;
  }

  /**
   * Costs one write, and on macOS a look whether there is room for its pipes. Only the first one starts a process here. May
   * throw. `file` is a descriptor of the file by which the worker gets long bytes, if there is one. It has to stay open until
   * `started`.
   */
  start(whom: Whom, asker: Asker, file?: number): Asked {
    // All of it: it outlives this call, and Node may keep the context of the caller with whatever is made in it.
    if (this.#process?.takesOrders !== true) this.#process = inNoContext(() => new StarterProcess(this.#binary, this.#program, this.#runs, this.#keepForServiceMiB));
    return this.#process.start(whom, asker, file);
  }

  /** Whether the last worker that was to have a file did get it, and so the next one will. */
  get givesFiles(): boolean {
    return this.#process?.takesOrders === true && this.#process.givesFiles;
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
  startedAt?: number;
  /** How many have arrived. */
  pipes: number;
  /** Files that keep the place of those that have not. */
  readonly places: number[];
  readonly wantsFile: boolean;
  readonly rest: Rest;
}

/** What is left of a worker until its pipes are closed. They hold this, so it is apart from the asker and what that one holds. */
interface Rest {
  readonly number: number;
  /** Of the pipes that have arrived, how many are not closed. */
  open: number;
  hasEnded: boolean;
}

class StarterProcess {
  readonly #process: ChildProcess;
  readonly #program: string;
  /** Whether it gives workers memory groups, as far as it has said. */
  #groups: boolean;
  readonly #askers = new Map<number, Entry>();
  #last = 0;
  /** When the orders were given that it has not answered, the oldest first. By the worker, one to kill it with a minus. */
  readonly #unanswered = new Map<number, number>();
  readonly #patience = new Patience();
  /** Those that keep the service alive. */
  readonly #keepers = new Set<number>();
  readonly #note = new Note();
  #unavailable: string | undefined;
  /** Why it was ended. */
  #why: string | undefined;
  readonly #gone = Promise.withResolvers<void>();
  isGone = false;
  givesFiles = false;

  constructor(binary: string, program: string, runs: number, keepForServiceMiB: number | undefined) {
    this.#program = program;
    this.#groups = keepForServiceMiB !== undefined;
    const args = ["start", program, String(runs)];
    if (keepForServiceMiB !== undefined) args.push("--groups", String(keepForServiceMiB));
    const child = (this.#process = launch(binary, args, ["pipe", "ignore", "pipe", "ipc"]));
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

  start(whom: Whom, asker: Asker, file: number | undefined): Asked {
    // On Linux Node says so if it cannot take a pipe, and only that worker is lost. On macOS it closes the socket, which
    // ends the starter and all its workers. So there nothing is asked for that would not fit.
    const places = process.platform === "darwin" ? takePlaces() : [];
    const number = ++this.#last;
    const rest = { number, open: 0, hasEnded: false };
    const entry: Entry = { asker, pid: undefined, pipes: 0, places, wantsFile: file !== undefined, rest };
    this.#askers.set(number, entry);
    this.#order(START[whom], number, file);
    return {
      get pid() {
        return entry.pid;
      },
      get startedAt() {
        return entry.startedAt;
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

  /** Until the end of the process is told: that is when its last pipe has closed. */
  #keepService(keeps: boolean): void {
    // There are no pipes if the process could not be started, and no channel any more once it has ended.
    const { channel } = this.#process;
    const stderr = this.#process.stderr as Socket | null;
    // Of a closed one Node would remember each call for the time when it is open.
    for (const part of [this.#process, channel, stderr?.destroyed ? null : stderr]) {
      if (keeps) part?.ref();
      else part?.unref();
    }
  }

  #order(what: number, number: number, file = NO_FILE): void {
    if (this.#process.pid === undefined) return;
    const order = Buffer.alloc(12);
    order.writeUInt32LE(what, 0);
    order.writeUInt32LE(number, 4);
    order.writeUInt32LE(file, 8);
    if (what !== PIPES_CLOSED) this.#unanswered.set(what === KILL ? -number : number, performance.now());
    this.#process.stdin!.write(order);
  }

  #hear(message: Message, socket: Socket | undefined): void {
    if ("pipe" in message) {
      const entry = this.#askers.get(message.of)!;
      entry.pipes++;
      closeAll(entry.places.splice(0, 1));
      if (process.platform === "darwin") this.#tellWhenClosed(socket!, entry.rest);
      entry.asker.piped(message.pipe, socket!);
    } else if ("ended" in message) {
      const { ended, code, signal, unasked } = message;
      const { asker, pipes, rest } = this.#take(ended);
      rest.hasEnded = true;
      this.#closed(rest);
      if (pipes === PIPES) return asker.ended(code, nameOf(signal), whyEnded(message, this.#groups), unasked);
      asker.failed(NO_ROOM, undefined);
    } else if ("total" in message) {
      goByMemory(message.total);
    } else if ("gap" in message) {
      const { gap, why } = message;
      if (gap === "groups") this.#groups = false;
      // Of groups whole: it ends with what to do.
      warn(gap, isOfGroups(gap) ? printable(why, MAX_ERROR_TEXT) : printable(why));
    } else if ("unavailable" in message) {
      // Its end follows.
      this.#unavailable = message.unavailable;
    } else if ("killed" in message) {
      this.#unanswered.delete(-message.killed);
    } else if ("started" in message) {
      this.#unanswered.delete(message.started);
      const entry = this.#askers.get(message.started)!;
      entry.pid = message.pid;
      entry.startedAt = performance.now();
      if (entry.wantsFile) this.givesFiles = message.file;
      entry.asker.started(message.file);
    } else {
      this.#unanswered.delete(message.refused);
      // Node has no name for 0, and throws.
      const error = message.error === 0 ? "failed, and the system gave no number for the error" : getSystemErrorName(-message.error);
      const reason = `spawn ${this.#program} ${error}`;
      this.#take(message.refused).asker.failed(error === "EAGAIN" ? `${reason}. ${NO_TASKS}` : reason, undefined);
    }
  }

  #tellWhenClosed(pipe: Socket, rest: Rest): void {
    rest.open++;
    pipe.once("close", () => {
      rest.open--;
      this.#closed(rest);
    });
  }

  /** What a worker wrote can lie in its pipe after its end, until the pipe is closed here. */
  #closed({ number, open, hasEnded }: Rest): void {
    if (process.platform !== "darwin" || open > 0 || !hasEnded) return;
    if (this.takesOrders && this.#process.stdin?.writableEnded === false) this.#order(PIPES_CLOSED, number);
  }

  /** Nothing more is heard of it. */
  #take(number: number): Entry {
    const entry = this.#askers.get(number)!;
    this.#askers.delete(number);
    closeAll(entry.places);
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
      const late = inNoContext(() => setTimeout(() => this.#kill(), STALL_MS).unref());
      void this.#gone.promise.then(() => clearTimeout(late));
    }
    return this.#gone.promise;
  }

  #end(reason: string): void {
    if (this.isGone) return;
    this.isGone = true;
    const askers = [...this.#askers.values()];
    this.#askers.clear();
    for (const { places } of askers) closeAll(places);
    this.#keepers.clear();
    this.#gone.resolve();
    // Each by itself: one may call a hook of the service that throws.
    for (const { asker } of askers) process.nextTick(() => asker.failed(reason, this.#unavailable));
  }
}

/** Opens a file for each pipe that will come. Throws if there is no room for them and a few more: nothing but trying says so. */
function takePlaces(): number[] {
  const open: number[] = [];
  try {
    while (open.length < PIPES + ROOM_FOR_OTHERS) open.push(openSync("/dev/null", "r"));
    return open.splice(0, PIPES);
  } catch (error) {
    const { code } = error as NodeJS.ErrnoException;
    throw code === "EMFILE" || code === "ENFILE" ? new Error(NO_ROOM) : error;
  } finally {
    closeAll(open);
  }
}

function closeAll(files: readonly number[]): void {
  for (const file of files) closeSync(file);
}

const gaps = {
  service:
    "When no memory is left, Linux may end your service before the worker processes of isotape, because the service was started as one to end early. " +
    "In Kubernetes make the pod `Guaranteed`: the same request and limit for memory, and for the processor, in each container. " +
    "Elsewhere set the number below to 0: it comes from `OOMScoreAdjust=` in a systemd unit, or from `--oom-score-adj` of Docker. " +
    "If that cannot be, let something start the service again when it ends. A memory limit with room to spare helps honest programs, but not against hostile ones",
  "end-first":
    "isotape could not tell Linux to end worker processes first when no memory is left, so it may end your service, or all worker processes at once. " +
    "Let the service write to its own files in /proc, and let something start it again when it ends",
  look:
    "isotape cannot see how much memory and how many threads its worker processes take, or how much is left, so it may end none that takes too much. " +
    "Let the service read /proc, also what is there of its worker processes (in a systemd unit no `ProtectProc=`), and /sys/fs/cgroup, and give it a memory limit of its own",
  limit:
    "Your service may have a memory limit that isotape does not go by. It goes by the memory of the whole machine, so a worker process may fill what the service and its workers may have together. " +
    "Use cgroups v2, and let the service see its groups in /sys/fs/cgroup",
};
/** Only for who has asked for groups. Apart from the others, and with a code of its own: an ordinary container lacks what they need. */
const noGroups = {
  reserve: "isotape is using the service reserve already in effect for these memory groups",
  floor: "isotape cannot leave the requested memory for your service",
  groups:
    "isotape makes no memory groups for its worker processes here, so if memory runs out, the system may end your service or the runs of other tenants, " +
    "and not only the process that took too much",
  unlimited:
    "The memory groups of isotape's worker processes have no limit any more, so if memory runs out, the system may end your service or the runs of other tenants, " +
    "and not only the process that took too much",
  group:
    "isotape could not make a memory group for a worker process, so that one shares a group with others: if memory runs out, Linux may end any of them",
  reclaim:
    "isotape cannot ask Linux to give back the cached files of its worker processes here, so when the outer memory limit falls it may end a worker process although all would fit. " +
    "Linux 5.19 and later can",
};
const noPriority =
  "The programs of isotape have the same right to the processor as your service here, so while they compute your service may have to wait longer for its turn, about three times as long with many of them. " +
  "Let the service and its processes make the system call `setpriority`: in a systemd unit it is part of `@resources` for `SystemCallFilter=`. In a process namespace of its own let the service have a `/proc` of its own too";
/** All in one: none of it is to be changed from inside, and gVisor does not say no to what isotape asks of it. */
const inGvisor =
  "isotape runs in gVisor here, which accepts some of what isotape asks of Linux and does not do it. " +
  "When memory runs out, gVisor ends the whole container, your service too, and not only the worker process that took too much. A hostile program can bring that about, unless the options leave room for the worst. " +
  "Programs have the same right to the processor as your service, so it may have to wait longer for its turn. " +
  "A hostile program can compute for several times its `cpuMs`; `wallMs` holds. " +
  "A process may have fewer memory mappings than gVisor says, so in `'shared-process'` a hostile program may end it with the runs of all tenants. " +
  "Let something start the container again when it ends, and give tenants who must not harm each other a container each";
const isOfGroups = (gap: string): gap is keyof typeof noGroups => gap in noGroups;
const warned = new Set<string>();

/** Once for the service, however many starters say it, or once for each thread of Node that uses isotape: nothing is wrong with a run, and an operator has to know. */
function warn(gap: keyof typeof gaps | keyof typeof noGroups | "priority" | "gvisor", why: string): void {
  if (warned.has(gap)) return;
  warned.add(gap);
  if (gap === "gvisor") {
    process.emitWarning(`${inGvisor}. The options that leave enough room: docs/api.md, "A safe setting in gVisor". More: "Inside gVisor" there.`, { code: "ISOTAPE_IN_GVISOR" });
    return;
  }
  if (gap === "priority") {
    process.emitWarning(`${noPriority}. The system says: ${why}. More: docs/api.md, "Who has the processor first?".`, { code: "ISOTAPE_NO_PRIORITY" });
    return;
  }
  if (isOfGroups(gap)) {
    process.emitWarning(`${noGroups[gap]}. Why: ${why}. What to change: docs/memory.md, "A memory group for each worker process".`, {
      code: "ISOTAPE_NO_MEMORY_GROUPS",
    });
    return;
  }
  const what = `${gaps[gap]}. The system says: ${why}. More: docs/api.md, "When memory runs out".`;
  process.emitWarning(what, { code: "ISOTAPE_MEMORY_NOT_WATCHED" });
}

/** The starter reports the same field for memory pressure and for exceeding the combined worker budget. */
function shortOfMemory(bytes: number, inGroups: boolean): string {
  const isMac = process.platform === "darwin";
  if (inGroups && !isMac) {
    return (
      "Either the machine or its container was short of memory, or the workers exceeded their combined limit. " +
      `The starter reported ${Math.round(bytes / 2 ** 20)} MiB for this worker. ` +
      "Check the outer limit, compare the active `keepForServiceMiB` with your service's peak usage and leave enough room for all workers. " +
      'See docs/memory.md, "A memory group for each worker process".'
    );
  }
  return (
    `${isMac ? "The machine is" : "The machine or its container is"} short of memory, and ${isMac ? "macOS" : "Linux"} counts ` +
    `${Math.round(bytes / 2 ** 20)} MiB for this process, more than one may have then. ` +
    `That need not be the fault of its programs: something else may have filled ${isMac ? "the machine, and shared bytes count once for each run" : "it"}. ` +
    "A repeat may succeed. If this comes again, lower the limits, or for runs `maxRuns`: docs/api.md, \"When memory runs out\"."
  );
}

/** If the starter has ended it by itself. `inGroups`: whether workers have memory groups. */
function whyEnded({ memory, threads, headless, filled }: Extract<Message, { readonly ended: number }>, inGroups: boolean): string | undefined {
  if (filled !== undefined) {
    return (
      `It wanted more memory than one process may have here now, ${Math.round(filled / 2 ** 20)} MiB, and Linux ended it. No other process was ended for that. ` +
      "Lower the limits, or `maxRunsPerTenant`, or give the machine or its container more memory: docs/memory.md, \"A memory group for each worker process\"."
    );
  }
  if (memory !== undefined) return shortOfMemory(memory, inGroups);
  const isStrange = "So a program in it has probably broken out of V8.";
  if (threads !== undefined) return `It had ${threads} threads, more than isotape ever starts there. ${isStrange}`;
  if (headless !== undefined) return `Its first thread had ended and others went on, which isotape never does. ${isStrange}`;
  return undefined;
}

function nameOf(signal: number | null): NodeJS.Signals | null {
  if (signal === null) return null;
  const known = Object.entries(constants.signals).find(([, number]) => number === signal);
  return (known?.[0] ?? `number ${signal}`) as NodeJS.Signals;
}
