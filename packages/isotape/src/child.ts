import { type ChildProcess, spawn } from "node:child_process";
import { AsyncLocalStorage } from "node:async_hooks";
import type { Socket } from "node:net";
import { IsotapeError } from "./errors.ts";
import { Outbox } from "./outbox.ts";
import { type FromWorker, ProtocolError, Session, type Unavailable } from "./protocol/index.ts";

/** How long a worker may take for what it does in moments. Then the process is ended. */
const START_MS = 30_000;
const STALL_MS = 30_000;
/** It is late only if it still is this long after that was seen: what it sent may wait to be read. */
const SEEN_MS = 500;

/** Most the process may ever write to descriptor 2, and what is kept of it. */
const NOTE_BYTES = 64 * 1024;
export const NOTE_KEPT = 1024;
const NOTE_SHOWN = 300;

export type WorkMessage = Exclude<FromWorker, { readonly type: "ready" | "unavailable" }>;

/**
 * Whom the process is for: one tenant or setup that waits for it, one tenant that is not there yet, or tenants who do
 * not trust each other. The worker does some work ahead for the second. For the last it gives programs coarse clocks,
 * and lets no run wait for a program that does not stop.
 */
export type Whom = "one" | "later" | "all";
const OPTIONS = { one: [], later: ["--ahead"], all: ["--shared-process"] } as const satisfies Record<Whom, readonly string[]>;

/** Who started the process. */
export interface ChildOwner {
  /** It is up. Nothing of any program has run before this. */
  ready(): void;
  message(message: WorkMessage): void;
  /** The id of these shared bytes, which stand in the answer that is being written. Undefined for anything else. */
  sharedBytesId(value: object): number | undefined;
  /** It takes nothing more, because it was told to end or has ended. `gone` follows. */
  ending(): void;
  /** It has ended, and nothing more comes from it. */
  gone(reason: string): void;
}

/** For what outlives the call that started it: it must not keep that caller's `AsyncLocalStorage`. */
export const inNoContext = AsyncLocalStorage.snapshot();

/** One process of the worker's program, from its start to its end. Does not know what runs in it. */
export class Child {
  readonly session = new Session((value) => this.#owner.sharedBytesId(value));
  readonly outbox = new Outbox();

  #owner: ChildOwner;
  readonly #binary: string;
  readonly #whom: Whom;
  readonly #noteShown: number;
  /** None before its start, or if the system refused it. */
  #process: ChildProcess | undefined;
  #startedAt = Infinity;
  #launched = false;
  #ready = false;
  #lateSince: number | undefined;
  /** It was told to end, and why, if not because there is nothing to do. */
  #ending = false;
  #why: string | undefined;
  /** What it says is no longer believed. */
  #deaf = false;
  #unavailable: Unavailable | undefined;
  #failure: string | undefined;
  #note = Buffer.alloc(0);
  #noteBytes = 0;
  #gone = false;

  /**
   * It can be given messages at once, and the system starts it with `launch`. `noteShown` is how much of its last line
   * may stand in a reason.
   */
  constructor(binary: string, whom: Whom, owner: ChildOwner, noteShown = NOTE_SHOWN) {
    this.#binary = binary;
    this.#whom = whom;
    this.#owner = owner;
    this.#noteShown = noteShown;
    this.outbox.send(this.session.hello(), []);
  }

  /** What it says and what becomes of it is this owner's business from now on. The one before hears nothing more. */
  handTo(owner: ChildOwner): void {
    this.#owner = owner;
  }

  launch(): void {
    // It ended before it began, and nobody would end it again.
    if (this.#ending) return;
    this.#launched = true;
    this.#startedAt = performance.now();
    try {
      this.#process = inNoContext(launch, this.#binary, this.#whom);
    } catch (error) {
      this.#failed(error);
      return;
    }
    const child = this.#process;
    child.on("error", (error) => this.#failed(error));
    if (child.pid === undefined) return;
    child.on("exit", () => this.#owner.ending());
    child.on("close", (code, signal) => this.#finish(code, signal));
    // The process is one that keeps the service alive only while something runs in it, by way of `stdout`.
    child.unref();
    const [stdin, stdout, stderr] = child.stdio.slice(0, 3) as [Socket, Socket, Socket];
    stdin.unref();
    stderr.unref();
    // A pipe closes when its process ends, and otherwise never.
    stdin.on("error", () => this.end());
    stdout.on("error", () => this.end());
    stderr.on("error", () => {});
    stdout.on("end", () => this.end());
    stdout.on("data", this.#read);
    stderr.on("data", this.#readNote);
    this.outbox.open(stdin);
  }

  get isLaunched(): boolean {
    return this.#launched;
  }

  /** Whether anything given to it may have begun. */
  get began(): boolean {
    return this.#ready && this.#unavailable === undefined;
  }

  get isReady(): boolean {
    return this.#ready;
  }

  /** It was told to end, or has ended. */
  get isEnding(): boolean {
    return this.#ending;
  }

  /** Whether the service may not end while this process is there. It may not at first. */
  keepsService(keeps: boolean): void {
    const stdout = this.#process?.stdout as Socket | undefined;
    if (keeps) stdout?.ref();
    else stdout?.unref();
  }

  /** Ends the process now, for the reason given. */
  end(why?: string): void {
    if (this.#ending) return;
    this.#ending = true;
    this.#why = why;
    this.outbox.close();
    this.#owner.ending();
    if (!this.#launched) return this.#finish(null, null);
    const child = this.#process;
    if (child?.pid === undefined) return;
    // What waits for its end keeps the service alive.
    child.ref();
    for (const stream of [child.stdout, child.stderr]) (stream as Socket).ref();
    child.kill("SIGKILL");
  }

  /** Ends the process if it is late with something, or with `work`, a text about that. Called from time to time. */
  check(now: number, work: string | undefined): void {
    if (this.#ending) return;
    const why = this.#lateness(now) ?? work;
    if (why === undefined) this.#lateSince = undefined;
    else if (this.#lateSince === undefined) this.#lateSince = now;
    else if (now - this.#lateSince >= SEEN_MS) this.end(why);
  }

  #lateness(now: number): string | undefined {
    const { fullSince = Infinity } = this.outbox;
    if (!this.#ready && now - this.#startedAt > START_MS) return "It was not ready in time.";
    if (now - fullSince > STALL_MS) return "It stopped reading.";
    return undefined;
  }

  readonly #read = (chunk: Buffer): void => {
    if (this.#deaf) return;
    try {
      this.session.receive(chunk, this.#accept);
    } catch (error) {
      this.#deaf = true;
      this.end(error instanceof ProtocolError ? error.message : `Its message could not be read: ${error}`);
    }
  };

  readonly #accept = (message: FromWorker): void => {
    switch (message.type) {
      case "ready":
        this.#ready = true;
        return this.#owner.ready();
      case "unavailable":
        this.#unavailable = message;
        return this.end();
      default:
        return this.#owner.message(message);
    }
  };

  readonly #readNote = (chunk: Buffer): void => {
    this.#noteBytes += chunk.length;
    if (this.#noteBytes > NOTE_BYTES) this.end("It wrote too much to its error output.");
    else this.#note = Buffer.concat([this.#note, chunk]).subarray(-NOTE_KEPT);
  };

  /** The system could not start it. */
  #failed(error: unknown): void {
    if (this.#process?.pid !== undefined) return;
    this.#failure = error instanceof Error ? error.message : String(error);
    // Not from within the constructor: the owner does not have it yet.
    process.nextTick(() => this.#finish(null, null));
  }

  #finish(code: number | null, signal: NodeJS.Signals | null): void {
    if (this.#gone) return;
    this.#gone = true;
    this.#ending = true;
    this.outbox.close();
    this.#owner.ending();
    this.#owner.gone(this.#reason(code, signal));
  }

  #reason(code: number | null, signal: NodeJS.Signals | null): string {
    if (this.#failure !== undefined) return this.#failure;
    const parts = [
      // If it was killed for a reason of ours, the signal says nothing.
      this.#why !== undefined && (signal === "SIGKILL" || this.#process === undefined)
        ? `isotape ended the worker process. ${this.#why}`
        : `The worker process ended with ${signal === null ? `exit code ${code}` : `signal ${signal}`}.`,
    ];
    const line = this.#note.toString("latin1").trimEnd().split("\n").at(-1)!;
    if (line !== "") parts.push(`Its last line: ${printable(line, this.#noteShown)}`);
    return parts.join(" ");
  }

  /** The error for what was given to a process that is gone and never `began`. */
  refusal(reason: string): IsotapeError {
    if (this.#unavailable?.what === "sandbox") {
      return new IsotapeError(
        "ISOTAPE_SANDBOX_UNAVAILABLE",
        // Whole: what to do comes last in it, and is not the same on every system.
        `isotape runs no program without its sandbox. The worker process said: ${printable(this.#unavailable.message, NOTE_KEPT)}.`,
      );
    }
    const why = this.#unavailable === undefined ? reason : printable(this.#unavailable.message);
    return new IsotapeError("ISOTAPE_WORKER_START_FAILED", `A worker process could not start. ${why}`);
  }
}

function launch(binary: string, whom: Whom): ChildProcess {
  return spawn(binary, ["serve", ...OPTIONS[whom]], {
    stdio: ["pipe", "pipe", "pipe"],
    env: { TZ: "UTC", LC_ALL: "en_US.UTF-8" },
    cwd: "/",
    // A process group of its own: Ctrl+C in a terminal goes to the service, which may want to finish.
    detached: true,
  });
}

/** Text of the worker, which a program that broke V8 may have written: nothing that a terminal or log acts on. */
function printable(text: string, length = NOTE_SHOWN): string {
  return text.slice(0, length).replace(/[^\x20-\x7e]/g, "?");
}
