// Not `{ hash }`: Node before 20.12 has none, and would fail here instead of in `checkNode`, which says what to do.
import * as crypto from "node:crypto";
import * as v8 from "node:v8";
import type { BytesFile, Place as FilePlace } from "./bytes-file.ts";
import { Child, type ChildOwner, type WorkMessage } from "./child.ts";
import { IsotapeError } from "./errors.ts";
import type { Held, HeldOwner, Holder } from "./held.ts";
import { copyOf } from "./options.ts";
import type { Outgoing } from "./outbox.ts";
import { type Answer, ANSWER_WINDOW, bodyLength, type Frame, type Long, ProtocolError, type Session } from "./protocol/index.ts";
import { MAX_KEY_UNITS } from "./protocol/names.ts";
import { HEADER_BYTES } from "./protocol/wire.ts";
import type { Link, Run } from "./run.ts";
import { busyUntil, heapOf, type Place } from "./schedule.ts";
import { type Shared, sharedOf } from "./shared-bytes.ts";
import type { Spare } from "./spare.ts";
import type { Starter } from "./starter.ts";
import { numberOf } from "./tenant-number.ts";
import { type Keeper, type Share, textRoom, type TextRoom } from "./text-room.ts";

/**
 * Source texts a process keeps: this much for each tenant and in all. Each counts so much more than its size: that is for its
 * tenant's name, which is kept as long and takes up to 2,000 bytes, and for its places in the maps, some 1,300.
 */
const TENANT_TEXT_BYTES = 8 * 1024 * 1024;
const TEXT_BYTES = 64 * 1024 * 1024;
const TEXT_OVERHEAD = 4096;

/**
 * What the host functions of one run return goes by the pipe once it has had this much of the file: the places come free
 * only at the end of the run or later, and one program must not take them all.
 */
const ANSWERS_IN_FILE = 64 * 1024 * 1024;

/** For the input of a run, on top of its wall limit. */
export const SEND_MS = 30_000;
/** The worker itself ends a run that ignores its limit, after one second. This is for a worker that does not. */
export const LATE_MS = 10_000;
/**
 * From the end of a program whose thread goes on to that of its process, whatever that says. A worker takes 4 seconds at
 * most to say that it is leaving, and has `LATE_MS` then.
 */
const STAYS_MS = 15_000;

/**
 * How long a thread may go on for a program that has stopped: to make compiled forms, and to give back what the program held. The
 * worker makes forms only from a small heap, so that takes far less than a second for usual programs, and the most that a program can
 * hold was gone after about half a second. V8 cannot be stopped in either, and nobody is at fault if the machine is slow: so this is
 * long. Without an end a worker that a program has taken over could keep the places of all tenants for ever.
 */
const AFTER_MS = 60_000;

/**
 * How many tenants a process is sent runs of in its life. It keeps the number of each, up to some 60 bytes, to know whom the
 * worker may name. If it forgot some, an honest worker could name one of these. More than there can be texts in its store
 * (`TEXT_BYTES / TEXT_OVERHEAD`), so that a process does not go before that is of full use.
 */
const MOST_TENANTS = 50_000;

/**
 * What a process knows of a tenant, for as long as it has a text or a run there. So the store and the places bound how
 * many there are. Texts are not shared between tenants: from the time of a first run one could tell whether another tenant
 * runs the same program.
 */
export interface Tenant {
  readonly name: string;
  /** What `numberOf` gives. */
  readonly own: number;
  /** The same, unless another one has that here. */
  readonly number: number;
  /** Whether a run of it was sent. */
  isSent: boolean;
  readonly texts: Map<TextKey, Text>;
  /** Those that no run on its way names, by their turns, the longest unused first. */
  readonly kept: Map<number, Text>;
  /** Those of all processes that no run on its way names. */
  readonly share: Share;
  textBytes: number;
  /** Those that have a place here. */
  runs: number;
  /** Those of the last run, by their place in it: the next one often has the same. */
  recent: Text[];
}

/** A run that has ended and whose thread goes on. */
interface Staying {
  readonly tenant: string;
  /** The program has not stopped. Else its thread only makes the forms for the next runs, or gives back what the program held. */
  readonly goesOn: boolean;
  /** It came to its result, and its thread makes the forms for the next runs. */
  readonly makesForms: boolean;
  /** Its thread gives back what the program held. That can come after the forms. */
  readonly clearsUp: boolean;
  /** When its end came. */
  readonly since: number;
  /** What the run had of the file, if the thread may still read there. It does so only if the program goes on. */
  readonly places: FilePlace[];
}

export interface Text {
  readonly tenant: Tenant;
  readonly key: TextKey;
  readonly id: number;
  readonly source: string;
  readonly size: number;
  readonly message: Outgoing;
  readonly keeper: Keeper;
  /** Its key where texts are kept while no run on its way names it. `TextRoom.keep` gives it a new one each time, and says why. */
  turn: number;
  /** Runs that name it, whose `start` has not gone out. */
  unsent: number;
}

/** The name of a text among those of its tenant: itself if it is short, a number made of it if not. So none is taken for another. */
type TextKey = string | bigint;

/** Numbers from 1 to `most` that name one thing at a time. Then they start anew, without those in use. */
export class ObjectIds {
  readonly #most: number;
  readonly #used = new Set<number>();
  #last = 0;

  /** Another `most` than what the protocol has room for is for tests. */
  constructor(most = 0xffff_ffff) {
    this.#most = most;
  }

  take(): number {
    do this.#last = (this.#last % this.#most) + 1;
    while (this.#used.has(this.#last));
    this.#used.add(this.#last);
    return this.#last;
  }

  free(id: number): void {
    this.#used.delete(id);
  }

  /** For the tests. */
  isUsed(id: number): boolean {
    return this.#used.has(id);
  }
}

/** Who has the process, and decides what runs in it. */
export interface Owner extends HeldOwner {
  /**
   * Does something that writes to a worker. Node calls hooks of the service at a write, and what these ask for has to
   * wait until all counts agree again.
   */
  step(change: () => void): void;
  /**
   * The run has left the process: it is settled, or `handBack` was called before. If its program did not stop, its
   * thread `stays`, until `back`.
   */
  freed(process: WorkerProcess, run: Run, stays: boolean): void;
  /** The thread of a run of this tenant that stayed is back, or gone with its process. */
  back(tenant: string): void;
  /** Nothing of the run has begun. It is for another process. `wasUp` is false if this was a spare one that never was up. */
  handBack(run: Run, wasUp: boolean): void;
  /** The process takes no more runs, since now or before, or `wornBy` is set. Those in it may still end. */
  leaving(process: WorkerProcess): void;
  /** A program of this tenant did not stop, and in a process of all that is lost to it. In a step, and before its run has left. */
  hasLost(tenant: string): void;
  /**
   * These tenants, as `numberOf` has them, are to be kept from the others for a while. Either a program of theirs did not stop.
   * Or the process holds too much memory, and all its runs have to stop: then it is whoever has ever had a run in it, for whoever
   * filled it may be gone. Once for each tenant.
   */
  separate(tenants: Iterable<number>): void;
  /**
   * A run of this tenant is over, and no other was ever in its process. `isWell`: that did not come near the bound on its memory,
   * and the program is not lost.
   */
  ranAlone(tenant: string, isWell: boolean): void;
  /** Its `busyUntil` or its `isEnding` is another one now. */
  moved(): void;
  /** The process has ended, and every run in it is settled. */
  gone(process: WorkerProcess): void;
}

/** How many there were, in all pools. */
let made = 0;

/** One worker process: hands it runs, calls host functions for it, and ends it when it breaks a rule. */
export class WorkerProcess implements ChildOwner, Holder, Place {
  /** For its owner: whom it runs programs for. */
  readonly domain: string;
  /** Whether its owner ended it because nothing was in it. */
  wasUnused = false;
  /** Nothing runs in it since then. */
  idleSince = performance.now();
  /** For its owner: the one that takes its place when it is gone, and the one whose place it takes. */
  successor: WorkerProcess | undefined;
  predecessor: WorkerProcess | undefined;

  /** Whether its first runs, those that came before it was idle for the first time, still go on. */
  isNew = true;
  /** See `givenNow`. */
  isJustGiven = false;
  /** For its owner: whether it is known what its first run began with. */
  isNoted = false;
  /** When its tenant had it and it was up. */
  since = performance.now();
  /** If it is worn out: the tenant whose programs have left the most in V8, or have most of what is open for functions of WebAssembly, as `numberOf` has it. Not set if the process names nobody. */
  wornBy: number | undefined;
  readonly isForOne: boolean;
  readonly number = ++made;

  readonly #owner: Owner;
  readonly #child: Child;
  /** Whether it was the spare one, which was started for nobody. */
  readonly #wasSpare: boolean;
  /** Runs that have a place here: also ended ones whose answers are still being written. */
  readonly #runs = new Map<number, Run>();
  /** Programs that have ended and whose threads go on, by the ids of their runs. */
  readonly #staying = new Map<number, Staying>();
  /** Of all tenants, by their turns, the longest unused first. Those that a run on its way names are not in it, and do not count. */
  readonly #texts = new Map<number, Text>();
  #textBytes = 0;
  /** States and shared bytes it has, or is being sent. */
  readonly #held = new Map<Held, Outgoing>();
  /** The run that is being answered, and the shared bytes found in the answer so far. They are the run's once it can cross. */
  #answering: Run | undefined;
  #named: Set<Shared> | undefined;
  readonly #tenants = new Map<string, Tenant>();
  /** Their numbers here. */
  readonly #numbers = new Set<number>();
  /**
   * By the numbers here of all tenants of which a run was ever sent, what `numberOf` gives for them. The worker may still name
   * one that is gone, so its number is given to no other.
   */
  readonly #everSent = new Map<number, number>();
  readonly #mostTenants: number;
  readonly #room: TextRoom;
  #heapMiB = 0;
  /** It is for one run, and has said that it is worn out, and not by what was left in V8: that program has made it hold too much, or nearly. */
  #wasNearBound = false;
  /** It has said so of all its runs. */
  #allHaveToGo = false;
  /** Tenants of programs that did not stop here, as `numberOf` has them. */
  readonly #haveLost = new Set<number>();
  /** Runs it was ever given. */
  #given = 0;
  /** Also those that were taken back before they were sent. */
  #taken = 0;
  /** How many these were when one last found no room. */
  #takenWhenFull = 0;
  /** The last of these that came while others were here. */
  #lastBeside = 0;
  #isLeaving: boolean;
  /** Since when it has only seconds left for the runs it has. Those of a worn-out process have all their time. */
  #leavingSince = Infinity;
  #awake = true;

  /**
   * It takes runs at once, and the system starts it with `launch`, unless it is the spare one: that runs already. If it is
   * for one run alone, it takes the first and is leaving from the beginning. Another `mostTenants` or `room` is for tests.
   */
  constructor(starter: Starter, shared: boolean, domain: string, owner: Owner, spare?: Spare, isForOne = false, mostTenants = MOST_TENANTS, room = textRoom) {
    this.domain = domain;
    this.#mostTenants = mostTenants;
    this.#room = room;
    this.#owner = owner;
    this.isForOne = this.#isLeaving = isForOne;
    this.#wasSpare = spare !== undefined;
    const given = spare?.giveTo(this);
    this.#child = given?.child ?? new Child(starter, shared ? "all" : "one", this);
    if (given?.has !== undefined) this.#held.set(...given.has);
  }

  launch(): void {
    this.#child.launch();
  }

  /** It was up when its tenant got it. What the service asks for in this turn of the event loop begins with the first run. */
  givenNow(): void {
    this.isJustGiven = true;
    setImmediate(() => (this.isJustGiven = false));
  }

  /** For the tests: test/holds.ts has what must be true of it after every step. */
  get state() {
    return {
      child: this.#child,
      file: this.#child.file,
      runs: this.#runs,
      staying: this.#staying,
      tenants: this.#tenants,
      numbers: this.#numbers,
      everSent: this.#everSent,
      mostTenants: this.#mostTenants,
      texts: this.#texts,
      textBytes: this.#textBytes,
      room: this.#room,
      held: this.#held,
      wasEnded: this.#child.isEnding,
      leavingSince: this.#leavingSince,
      session: this.#child.session.state,
      outbox: this.#child.outbox.waiting,
      fullSince: this.#child.outbox.fullSince,
    };
  }

  get idle(): boolean {
    return this.#runs.size === 0;
  }

  get makesForms(): boolean {
    for (const { makesForms } of this.#staying.values()) if (makesForms) return true;
    return false;
  }

  get runs(): Iterable<Run> {
    return this.#runs.values();
  }

  get heapMiB(): number {
    return this.#heapMiB;
  }

  get isFull(): boolean {
    if (this.#takenWhenFull === 0) return false;
    // In the order in which they came. In the worker one can begin before another that came first, so all that were there count.
    const [oldest] = this.#runs.values();
    return oldest !== undefined && oldest.nth <= this.#takenWhenFull;
  }

  get taken(): number {
    return this.#taken;
  }

  get isReady(): boolean {
    return this.#child.isReady;
  }

  /**
   * Whether it is a spare one that has not said that it is up. If it ends like that, it was sent nothing, and its runs are
   * for another process: without a spare one they would have had one of their own, and any error is from there. What it says
   * later changes nothing: a program that owns it could have itself started again.
   */
  get isSpareStart(): boolean {
    return this.#wasSpare && !this.#child.isReady;
  }

  /**
   * Whether it is such a one and was told to end. The system may take long over that, or never do it, so nobody waits for its
   * place: it is there beside the others until it is gone, as it was before a tenant had it, and there is no spare one meanwhile.
   */
  get isBeside(): boolean {
    return this.isSpareStart && this.isEnding;
  }

  get busyUntil(): number {
    return busyUntil(this);
  }

  /**
   * The most bytes its runs may take beyond their limits by writing to shared bytes. Nothing bounds it yet: a budget
   * for the whole process has to count it (https://github.com/rifty-labs/isotape/issues/3).
   */
  get mostCopied(): number {
    let bytes = 0;
    for (const { sharedBytes } of this.#runs.values()) {
      if (sharedBytes !== undefined) for (const shared of sharedBytes) bytes += shared.mostCopied;
    }
    return bytes;
  }

  get isLaunched(): boolean {
    return this.#child.isLaunched;
  }

  /** Whether it will take no more runs, ever. */
  get isLeaving(): boolean {
    return this.#isLeaving;
  }

  /** Whether it is about to be gone. One that is leaving may first go on with the runs it has. */
  get isEnding(): boolean {
    return this.#child.isEnding || (this.isLeaving && this.idle);
  }

  start(run: Run): void {
    this.#room.start(() => this.#start(run));
  }

  #start(run: Run): void {
    const { code, modules, environment, hostNames, input, limits } = run.request;
    const tenant = this.#tenant(run.request.tenant);
    const sources = [code, ...modules.map(([, source]) => source)];
    const texts = sources.map((source, place) => this.#text(tenant, source, place));
    // Not one text under very many names: this list must not take much more than what its texts are counted with.
    tenant.recent = texts.length <= tenant.textBytes / 64 ? texts : [];
    // What has to be there before the program can start.
    const after = texts.map((text) => text.message);
    if (environment !== undefined) after.push(this.#bring(environment));
    if (run.sharedBytes !== undefined) for (const shared of run.sharedBytes) after.push(this.#bring(shared));
    let hasAll = true;
    for (let i = texts.length; i < after.length; i++) hasAll &&= after[i]!.sent;
    let started: ReturnType<Session["start"]>;
    try {
      const places = input.long.length === 0 ? undefined : this.#child.openFile()?.put(input.long);
      const message = places === undefined ? input.whole() : input.named(places.map(({ at }) => at));
      if (places !== undefined) run.places = places;
      started = this.#child.session.start({
        tenant: tenant.number,
        code: texts[0]!.id,
        modules: modules.map(([name], i) => [name, texts[i + 1]!.id] as const),
        environment: environment?.id,
        keepReady: run.keepReady,
        host: hostNames,
        input: message.subarray(HEADER_BYTES),
        limits,
      });
    } catch (error) {
      this.#freePlaces(run);
      // It has no place here, so nothing would bound the texts of many such runs once the pipe has a part of them.
      for (const text of new Set(texts)) if (text.unsent === 0 && !text.message.sent) this.#dropText(text);
      throw error;
    }
    const { run: id, frames } = started;
    run.id = id;
    run.handed++;
    run.deadline = Infinity;
    this.#given++;
    run.nth = ++this.#taken;
    if (this.#runs.size > 0) this.#lastBeside = run.nth;
    this.#runs.set(id, run);
    tenant.runs++;
    this.#heapMiB += heapOf(run);
    const now = performance.now();
    run.startedAt = now;
    for (const text of texts) {
      if (text.unsent++ === 0) this.#take(text);
    }
    run.texts = texts;
    run.start = this.#child.outbox.send(frames, after, () => {
      this.#child.session.sent(id);
      this.#releaseTexts(run);
      // What had to go first can be large, and was a part of the wait.
      if (!hasAll) run.startedAt = performance.now();
      this.#setDeadlines();
      // Before anybody looks at this process again.
      if (!tenant.isSent) this.#firstSent(tenant);
      if (!hasAll) this.#owner.moved();
    });
    this.#setDeadlines();
    if (!this.#awake) this.#child.keepsService(true);
    this.#awake = true;
  }

  /** The service may end while this process waits for work. Not before all threads are back: a run may wait for that. */
  sleep(): void {
    if (!this.#awake || this.isLeaving || this.#staying.size > 0) return;
    this.#child.keepsService(false);
    this.#awake = false;
  }

  cancel(run: Run): void {
    if (run.cancelled) return;
    run.cancelled = run.unwanted = true;
    run.heldAnswers = [];
    run.stoppedAt = performance.now();
    // A worker that does not take what it is sent has to be ended in time, and a run it still owes an end is what
    // does that. So then this one stays, with its place: or without a limit, runs would come, go and leave texts.
    if (this.#withdraws(run)) {
      run.endUnstarted();
      this.#free(run);
      return;
    }
    const frames = this.#child.session.cancel(run.id);
    if (frames === undefined) return;
    // Not after an answer: a large one must not delay it.
    this.#child.outbox.send(frames, [run.start]);
    this.#moved();
  }

  /** Whether the start of a run is still here and can stay here. Then the worker never hears of it. */
  #withdraws(run: Run): boolean {
    const { outbox, session } = this.#child;
    if (outbox.isBusy || !outbox.withdraw(run.start!)) return false;
    this.#given--;
    session.forget(run.id);
    this.#releaseTexts(run);
    return true;
  }

  /** It is to be forgotten here. No message that names it is on its way. */
  release(held: Held): void {
    const message = this.#held.get(held);
    if (message === undefined) return;
    this.#held.delete(held);
    this.#forgetObject(held.id, message);
  }

  /** Hands the runs of this tenant back that were not sent yet. False if others of its runs have their place here. */
  handsBackAllOf(tenant: string): boolean {
    for (const run of this.#runs.values()) {
      if (run.request.tenant === tenant && !run.settled && !run.cancelled && this.#withdraws(run)) this.#free(run);
    }
    return (this.#tenants.get(tenant)?.runs ?? 0) === 0;
  }

  /** Takes no more runs. Those it has go on with all their time. */
  takesNoMore(): void {
    if (!this.#isLeaving) this.#leaves(Infinity);
  }

  /** Ends the process now. Runs in it are lost, for the reason given. */
  end(why?: string): void {
    this.wasUnused ||= this.idle && !this.#child.isEnding;
    this.#child.end(why);
  }

  /** Ends the process if it is late with something. Called from time to time. */
  check(now: number): void {
    this.#child.check(now, this.#lateness(now));
  }

  #lateness(now: number): string | undefined {
    if (now - this.#leavingSince > LATE_MS) {
      return "It had lost a program, and its other runs did not end in time.";
    }
    // Also for a run that has ended and whose answers it does not take: that one still has its place.
    for (const run of this.#runs.values()) if (now > run.deadline) return "A program in it did not stop.";
    // If it is leaving, those beside such a program have their 10 seconds from then.
    const most = this.#leavingSince === Infinity ? LATE_MS : STAYS_MS;
    for (const { since, goesOn, makesForms, clearsUp } of this.#staying.values()) {
      if (now - since <= (goesOn ? most : AFTER_MS)) continue;
      if (goesOn) return "A program in it did not stop.";
      if (!clearsUp) return "It did not finish the compiled form of a program.";
      // Nobody knows which of the two it was at.
      if (makesForms) return "It did not finish the compiled form of a program, or did not give back its memory.";
      return "It did not give back the memory of a program.";
    }
    return undefined;
  }

  /** After each change of `startedAt` or `stoppedAt` in a run that stays: the process is idle at another time. */
  #moved(): void {
    this.#setDeadlines();
    this.#owner.moved();
  }

  /**
   * Again after each step of a run. A worker that reads slowly must not put it off.
   *
   * The worker does not say when a run begins. It never waits there for a program that goes on, but for what ended ones
   * leave: docs/protocol.md, "Heap". If the thread of one is still busy, that can take up to 4 seconds (`LOST_AFTER` less
   * `STOP_GRACE` in the worker). `LATE_MS` has room for that, for the second a stop takes, and for the 5 seconds in which a
   * program may stand still for an isolate made ahead, before it is stopped and after that together (`MOST_STILL` there). Not
   * for more: all three together are rare.
   */
  #setDeadlines(): void {
    if (!this.#child.isReady || this.#child.isEnding) return;
    const now = performance.now();
    for (const run of this.#runs.values()) {
      const { cancelled, settled, start, request } = run;
      const time = cancelled || settled ? 0 : request.limits.wallMs + (start?.sent === true ? 0 : SEND_MS);
      run.deadline = Math.min(run.deadline, now + time + LATE_MS);
    }
  }

  #tenant(name: string): Tenant {
    let tenant = this.#tenants.get(name);
    if (tenant === undefined) {
      const own = numberOf(name);
      let number = own;
      while (this.#numbers.has(number) || (this.#everSent.get(number) ?? own) !== own) number = (number + 1) >>> 0 || 1;
      this.#numbers.add(number);
      const share = this.#room.join(name);
      tenant = { name, own, number, isSent: false, texts: new Map(), kept: new Map(), share, textBytes: 0, runs: 0, recent: [] };
      this.#tenants.set(name, tenant);
    }
    return tenant;
  }

  /** The pipe has just been given the first run of this tenant since it was forgotten here, if it ever was here. */
  #firstSent(tenant: Tenant): void {
    tenant.isSent = true;
    this.#everSent.set(tenant.number, tenant.own);
    // Nobody is to blame, and its runs have all their time, also those on their way.
    if (this.#everSent.size >= this.#mostTenants && !this.isLeaving) this.#leaves(Infinity);
  }

  /** What `numberOf` gives for the tenant that the worker calls so. It may only name those that it was sent, or 0: nobody. */
  #numberOf(number: number): number | undefined {
    if (number === 0) return undefined;
    const own = this.#everSent.get(number);
    if (own === undefined) throw new ProtocolError("unknown-tenant");
    return own;
  }

  #text(tenant: Tenant, source: string, place: number): Text {
    const recent = tenant.recent[place];
    const key = recent?.source === source ? recent.key : keyOf(source);
    let text = tenant.texts.get(key);
    if (text === undefined) {
      const id = this.#owner.ids.take();
      const frames = this.#child.session.loadText(id, source);
      let sent = 0;
      for (const frame of frames) for (const piece of frame) sent += piece.length;
      const size = sent + TEXT_OVERHEAD;
      const message = this.#child.outbox.send(frames, []);
      let own = copyOf(source);
      // Cut out of a string with wider characters it still takes two bytes for each. It was sent with one, and `size` has that.
      if (sent < 2 * own.length && !v8.isStringOneByteRepresentation(own)) own = Buffer.from(own, "latin1").toString("latin1");
      text = { tenant, key: typeof key === "string" ? own : key, id, source: own, size, message, keeper: this, turn: 0, unsent: 0 };
      tenant.textBytes += size;
      tenant.texts.set(text.key, text);
      this.#keep(text);
    }
    return text;
  }

  /** No run on its way names it. */
  #keep(text: Text): void {
    // First: it gives the text its turn.
    this.#room.keep(text.tenant.share, text);
    text.tenant.kept.set(text.turn, text);
    this.#texts.set(text.turn, text);
    this.#textBytes += text.size;
  }

  /** A run names it now, or it is to be forgotten. */
  #take(text: Text): void {
    this.#room.take(text.tenant.share, text);
    text.tenant.kept.delete(text.turn);
    this.#texts.delete(text.turn);
    this.#textBytes -= text.size;
  }

  /** Its `start` needs them no more. */
  #releaseTexts(run: Run): void {
    const tenant = run.texts[0]?.tenant;
    for (const text of run.texts) if (--text.unsent === 0) this.#keep(text);
    run.texts = [];
    if (tenant !== undefined) this.#dropTexts(tenant);
  }

  /** `tenant` may have more than its part now. It goes first: so it takes no more than its part of the others' room. */
  #dropTexts(tenant: Tenant): void {
    if (tenant.textBytes > TENANT_TEXT_BYTES) {
      // Not all it has: a run on its way may name tens of thousands, and these would be passed over again at each other run.
      // Runs that have begun keep what they need.
      for (const text of tenant.kept.values()) {
        this.#dropText(text);
        if (tenant.textBytes <= TENANT_TEXT_BYTES) break;
      }
    }
    if (this.#textBytes > TEXT_BYTES) {
      for (const text of this.#texts.values()) {
        this.#dropText(text);
        if (this.#textBytes <= TEXT_BYTES) break;
      }
    }
    this.#room.makeRoom();
  }

  /** The service has no more room for it. */
  drop(text: Text): void {
    this.#dropText(text);
  }

  #dropText(text: Text): void {
    const { tenant, key, size, id, message } = text;
    tenant.texts.delete(key);
    tenant.textBytes -= size;
    tenant.recent = [];
    this.#take(text);
    this.#forgetUnused(tenant);
    this.#forgetObject(id, message);
    this.#owner.ids.free(id);
  }

  #forgetUnused(tenant: Tenant): void {
    if (tenant.texts.size > 0 || tenant.runs > 0) return;
    this.#room.leave(tenant.share);
    this.#tenants.delete(tenant.name);
    this.#numbers.delete(tenant.number);
  }

  /** The message that brings it here, whether it has gone out or not. */
  #bring(held: Held): Outgoing {
    let message = this.#held.get(held);
    if (message === undefined) {
      message = this.#child.outbox.send(held.bring(this.#child.session), []);
      this.#held.set(held, message);
      held.holders.add(this);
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
    this.since = now;
    for (const run of this.#runs.values()) run.startedAt = now;
    this.#moved();
  }

  message(message: WorkMessage): void {
    if (message.type === "leaving" || message.type === "worn-out") {
      if (message.type === "worn-out") {
        const by = this.#numberOf(message.tenant);
        // One for a run alone had nobody else in it. Any other counts, also if it takes no more runs already.
        if (!this.isForOne) this.wornBy ??= by;
        else if (by === undefined) this.#wasNearBound = true;
      }
      this.#leaves(message.type === "worn-out" ? Infinity : performance.now());
      if (this.idle) this.end();
      return;
    }
    if (message.type === "back") return this.#back(message.run);
    // The session has heard nothing of a run that is not here.
    const run = this.#runs.get(message.run)!;
    if (message.type === "call") {
      run.called(message);
      // A call is open until its answer is with the pipe: so answers nobody reads cannot pile up.
      if (run.openCalls > run.request.limits.hostCalls) throw new ProtocolError("too-many-calls");
      // It crossed the cancel on its way. It stays open, so there are no more than `hostCalls` of these.
      if (run.cancelled) return;
      // Later, because it runs code of the service, which may call `run` or `close`.
      if (run.unstarted.push(message) === 1) queueMicrotask(() => this.#startCalls(run));
      return;
    }
    if (message.type === "taken") return this.#tookAnswers(run, message.bytes);
    if (run.unstarted.length === 0) return this.#ended(run, message);
    // The end came in one piece with calls, and these go first. What their functions ask of the pool waits for the end.
    this.#owner.step(() => {
      this.#startCalls(run);
      this.#ended(run, message);
    });
  }

  /**
   * Calls the host functions for what has come and was not started yet, in its order. Also if the process is ending: the
   * end of the run may have come from it all the same.
   */
  #startCalls(run: Run): void {
    for (const call of run.unstarted) {
      if (run.settled) break;
      // One before it may have done that.
      if (run.unwanted) run.tooLate(call);
      else answerLater(run.link, call.call, call.fn, run.invoke(call));
    }
    run.unstarted.length = 0;
  }

  #ended(run: Run, message: Extract<WorkMessage, { readonly type: "ended" }>): void {
    const { type } = message.outcome;
    if (type === "no-room" || type === "not-begun") return this.#sentAway(run, type === "no-room");
    const { stays: goesOn, makesForms, clearsUp } = message;
    // Both before its end reaches the service, which may start the next run of any of them then.
    if (message.outcome.type === "limit" && message.outcome.limit === "process-memory-of-all" && !this.#allHaveToGo) {
      this.#allHaveToGo = true;
      const tenants = new Set(this.#everSent.values());
      for (const tenant of this.#haveLost) tenants.delete(tenant);
      this.#owner.separate(tenants);
    }
    // In a process of all, a program that has not stopped by its end is lost, and this process with it: docs/protocol.md, "Leaving".
    if (goesOn && !this.#allHaveToGo) {
      const { own } = this.#tenants.get(run.request.tenant)!;
      if (!this.#haveLost.has(own)) this.#owner.separate([own]);
      this.#haveLost.add(own);
    }
    run.end(message, this.#given === 1);
    // One that was stopped for working memory or machine code was chosen for what it had itself, so nobody has to be kept from it.
    const isWell = !goesOn && !this.#wasNearBound && !(type === "limit" && message.outcome.limit === "process-memory-of-all");
    // In a process of all it is known who did it if nobody else was ever there. And one that was cancelled, or never began, has
    // proved nothing.
    if (isWell ? this.isForOne && ["ok", "error", "limit"].includes(type) : this.isForOne || this.#everSent.size === 1) {
      this.#owner.ranAlone(run.request.tenant, isWell);
    }
    if (goesOn || makesForms || clearsUp) {
      this.#staying.set(run.id, { tenant: run.request.tenant, goesOn, makesForms, clearsUp, since: performance.now(), places: [] });
    }
    if (!goesOn) return this.#afterEnd(run);
    this.#owner.step(() => {
      this.#owner.hasLost(run.request.tenant);
      this.#afterEnd(run);
    });
  }

  #afterEnd(run: Run): void {
    if (run.unsent === 0) this.#free(run);
    else this.#moved();
  }

  /** Nothing of it has begun. */
  #sentAway(run: Run, hadNoRoom: boolean): void {
    // Only programs of others can have its room. From an empty process it would go on to the next one for nothing.
    if (hadNoRoom && this.#lastBeside < run.nth) throw new ProtocolError("out-of-order");
    if (hadNoRoom) {
      run.foundNoRoom = true;
      run.noRoomIn = this.number;
    }
    if (run.cancelled) run.endUnstarted();
    this.#free(run, hadNoRoom);
  }

  /** The thread of this run has ended after all, or will with the process. */
  #back(id: number): void {
    const { tenant, places } = this.#staying.get(id)!;
    this.#staying.delete(id);
    if (places.length > 0) this.#child.file!.free(places);
    // Else the run still has its place, and gives up all with that.
    if (!this.#runs.has(id)) this.#owner.back(tenant);
    if (this.idle) this.sleep();
  }

  answer(run: Run, call: number, fn: number, answer: Answer): void {
    // The worker gives a cancelled program no more answers. The call stays open until the run ends.
    if (run.cancelled) return;
    this.#answering = run;
    const frames = this.#encode(run, call, fn, answer);
    this.#answering = undefined;
    // Making the answer has cancelled the run.
    if (frames === undefined) return this.#dropNamed(run);
    run.answered(call);
    if (this.#child.isEnding) return this.#dropNamed(run);
    const named = this.#named;
    this.#named = undefined;
    if (named === undefined) this.#sendAnswer(run, frames, []);
    else this.#bringAnswer(run, frames, named);
  }

  /** The program was given answers of so many bytes, so the next ones may go. */
  #tookAnswers(run: Run, bytes: number): void {
    if (bytes > run.takeable) throw new ProtocolError("out-of-order");
    run.takeable -= bytes;
    run.untaken -= bytes;
    while (run.heldAnswers.length > 0 && run.untaken < ANSWER_WINDOW) {
      const { frames, after } = run.heldAnswers.shift()!;
      this.#handOver(run, frames, after);
    }
  }

  /** Apart from `answer`, which would make room for this closure at each call, also without shared bytes. */
  #bringAnswer(run: Run, frames: Frame[], named: Set<Shared>): void {
    this.#owner.step(() => {
      const held = (run.sharedBytes ??= new Set());
      for (const shared of named) held.add(shared);
      this.#sendAnswer(run, frames, Array.from(named, (shared) => this.#bring(shared)));
    });
  }

  /**
   * Now, or once the program has taken enough of what was sent before. In the worker no limit would count it, and in a
   * shared process all tenants would pay for it.
   */
  #sendAnswer(run: Run, frames: Frame[], after: readonly Outgoing[]): void {
    if (run.untaken < ANSWER_WINDOW) return this.#handOver(run, frames, after);
    run.heldAnswers.push({ frames: apart(frames), after });
  }

  #handOver(run: Run, frames: Frame[], after: readonly Outgoing[]): void {
    const bytes = bodyLength(frames);
    run.untaken += bytes;
    run.unsent++;
    run.lastAnswer = this.#child.outbox.send(frames, [run.lastAnswer, ...after], () => {
      run.unsent--;
      run.takeable += bytes;
      if (run.settled && run.unsent === 0) this.#free(run);
    });
  }

  /** For the answer to `#answering`. */
  sharedBytesId(value: object): number | undefined {
    const shared = sharedOf(value);
    if (shared === undefined) return undefined;
    shared.check(this.#owner);
    const named = (this.#named ??= new Set());
    // At once: reading the rest of the answer may run code of the service that releases it.
    if (!named.has(shared) && !this.#answering!.sharedBytes?.has(shared)) shared.use();
    named.add(shared);
    return shared.id;
  }

  /** The answer goes nowhere. What the run had before stays. */
  #dropNamed(run: Run): void {
    const named = this.#named;
    if (named === undefined) return;
    this.#named = undefined;
    for (const shared of named) if (!run.sharedBytes?.has(shared)) shared.unuse();
  }

  #encode(run: Run, call: number, fn: number, answer: Answer): ReturnType<Session["answer"]> {
    try {
      return this.#child.session.answer(run.id, call, answer, this.#putAnswer);
    } catch (error) {
      this.#dropNamed(run);
      run.answerCannotCross(fn, error);
      return this.#child.session.answer(run.id, call, { type: "failed" });
    }
  }

  /** For the answer to `#answering`. */
  readonly #putAnswer = (long: readonly Long[]): number[] | undefined => {
    const run = this.#answering!;
    const all = long.reduce((sum, { length }) => sum + length, run.answersInFile);
    const places = all > ANSWERS_IN_FILE ? undefined : this.#child.openFile()?.put(long);
    if (places === undefined) return undefined;
    run.answersInFile = all;
    run.places.push(...places);
    return places.map(({ at }) => at);
  };

  /**
   * The run is over, or its worker was never sent it, or is gone. If its thread is `staying`, that may still read there: then
   * the places are kept until `#back`, which also comes when the process is gone.
   */
  #freePlaces(run: Run, staying?: Staying): void {
    if (run.places.length === 0) return;
    const file = this.#child.file!;
    // Another process may get the run, and has another file.
    if (!run.settled) this.#readInput(run, file);
    if (staying === undefined) file.free(run.places);
    else staying.places.push(...run.places);
    run.places = [];
    run.answersInFile = 0;
  }

  /** Rejects the run if that fails, because the service has no memory for it. The other runs must go on. */
  #readInput(run: Run, file: BytesFile): void {
    try {
      run.request.input.long.forEach((long, i) => (long.bytes = file.read(run.places[i]!)));
    } catch (cause) {
      const message =
        "The worker process did not begin the run, and its input could not be read again for the next one. " +
        "Nothing of the program ran, so you can call `run` again. Often this means that the service has no memory left.";
      run.reject(new IsotapeError("ISOTAPE_WORKER_START_FAILED", message, { cause }));
    }
  }

  /**
   * Gives up the run's place. One that is not settled goes back to the queue, or is rejected if its input is lost. `isFull`:
   * whether it found no room beside those that are left.
   */
  #free(run: Run, isFull = false): void {
    const isOver = run.settled;
    const staying = this.#staying.get(run.id);
    this.#freePlaces(run, staying?.goesOn === true ? staying : undefined);
    this.#runs.delete(run.id);
    this.#heapMiB -= heapOf(run);
    if (isFull) this.#takenWhenFull = this.#taken;
    const tenant = this.#tenants.get(run.request.tenant)!;
    tenant.runs--;
    this.#forgetUnused(tenant);
    if (this.idle) {
      this.idleSince = performance.now();
      this.isNew = false;
    }
    if (!isOver) {
      // It may wait for long, and would keep all that waited here with it. Nor does this process keep the run and its input.
      this.#child.outbox.withdraw(run.start!);
      run.start = undefined;
      run.texts = [];
      if (!run.settled) this.#owner.handBack(run, !this.isSpareStart);
    }
    this.#owner.freed(this, run, this.#staying.has(run.id));
    if (this.idle && this.isLeaving) this.end();
  }

  ending(): void {
    if (!this.isSpareStart) return this.#leaves(performance.now());
    // Its runs go now: the system may take long to end it, or never do it. In one step, so that they keep their order.
    this.#owner.step(() => {
      this.#leaves(performance.now());
      for (const run of this.#runs.values()) this.#free(run);
    });
  }

  /** Takes no more runs, and those it has may go on for some seconds after `since`. */
  #leaves(since: number): void {
    this.#leavingSince = Math.min(this.#leavingSince, since);
    // Also if it was leaving already. It could go on with its runs then: if it is ending, its place can go to the next run
    // from now on, and if it is worn out, somebody is to be kept from the others.
    this.#isLeaving = true;
    this.#owner.leaving(this);
  }

  gone(reason: string): void {
    // In one step: whoever gets a place that comes free here is no longer to be kept from others because of this process.
    this.#owner.step(() => this.#gone(reason));
  }

  #gone(reason: string): void {
    for (const run of this.#runs.values()) {
      if (!run.settled) {
        if (this.#child.began) run.lose(this.#given === 1 && !this.#child.endedWithStarter, reason);
        else if (run.cancelled) run.endUnstarted();
        else run.reject(this.#child.refusal(reason));
        // The system may have ended it for all that it took.
        if (this.isForOne && this.#wasNearBound) this.#owner.ranAlone(run.request.tenant, false);
      }
      this.#free(run);
    }
    for (const id of this.#staying.keys()) this.#back(id);
    for (const text of this.#texts.values()) this.#take(text);
    for (const { texts, share } of this.#tenants.values()) {
      for (const { id } of texts.values()) this.#owner.ids.free(id);
      this.#room.leave(share);
    }
    for (const held of this.#held.keys()) held.holders.delete(this);
    this.#owner.gone(this);
  }
}

/**
 * V8 hashes a longer string by its length alone: a tenant with many modules of one length would make each search
 * compare them all, on the event loop of the service. UTF-16, because UTF-8 makes different lone surrogates one.
 */
function keyOf(source: string): TextKey {
  if (source.length <= MAX_KEY_UNITS) return source;
  return BigInt(`0x${crypto.hash("sha256", Buffer.from(source, "utf16le"), "hex")}`);
}

/**
 * A message can be a small part of the buffer it was written into: many share one, and one that grew has up to twice the
 * room it needs. It would keep all of that for as long as it waits, so then it gets a buffer of its own length.
 */
function apart(frames: Frame[]): Frame[] {
  if (frames[0]![0]!.buffer.byteLength <= bodyLength(frames) * 1.125) return frames;
  const pieces = frames.flat();
  const own = Buffer.allocUnsafeSlow(pieces.reduce((sum, { length }) => sum + length, 0));
  let end = 0;
  return frames.map((frame) =>
    frame.map((piece) => {
      own.set(piece, end);
      return own.subarray(end, (end += piece.length));
    }),
  );
}

/** Apart from the rest, so that the functions made here hold nothing but these. */
function answerLater(link: Link, call: number, fn: number, value: Promise<unknown>): void {
  void value.then(
    (value) => link.run?.process!.answer(link.run, call, fn, { type: "value", value }),
    (error) => link.run?.process!.answer(link.run, call, fn, link.run.failed(fn, error)),
  );
}
