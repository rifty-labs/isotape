import { AsyncLocalStorage } from "node:async_hooks";
import { type ChildProcess, spawn } from "node:child_process";
import { hash } from "node:crypto";
import type { Socket } from "node:net";
import { IsotapeError } from "./errors.ts";
import { copyOf } from "./options.ts";
import { Outbox, type Outgoing } from "./outbox.ts";
import { type Answer, type FromWorker, ProtocolError, Session, type Unavailable } from "./protocol/index.ts";
import { MAX_KEY_UNITS } from "./protocol/names.ts";
import type { Link, Run } from "./run.ts";

/** What all heaps of one process may take together; docs/protocol.md, "Heap". */
const HEAP_MIB = 3584;
/** What V8 may take of it for one run beyond `heapMiB`. */
const HEAP_MARGIN_MIB = 48;
/** Source texts a process keeps: this much in all, each counted with so much on top. */
const TEXT_BYTES = 8 * 1024 * 1024;
const TEXT_OVERHEAD = 4096;
const TENANTS = 10_000;

/** How long a worker may take for what it does in moments. Then the process is ended. */
const START_MS = 30_000;
const STALL_MS = 30_000;
/** For the input of a run, on top of its wall limit. */
const SEND_MS = 30_000;
/** A worker ends a program that ignores its limit itself, after one second. This is for one that does not. */
const LATE_MS = 10_000;
/** It is late only if it still is this long after that was seen: what it sent may wait to be read. */
const SEEN_MS = 500;

/** Most the process may ever write to descriptor 2, and what is kept of it. */
const NOTE_BYTES = 64 * 1024;
const NOTE_KEPT = 1024;
const NOTE_SHOWN = 300;

export interface Text {
  readonly key: TextKey;
  readonly id: number;
  readonly source: string;
  readonly size: number;
  readonly message: Outgoing;
  /** Runs that name it, whose `start` has not gone out. */
  unsent: number;
}

/** The name of a text in the store: itself if it is short, a number made of it if not. So none is taken for another. */
type TextKey = string | bigint;

/** Numbers from 1 to 2^32-1 that name one thing at a time, in all processes. */
export class ObjectIds {
  readonly #used = new Set<number>();
  #last = 0;

  take(): number {
    do this.#last = (this.#last % 0xffff_ffff) + 1;
    while (this.#used.has(this.#last));
    this.#used.add(this.#last);
    return this.#last;
  }

  free(id: number): void {
    this.#used.delete(id);
  }
}

/** Who has the process, and decides what runs in it. */
export interface Owner {
  readonly ids: ObjectIds;
  /** The run has left the process: it is settled, or `handBack` was called before. */
  freed(process: WorkerProcess, run: Run): void;
  /** Nothing of the run has begun. It is for another process. */
  handBack(run: Run): void;
  /** The process takes no more runs. Those in it may still end. */
  leaving(process: WorkerProcess): void;
  /** Its `busyUntil` or its `isEnding` is another one now. */
  moved(): void;
  /** The process has ended, and every run in it is settled. */
  gone(process: WorkerProcess): void;
}

/** For what outlives the call of `run` that started it: it must not keep that caller's `AsyncLocalStorage`. */
export const inNoContext = AsyncLocalStorage.snapshot();

/** One worker process: hands it runs, calls host functions for it, and ends it when it breaks a rule. */
export class WorkerProcess {
  /** For its owner: whom it runs programs for. */
  readonly domain: string;
  /** Nothing runs in it since then. */
  idleSince = performance.now();
  /** For its owner: the one that takes its place when it is gone, and the one whose place it takes. */
  successor: WorkerProcess | undefined;
  predecessor: WorkerProcess | undefined;

  readonly #owner: Owner;
  readonly #binary: string;
  /** None before its start, or if the system refused it. */
  #child: ChildProcess | undefined;
  readonly #outbox = new Outbox();
  readonly #session = new Session(() => undefined);
  /** Runs that have a place here: also ended ones whose answers are still being written. */
  readonly #runs = new Map<number, Run>();
  readonly #texts = new Map<TextKey, Text>();
  #textBytes = 0;
  /** Those of the last run, by their place in it: the next one often has the same. */
  #recent: Text[] = [];
  readonly #tenants = new Map<string, number>();
  #lastTenant = 0;
  #heapMiB = 0;
  /** Runs it was ever given. */
  #given = 0;
  #startedAt = Infinity;
  #launched = false;
  #ready = false;
  /** Since when it takes no more runs. */
  #leavingSince = Infinity;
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
  #awake = true;
  #gone = false;

  /** It takes runs at once, and the system starts it with `launch`. */
  constructor(binary: string, domain: string, owner: Owner) {
    this.domain = domain;
    this.#owner = owner;
    this.#binary = binary;
    this.#outbox.send(this.#session.hello(), []);
  }

  launch(): void {
    // It ended before it began, and nobody would end it again.
    if (this.#ending) return;
    this.#launched = true;
    this.#startedAt = performance.now();
    try {
      this.#child = inNoContext(launch, this.#binary);
    } catch (error) {
      this.#failed(error);
      return;
    }
    const child = this.#child;
    child.on("error", (error) => this.#failed(error));
    if (child.pid === undefined) return;
    child.on("exit", () => this.#leave());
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
    this.#outbox.open(stdin);
  }

  /** For the tests: test/holds.ts has what must be true of it after every step. */
  get state() {
    return {
      runs: this.#runs,
      heapMiB: this.#heapMiB,
      texts: this.#texts,
      textBytes: this.#textBytes,
      isReady: this.#ready,
      wasEnded: this.#ending,
      leavingSince: this.#leavingSince,
      inSession: this.#session.runs,
      outbox: this.#outbox.waiting,
      fullSince: this.#outbox.fullSince,
    };
  }

  get idle(): boolean {
    return this.#runs.size === 0;
  }

  /**
   * When it is idle, but for a few seconds: each of its runs has reached its wall limit then, or was cancelled or
   * has ended already, or the process is ended.
   */
  get busyUntil(): number {
    let until = 0;
    for (const { startedAt, stoppedAt, request } of this.#runs.values()) {
      until = Math.max(until, Math.min(startedAt + request.limits.wallMs, stoppedAt));
    }
    return Math.min(until, this.#leavingSince + LATE_MS);
  }

  get isLaunched(): boolean {
    return this.#launched;
  }

  /** Whether it will take no more runs, ever. */
  get isLeaving(): boolean {
    return this.#leavingSince < Infinity;
  }

  /** Whether it is about to be gone. One that is leaving may first go on for seconds with the runs it has. */
  get isEnding(): boolean {
    return this.#ending || (this.isLeaving && this.idle);
  }

  /** Whether the heap that all programs of a process share has room for this one. */
  fits(run: Run): boolean {
    return this.#heapMiB + heapOf(run) <= HEAP_MIB;
  }

  start(run: Run): void {
    const { tenant, code, modules, hostNames, input, limits } = run.request;
    const texts = [code, ...modules.map(([, source]) => source)].map((source, place) => this.#text(source, place));
    this.#recent = texts;
    let started: ReturnType<Session["start"]>;
    try {
      started = this.#session.start({
        tenant: this.#tenant(tenant),
        code: texts[0]!.id,
        modules: modules.map(([name], i) => [name, texts[i + 1]!.id] as const),
        host: hostNames,
        input,
        limits,
      });
    } catch (error) {
      // Its texts are in the store already, and no `start` will go out and make room.
      this.#dropTexts();
      throw error;
    }
    const { run: id, frames } = started;
    run.id = id;
    run.handed++;
    run.deadline = Infinity;
    this.#given++;
    this.#runs.set(id, run);
    this.#heapMiB += heapOf(run);
    const now = performance.now();
    run.startedAt = now;
    for (const text of texts) text.unsent++;
    run.texts = texts;
    run.start = this.#outbox.send(frames, texts.map((text) => text.message), () => {
      this.#releaseTexts(run);
      this.#setDeadline(run);
    });
    this.#setDeadline(run);
    if (!this.#awake) (this.#child?.stdout as Socket | undefined)?.ref();
    this.#awake = true;
  }

  /** The service may end while this process waits for work. */
  sleep(): void {
    if (!this.#awake || this.isLeaving) return;
    (this.#child?.stdout as Socket | undefined)?.unref();
    this.#awake = false;
  }

  cancel(run: Run): void {
    if (run.cancelled) return;
    run.cancelled = true;
    run.stoppedAt = performance.now();
    // A worker that does not take what it is sent has to be ended in time, and a run it still owes an end is what
    // does that. So then this one stays, with its place: or without a limit, runs would come, go and leave texts.
    if (this.#outbox.fullSince === undefined && this.#outbox.withdraw(run.start!)) {
      // The worker never hears of it.
      this.#given--;
      this.#session.forget(run.id);
      this.#releaseTexts(run);
      run.endUnstarted();
      this.#free(run);
      return;
    }
    const frames = this.#session.cancel(run.id);
    if (frames === undefined) return;
    // Not after an answer: a large one must not delay it.
    this.#outbox.send(frames, [run.start]);
    this.#moved([run]);
  }

  /** Ends the process now. Runs in it are lost, for the reason given. */
  end(why?: string): void {
    if (this.#ending) return;
    this.#ending = true;
    this.#why = why;
    this.#outbox.close();
    // One that was leaving already could go on with its runs. From now on its place can go to the next run. If it had
    // no run, that was so before, and the pool looks once for nothing.
    if (this.isLeaving) this.#owner.moved();
    else this.#leave();
    if (!this.#launched) return this.#finish(null, null);
    const child = this.#child;
    if (child?.pid === undefined) return;
    // What waits for its end keeps the service alive.
    child.ref();
    for (const stream of [child.stdout, child.stderr]) (stream as Socket).ref();
    child.kill("SIGKILL");
  }

  /** Ends the process if it is late with something. Called from time to time. */
  check(now: number): void {
    if (this.#ending) return;
    const why = this.#lateness(now);
    if (why === undefined) this.#lateSince = undefined;
    else if (this.#lateSince === undefined) this.#lateSince = now;
    else if (now - this.#lateSince >= SEEN_MS) this.end(why);
  }

  #lateness(now: number): string | undefined {
    const { fullSince = Infinity } = this.#outbox;
    if (!this.#ready && now - this.#startedAt > START_MS) return "It was not ready in time.";
    if (now - fullSince > STALL_MS) return "It stopped reading.";
    if (now - this.#leavingSince > LATE_MS) return "A program in it did not stop.";
    // Also for a run that has ended and whose answers it does not take: that one still has its place.
    for (const run of this.#runs.values()) if (now > run.deadline) return "A program in it did not stop.";
    return undefined;
  }

  /** After each change of `startedAt` or `stoppedAt` in a run that stays: the process is idle at another time. */
  #moved(runs: Iterable<Run>): void {
    for (const run of runs) this.#setDeadline(run);
    this.#owner.moved();
  }

  /** Again after each step of the run. A worker that reads slowly must not put it off. */
  #setDeadline(run: Run): void {
    if (!this.#ready) return;
    const { cancelled, settled, start, request } = run;
    const time = cancelled || settled ? 0 : request.limits.wallMs + (start?.sent === true ? 0 : SEND_MS);
    run.deadline = Math.min(run.deadline, performance.now() + time + LATE_MS);
  }

  #tenant(name: string): number {
    let number = this.#tenants.get(name);
    if (number === undefined) {
      // Who is forgotten gets a new number, and what was compiled under the old one is not used.
      if (this.#tenants.size === TENANTS) this.#tenants.delete(this.#tenants.keys().next().value!);
      number = this.#lastTenant = (this.#lastTenant % 0xffff_ffff) + 1;
      this.#tenants.set(name, number);
    }
    return number;
  }

  #text(source: string, place: number): Text {
    const recent = this.#recent[place];
    const key = recent?.source === source ? recent.key : keyOf(source);
    let text = this.#texts.get(key);
    if (text === undefined) {
      const id = this.#owner.ids.take();
      const frames = this.#session.loadText(id, source);
      let size = TEXT_OVERHEAD;
      for (const frame of frames) for (const piece of frame) size += piece.length;
      const message = this.#outbox.send(frames, []);
      const own = copyOf(source);
      text = { key: typeof key === "string" ? own : key, id, source: own, size, message, unsent: 0 };
      this.#textBytes += size;
    } else {
      // The map is in the order of use, the longest unused first.
      this.#texts.delete(key);
    }
    this.#texts.set(text.key, text);
    return text;
  }

  /** Its `start` needs them no more. */
  #releaseTexts(run: Run): void {
    for (const text of run.texts) text.unsent--;
    run.texts = [];
    this.#dropTexts();
  }

  #dropTexts(): void {
    if (this.#textBytes <= TEXT_BYTES) return;
    for (const text of this.#texts.values()) {
      // A run on its way still names it. Runs that have begun keep what they need.
      if (text.unsent > 0) continue;
      this.#texts.delete(text.key);
      this.#recent = [];
      this.#textBytes -= text.size;
      const release = this.#session.release(text.id);
      if (!this.#outbox.withdraw(text.message)) this.#outbox.send(release, [text.message]);
      this.#owner.ids.free(text.id);
      if (this.#textBytes <= TEXT_BYTES) return;
    }
  }

  readonly #read = (chunk: Buffer): void => {
    if (this.#deaf) return;
    try {
      this.#session.receive(chunk, this.#accept);
    } catch (error) {
      this.#deaf = true;
      this.end(error instanceof ProtocolError ? error.message : `Its message could not be read: ${error}`);
    }
  };

  readonly #accept = (message: FromWorker): void => {
    switch (message.type) {
      case "ready": {
        this.#ready = true;
        const now = performance.now();
        for (const run of this.#runs.values()) run.startedAt = now;
        this.#moved(this.#runs.values());
        return;
      }
      case "unavailable":
        this.#unavailable = message;
        this.end();
        return;
      case "leaving":
        this.#leave();
        if (this.idle) this.end();
        return;
    }
    const run = this.#runs.get(message.run)!;
    // It cannot know of a run it has not been sent. If it did, its answers would pile up here unread.
    if (run.start?.sent !== true) throw new ProtocolError("unknown-run");
    if (message.type === "call") {
      run.called(message);
      // A call is open until its answer is with the pipe: so answers nobody reads cannot pile up.
      if (run.openCalls > run.request.limits.hostCalls) throw new ProtocolError("too-many-calls");
      // Later, because it runs code of the service, which may call `run` or `close`.
      queueMicrotask(() => {
        if (!run.settled && !this.#ending) answerLater(run.link, message.call, message.fn, run.invoke(message));
      });
      return;
    }
    if (message.outcome.type !== "not-begun") run.end(message);
    else if (run.cancelled) run.endUnstarted();
    else {
      this.#free(run);
      return;
    }
    if (run.unsent === 0) return this.#free(run);
    this.#moved([run]);
  };

  answer(run: Run, call: number, fn: number, answer: Answer): void {
    const frames = this.#encode(run, call, fn, answer);
    run.answered(call);
    if (frames === undefined || this.#ending) return;
    run.unsent++;
    run.lastAnswer = this.#outbox.send(frames, [run.lastAnswer], () => {
      run.unsent--;
      if (run.settled && run.unsent === 0) this.#free(run);
    });
  }

  #encode(run: Run, call: number, fn: number, answer: Answer): ReturnType<Session["answer"]> {
    try {
      return this.#session.answer(run.id, call, answer);
    } catch (error) {
      run.answerCannotCross(fn, error);
      return this.#session.answer(run.id, call, { type: "failed" });
    }
  }

  /** Gives up the run's place. One that is not settled goes back to the queue. */
  #free(run: Run): void {
    this.#runs.delete(run.id);
    this.#heapMiB -= heapOf(run);
    if (this.idle) this.idleSince = performance.now();
    if (!run.settled) this.#owner.handBack(run);
    this.#owner.freed(this, run);
    if (this.idle && this.isLeaving) this.end();
  }

  #leave(): void {
    if (this.isLeaving) return;
    this.#leavingSince = performance.now();
    this.#owner.leaving(this);
  }

  readonly #readNote = (chunk: Buffer): void => {
    this.#noteBytes += chunk.length;
    if (this.#noteBytes > NOTE_BYTES) this.end("It wrote too much to its error output.");
    else this.#note = Buffer.concat([this.#note, chunk]).subarray(-NOTE_KEPT);
  };

  /** The system could not start it. */
  #failed(error: unknown): void {
    if (this.#child?.pid !== undefined) return;
    this.#failure = error instanceof Error ? error.message : String(error);
    // Not from within the constructor: the owner does not have it yet.
    process.nextTick(() => this.#finish(null, null));
  }

  #finish(code: number | null, signal: NodeJS.Signals | null): void {
    if (this.#gone) return;
    this.#gone = true;
    this.#ending = true;
    this.#outbox.close();
    this.#leave();
    const reason = this.#reason(code, signal);
    for (const run of this.#runs.values()) {
      if (!run.settled) {
        if (this.#ready && this.#unavailable === undefined) run.lose(this.#given === 1, reason);
        else if (run.cancelled) run.endUnstarted();
        else run.reject(this.#refusal(reason));
      }
      this.#free(run);
    }
    for (const { id } of this.#texts.values()) this.#owner.ids.free(id);
    this.#owner.gone(this);
  }

  #reason(code: number | null, signal: NodeJS.Signals | null): string {
    if (this.#failure !== undefined) return this.#failure;
    const parts = [
      // If it was killed for a reason of ours, the signal says nothing.
      this.#why !== undefined && (signal === "SIGKILL" || this.#child === undefined)
        ? `isotape ended the worker process. ${this.#why}`
        : `The worker process ended with ${signal === null ? `exit code ${code}` : `signal ${signal}`}.`,
    ];
    const line = this.#note.toString("latin1").trimEnd().split("\n").at(-1)!;
    if (line !== "") parts.push(`Its last line: ${printable(line)}`);
    return parts.join(" ");
  }

  #refusal(reason: string): IsotapeError {
    if (this.#unavailable?.what === "sandbox") {
      return new IsotapeError(
        "ISOTAPE_SANDBOX_UNAVAILABLE",
        `The operating system refused the sandbox: ${printable(this.#unavailable.message)}. ` +
          "Allow this for your service. isotape runs no program without the sandbox.",
      );
    }
    const why = this.#unavailable === undefined ? reason : printable(this.#unavailable.message);
    return new IsotapeError("ISOTAPE_WORKER_START_FAILED", `A worker process could not start. ${why}`);
  }
}

/**
 * V8 hashes a longer string by its length alone: a tenant with many modules of one length would make each search
 * compare them all, on the event loop of the service. UTF-16, because UTF-8 makes different lone surrogates one.
 */
function keyOf(source: string): TextKey {
  if (source.length <= MAX_KEY_UNITS) return source;
  return BigInt(`0x${hash("sha256", Buffer.from(source, "utf16le"), "hex")}`);
}

/** Apart from the rest, so that the functions made here hold nothing but these. */
function answerLater(link: Link, call: number, fn: number, value: Promise<unknown>): void {
  void value.then(
    (value) => link.run?.process!.answer(link.run, call, fn, { type: "value", value }),
    (error) => link.run?.process!.answer(link.run, call, fn, link.run.failed(fn, error)),
  );
}

function launch(binary: string): ChildProcess {
  return spawn(binary, ["serve"], {
    stdio: ["pipe", "pipe", "pipe"],
    env: { TZ: "UTC", LC_ALL: "en_US.UTF-8" },
    cwd: "/",
    // A process group of its own: Ctrl+C in a terminal goes to the service, which may want to finish.
    detached: true,
  });
}

function heapOf(run: Run): number {
  return run.request.limits.heapMiB + HEAP_MARGIN_MIB;
}

/** Text of the worker, which a program that broke V8 may have written: nothing that a terminal or log acts on. */
function printable(text: string): string {
  return text.slice(0, NOTE_SHOWN).replace(/[^\x20-\x7e]/g, "?");
}
