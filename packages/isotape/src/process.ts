import { hash } from "node:crypto";
import { Child, type ChildOwner, type WorkMessage } from "./child.ts";
import type { State } from "./environment.ts";
import { copyOf } from "./options.ts";
import type { Outgoing } from "./outbox.ts";
import { type Answer, ProtocolError, type Session } from "./protocol/index.ts";
import { MAX_KEY_UNITS } from "./protocol/names.ts";
import type { Link, Run } from "./run.ts";
import { busyUntil, heapOf, LATE_MS, type Place } from "./schedule.ts";

/** Source texts a process keeps: this much in all, each counted with so much on top. */
const TEXT_BYTES = 8 * 1024 * 1024;
const TEXT_OVERHEAD = 4096;
const TENANTS = 10_000;

/** For the input of a run, on top of its wall limit. */
export const SEND_MS = 30_000;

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

/** One worker process: hands it runs, calls host functions for it, and ends it when it breaks a rule. */
export class WorkerProcess implements ChildOwner, Place {
  /** For its owner: whom it runs programs for. */
  readonly domain: string;
  /** Nothing runs in it since then. */
  idleSince = performance.now();
  /** For its owner: the one that takes its place when it is gone, and the one whose place it takes. */
  successor: WorkerProcess | undefined;
  predecessor: WorkerProcess | undefined;

  readonly #owner: Owner;
  readonly #child: Child;
  /** Runs that have a place here: also ended ones whose answers are still being written. */
  readonly #runs = new Map<number, Run>();
  readonly #texts = new Map<TextKey, Text>();
  #textBytes = 0;
  /** States it has, or is being sent. */
  readonly #states = new Map<State, Outgoing>();
  /** Those of the last run, by their place in it: the next one often has the same. */
  #recent: Text[] = [];
  readonly #tenants = new Map<string, number>();
  #lastTenant = 0;
  #heapMiB = 0;
  /** Runs it was ever given. */
  #given = 0;
  /** Also those that were taken back before they were sent. */
  #taken = 0;
  /** Since when it takes no more runs. */
  #isLeaving = false;
  #isWornOut = false;
  #leavingSince = Infinity;
  #awake = true;

  /** It takes runs at once, and the system starts it with `launch`. */
  constructor(binary: string, shared: boolean, domain: string, owner: Owner) {
    this.domain = domain;
    this.#owner = owner;
    this.#child = new Child(binary, shared, this);
  }

  launch(): void {
    this.#child.launch();
  }

  /** For the tests: test/holds.ts has what must be true of it after every step. */
  get state() {
    return {
      runs: this.#runs,
      texts: this.#texts,
      textBytes: this.#textBytes,
      states: this.#states,
      wasEnded: this.#child.isEnding,
      session: this.#child.session.state,
      outbox: this.#child.outbox.waiting,
      fullSince: this.#child.outbox.fullSince,
    };
  }

  get idle(): boolean {
    return this.#runs.size === 0;
  }

  get runs(): Iterable<Run> {
    return this.#runs.values();
  }

  get heapMiB(): number {
    return this.#heapMiB;
  }

  get taken(): number {
    return this.#taken;
  }

  get isReady(): boolean {
    return this.#child.isReady;
  }

  get leavingSince(): number {
    return this.#leavingSince;
  }

  get busyUntil(): number {
    return busyUntil(this);
  }

  get isLaunched(): boolean {
    return this.#child.isLaunched;
  }

  /** Whether it will take no more runs, ever. */
  get isLeaving(): boolean {
    return this.#isLeaving;
  }

  get isWornOut(): boolean {
    return this.#isWornOut;
  }

  /** It is worn out, and others need its place: from now on its runs have some seconds, whatever happens. */
  makeRoom(): void {
    this.#leavingSince = Math.min(this.#leavingSince, performance.now());
  }

  /** Whether it is about to be gone. One that is leaving may first go on with the runs it has. */
  get isEnding(): boolean {
    return this.#child.isEnding || (this.isLeaving && this.idle);
  }

  start(run: Run): void {
    const { tenant, code, modules, environment, hostNames, input, limits } = run.request;
    const texts = [code, ...modules.map(([, source]) => source)].map((source, place) => this.#text(source, place));
    this.#recent = texts;
    const state = environment && this.#state(environment);
    let started: ReturnType<Session["start"]>;
    try {
      started = this.#child.session.start({
        tenant: this.#tenant(tenant),
        code: texts[0]!.id,
        modules: modules.map(([name], i) => [name, texts[i + 1]!.id] as const),
        environment: environment?.id,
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
    this.#taken++;
    this.#runs.set(id, run);
    this.#heapMiB += heapOf(run);
    const now = performance.now();
    run.startedAt = now;
    for (const text of texts) text.unsent++;
    run.texts = texts;
    const needs = texts.map((text) => text.message);
    if (state !== undefined) needs.push(state);
    const hasState = state?.sent !== false;
    run.start = this.#child.outbox.send(frames, needs, () => {
      this.#releaseTexts(run);
      if (hasState) return this.#setDeadline(run);
      // The state is large, and that it had to go first was a part of the wait.
      run.startedAt = performance.now();
      this.#moved([run]);
    });
    this.#setDeadline(run);
    if (!this.#awake) this.#child.keepsService(true);
    this.#awake = true;
  }

  /** The service may end while this process waits for work. */
  sleep(): void {
    if (!this.#awake || this.isLeaving) return;
    this.#child.keepsService(false);
    this.#awake = false;
  }

  cancel(run: Run): void {
    if (run.cancelled) return;
    run.cancelled = true;
    run.stoppedAt = performance.now();
    // A worker that does not take what it is sent has to be ended in time, and a run it still owes an end is what
    // does that. So then this one stays, with its place: or without a limit, runs would come, go and leave texts.
    if (this.#child.outbox.fullSince === undefined && this.#child.outbox.withdraw(run.start!)) {
      // The worker never hears of it.
      this.#given--;
      this.#child.session.forget(run.id);
      this.#releaseTexts(run);
      run.endUnstarted();
      this.#free(run);
      return;
    }
    const frames = this.#child.session.cancel(run.id);
    if (frames === undefined) return;
    // Not after an answer: a large one must not delay it.
    this.#child.outbox.send(frames, [run.start]);
    this.#moved([run]);
  }

  /** The state is to be forgotten here. No run that names it is on its way. */
  release(state: State): void {
    const message = this.#states.get(state);
    if (message === undefined) return;
    this.#states.delete(state);
    this.#forgetObject(state.id, message);
  }

  /** Ends the process now. Runs in it are lost, for the reason given. */
  end(why?: string): void {
    this.#child.end(why);
  }

  /** Ends the process if it is late with something. Called from time to time. */
  check(now: number): void {
    this.#child.check(now, this.#lateness(now));
  }

  #lateness(now: number): string | undefined {
    if (now - this.#leavingSince > LATE_MS) {
      return this.#isWornOut
        ? "Programs had left too much in it, and a run of another tenant waited for its place."
        : "A program in it did not stop.";
    }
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
    if (!this.#child.isReady) return;
    const { cancelled, settled, start, request } = run;
    const time = cancelled || settled ? 0 : request.limits.wallMs + (start?.sent === true ? 0 : SEND_MS);
    run.deadline = Math.min(run.deadline, performance.now() + time + LATE_MS);
  }

  #tenant(name: string): number {
    let number = this.#tenants.get(name);
    if (number === undefined) {
      if (this.#tenants.size >= TENANTS) this.#forgetTenant();
      number = this.#lastTenant = (this.#lastTenant % 0xffff_ffff) + 1;
      this.#tenants.set(name, number);
    }
    return number;
  }

  /**
   * Who is forgotten gets a new number, and what was compiled under the old one is not used. Never one with a run
   * here: the worker adds up by the number what the programs of a tenant hold.
   */
  #forgetTenant(): void {
    const here = new Set<string>();
    for (const run of this.#runs.values()) here.add(run.request.tenant);
    for (const name of this.#tenants.keys()) {
      if (here.has(name)) continue;
      this.#tenants.delete(name);
      return;
    }
  }

  #text(source: string, place: number): Text {
    const recent = this.#recent[place];
    const key = recent?.source === source ? recent.key : keyOf(source);
    let text = this.#texts.get(key);
    if (text === undefined) {
      const id = this.#owner.ids.take();
      const frames = this.#child.session.loadText(id, source);
      let size = TEXT_OVERHEAD;
      for (const frame of frames) for (const piece of frame) size += piece.length;
      const message = this.#child.outbox.send(frames, []);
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
      this.#forgetObject(text.id, text.message);
      this.#owner.ids.free(text.id);
      if (this.#textBytes <= TEXT_BYTES) return;
    }
  }

  #state(state: State): Outgoing {
    let message = this.#states.get(state);
    if (message === undefined) {
      message = this.#child.outbox.send(this.#child.session.loadEnvironment(state.id, state.bytes), []);
      this.#states.set(state, message);
      state.holders.add(this);
    }
    return message;
  }

  /** `message` brought it. If the worker never got that, it hears nothing of the end either. */
  #forgetObject(id: number, message: Outgoing): void {
    const release = this.#child.session.release(id);
    if (!this.#child.outbox.withdraw(message)) this.#child.outbox.send(release, [message]);
  }

  ready(): void {
    const now = performance.now();
    for (const run of this.#runs.values()) run.startedAt = now;
    this.#moved(this.#runs.values());
  }

  message(message: WorkMessage): void {
    if (message.type === "leaving" || message.type === "worn-out") {
      this.#isWornOut = message.type === "worn-out";
      this.#leaves(this.#isWornOut ? Infinity : performance.now());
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
        if (!run.settled && !this.#child.isEnding) answerLater(run.link, message.call, message.fn, run.invoke(message));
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
  }

  answer(run: Run, call: number, fn: number, answer: Answer): void {
    const frames = this.#encode(run, call, fn, answer);
    run.answered(call);
    if (frames === undefined || this.#child.isEnding) return;
    run.unsent++;
    run.lastAnswer = this.#child.outbox.send(frames, [run.lastAnswer], () => {
      run.unsent--;
      if (run.settled && run.unsent === 0) this.#free(run);
    });
  }

  #encode(run: Run, call: number, fn: number, answer: Answer): ReturnType<Session["answer"]> {
    try {
      return this.#child.session.answer(run.id, call, answer);
    } catch (error) {
      run.answerCannotCross(fn, error);
      return this.#child.session.answer(run.id, call, { type: "failed" });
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

  ending(): void {
    this.#isWornOut = false;
    this.#leaves(performance.now());
  }

  /** Takes no more runs, and those it has may go on for some seconds after `since`. */
  #leaves(since: number): void {
    this.#leavingSince = Math.min(this.#leavingSince, since);
    // One that was leaving already could go on with its runs. If it is ending, its place can go to the next run from now
    // on. If it had no run, that was so before, and the pool looks once for nothing.
    if (this.isLeaving) return this.#owner.moved();
    this.#isLeaving = true;
    this.#owner.leaving(this);
  }

  gone(reason: string): void {
    for (const run of this.#runs.values()) {
      if (!run.settled) {
        if (this.#child.began) run.lose(this.#given === 1, reason);
        else if (run.cancelled) run.endUnstarted();
        else run.reject(this.#child.refusal(reason));
      }
      this.#free(run);
    }
    for (const { id } of this.#texts.values()) this.#owner.ids.free(id);
    for (const state of this.#states.keys()) state.holders.delete(this);
    this.#owner.gone(this);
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
