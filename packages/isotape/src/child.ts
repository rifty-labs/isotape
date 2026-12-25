import type { Socket } from "node:net";
import { BytesFile } from "./bytes-file.ts";
import { NOTE_SHOWN, Note, Patience, printable, reasonOf, STALL_MS } from "./end.ts";
import { IsotapeError } from "./errors.ts";
import { Outbox } from "./outbox.ts";
import { type FromWorker, MAX_ERROR_TEXT, ProtocolError, Session } from "./protocol/index.ts";
import type { Asked, Asker, PipeName, Starter, Whom } from "./starter.ts";
import { InTurn } from "./turn.ts";

/** How long a worker may take to be ready, from when the system has started it. The starter has its own time for that. */
const START_MS = 30_000;
/**
 * The same for the spare one, whose lead is worth no more than this: a tenant that was given it, or would be, has a
 * process of its own started then. A busy machine takes seconds for a good one too, so this is not shorter.
 */
const SPARE_START_MS = 5_000;
/** How long one that nobody can kill any more has to end by itself. */
const LEFT_MS = 1_000;

/** Who killed it and why is not to be found out. */
const OUT_OF_MEMORY =
  "Often the system does that because no memory is left, and it takes worker processes first. Lower the limits, or for runs " +
  '`maxRuns`, or give the machine or its container more memory: docs/api.md, "When memory runs out".';

/** On macOS nothing but the system's log says whether it was that. */
const maybeForbidden = (pid: number | undefined) =>
  "Maybe macOS ended it because it did something the sandbox forbids. The log of macOS tells: docs/api.md, \"Versions of macOS\". " +
  `If it does not, something else ended it, such as another program, or macOS for want of memory. The process was ${pid}.`;

export type WorkMessage = Exclude<FromWorker, { readonly type: "ready" | "unavailable" }>;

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

/** One worker process, from its start to its end. Does not know what runs in it. */
export class Child implements Asker {
  readonly session = new Session((value) => this.#owner.sharedBytesId(value));
  readonly outbox = new Outbox();

  #owner: ChildOwner;
  readonly #starter: Starter;
  readonly #whom: Whom;
  readonly #noteShown: number;
  /** None before its start, or if there can be none. */
  #worker: Asked | undefined;
  /** This worker's, from its start to its end, and no other's. */
  #file: BytesFile | undefined;
  /** Whether it has the file. Undefined until that is known. */
  #hasFile: boolean | undefined;
  readonly #pipes: Partial<Record<PipeName, Socket>> = {};
  /** Reads its `stdout`. */
  #output: InTurn | undefined;
  /** Of its pipes, those that are open. */
  #open = 0;
  /** How it ended. What it had said may still come. */
  #exit: { readonly code: number | null; readonly signal: NodeJS.Signals | null } | undefined;
  /** On Linux: it was killed, and not by isotape. */
  #isUnasked = false;
  #launched = false;
  #ready = false;
  #keepsService = true;
  /** What `#worker` was told last. */
  #workerKeeps: boolean | undefined;
  readonly #patience = new Patience();
  /** It was told to end, and why, if not because there is nothing to do. */
  #ending = false;
  #why: string | undefined;
  /** What it says is no longer believed. */
  #deaf = false;
  /** What the system lacks for the sandbox, or whatever else keeps a worker from being ready. */
  #unavailable: { readonly by: string; readonly what: string; readonly message: string } | undefined;
  /** Why there is no process, or no longer, that is not its own doing. */
  #failure: string | undefined;
  readonly #note = new Note();
  #gone = false;

  /**
   * It can be given messages at once, and the system starts it with `launch`. `noteShown` is how much of its last line
   * may stand in a reason.
   */
  constructor(starter: Starter, whom: Whom, owner: ChildOwner, noteShown = NOTE_SHOWN) {
    this.#starter = starter;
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
    try {
      this.#file ??= BytesFile.make();
      this.#worker = this.#starter.start(this.#whom, this, this.#file?.descriptor);
      this.#hold();
    } catch (error) {
      // Not from within this call: the owner may be in the middle of something.
      process.nextTick(() => this.failed(error instanceof Error ? error.message : String(error), undefined));
    }
  }

  started(hasFile: boolean): void {
    this.#hasFile = hasFile;
    if (hasFile) return;
    // It is sent places in a file that it does not have.
    if (this.#file?.isUsed) this.end("The file for its long bytes could not be given to it.");
    else this.#closeFile();
  }

  /**
   * To put long bytes into. None on macOS, or if the system does not let the starter have it. Before that is known, the
   * last worker tells: so the first one of a service gets by the pipe what it is sent before it has started.
   */
  openFile(): BytesFile | undefined {
    if (this.#ending || !(this.#hasFile ?? this.#starter.givesFiles)) return undefined;
    return this.#launched ? this.#file : (this.#file ??= BytesFile.make());
  }

  /** The one it has places in, until it is gone. */
  get file(): BytesFile | undefined {
    return this.#file;
  }

  /** Once it is gone, and no run has a place in it. The room is free for others then. */
  #closeFile(): void {
    this.#file?.close();
    this.#file = undefined;
  }

  piped(name: PipeName, pipe: Socket): void {
    this.#pipes[name] = pipe;
    this.#open++;
    pipe.on("close", () => {
      this.#open--;
      // The process has ended, or it takes nothing more. A pipe of `spawn` can only be written to, and says so at the next write.
      if (name === "stdin") this.end();
      this.#finishIfOver();
    });
    pipe.on("error", () => this.end());
    if (name === "stdout") {
      pipe.on("end", () => this.end());
      const output = (this.#output = new InTurn(pipe, this.#read));
      pipe.on("data", (piece) => output.take(piece));
    } else pipe.unref();
    if (name === "stderr") pipe.on("data", this.#readNote);
    this.#hold();
    if (name === "stdin" && !this.#isAhead) this.outbox.open(pipe);
  }

  ended(code: number | null, signal: NodeJS.Signals | null, why?: string, isUnasked = false): void {
    this.#why ??= why;
    this.#isUnasked = isUnasked;
    this.#exit = { code, signal };
    // Nothing that comes late is a reason any more. And whoever waits for the end may have nothing else that keeps the service.
    this.#ending = true;
    this.outbox.close();
    this.#hold();
    this.#owner.ending();
    // Else it closes by itself some time, and until then nothing keeps the service from ending.
    this.#pipes.stdin?.destroy();
    this.#finishIfOver();
  }

  failed(reason: string, unavailable: string | undefined): void {
    if (unavailable !== undefined) this.#unavailable = { by: "process that starts the workers", what: "sandbox", message: unavailable };
    // One that was told to end for a reason of its own keeps that.
    if (this.#why === undefined) this.#failure = reason;
    this.ended(null, "SIGKILL");
    if (this.#gone) return;
    // On Linux the system has killed it. On macOS nobody does: it ends by itself when its pipe closes, unless a program
    // has taken it over. What it had said still counts, and what it says after a moment does not. If the service stood
    // still meanwhile, what had come is read first, also if other workers have their turns in between. That is not
    // waited for without end, because a program that lives on could always say more.
    let latest = Infinity;
    let quiet = 0;
    const close = () => {
      latest = Math.min(latest, performance.now() + LEFT_MS);
      quiet = this.#output?.waits ? 0 : quiet + 1;
      // The first time may come right after a pause, before the pipe has given what it holds.
      if (quiet < 2 && performance.now() < latest) setImmediate(close);
      else Object.values(this.#pipes).forEach((pipe) => pipe.destroy());
    };
    setTimeout(() => setImmediate(close), LEFT_MS).unref();
  }

  /**
   * It is sent nothing before it is up. Whoever is given to it goes to another process if it never is, and a program that
   * has begun would then begin twice: its word that it is up may be lost, with its pipe or with the starter.
   */
  get #isAhead(): boolean {
    return this.#whom === "later";
  }

  get #hasRun(): boolean {
    return this.#pipes.stdin !== undefined;
  }

  #finishIfOver(): void {
    if (this.#open > 0 || this.#exit === undefined) return;
    // Its pipe can close while a piece of it waits for its turn.
    if (this.#output?.waits) setImmediate(() => this.#finishIfOver());
    else this.#finish(this.#exit.code, this.#exit.signal);
  }

  /** The service stays alive for one that something runs in, or whose end somebody waits for. */
  #hold(): void {
    const { stdout, stderr } = this.#pipes;
    const keeps = this.#ending || this.#keepsService;
    if (keeps) stdout?.ref();
    else stdout?.unref();
    if (this.#ending) stderr?.ref();
    // Not again at each run: from its output on, only its end changes this.
    const workerKeeps = this.#ending || (keeps && stdout === undefined);
    if (workerKeeps !== this.#workerKeeps) this.#worker?.keepsService((this.#workerKeeps = workerKeeps));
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
    this.#keepsService = keeps;
    this.#hold();
  }

  /** Ends the process now, for the reason given. */
  end(why?: string): void {
    if (this.#ending) return;
    this.#ending = true;
    this.#why = why;
    this.outbox.close();
    this.#owner.ending();
    if (!this.#launched) return this.#finish(null, null);
    this.#hold();
    this.#worker?.kill();
  }

  /** It ended with the starter, so no program in it is to blame. */
  get endedWithStarter(): boolean {
    return this.#failure !== undefined && this.#hasRun;
  }

  /** Ends the process if it is late with something, or with `work`, a text about that. Called from time to time. */
  check(now: number, work: string | undefined): void {
    if (this.#ending) return;
    const why = this.#lateness(now) ?? work;
    if (this.#patience.isOver(now, why !== undefined)) this.end(why);
  }

  #lateness(now: number): string | undefined {
    const { fullSince = Infinity } = this.outbox;
    // Until then the starter is late, and not this one.
    const { startedAt = Infinity } = this.#worker ?? {};
    const startMs = this.#isAhead ? SPARE_START_MS : START_MS;
    if (!this.#ready && now - startedAt > startMs) return "It was not ready in time.";
    if (now - fullSince > STALL_MS) return "It stopped reading.";
    return undefined;
  }

  readonly #read = (chunk: Buffer, isOver: () => boolean): Buffer | undefined => {
    if (this.#deaf) return undefined;
    try {
      return this.session.receive(chunk, this.#accept, isOver);
    } catch (error) {
      this.#deaf = true;
      this.end(error instanceof ProtocolError ? error.message : `Its message could not be read: ${error}`);
      return undefined;
    }
  };

  readonly #accept = (message: FromWorker): void => {
    switch (message.type) {
      case "ready":
        if (this.#isAhead) {
          // It can be sent nothing any more, or the service had no room for that pipe and the starter ends it: so it
          // counts as one that never was up.
          const { stdin } = this.#pipes;
          if (this.#ending || stdin === undefined) return;
          this.outbox.open(stdin);
        }
        this.#ready = true;
        return this.#owner.ready();
      case "unavailable":
        this.#unavailable = { ...message, by: "worker process" };
        return this.end();
      default:
        return this.#owner.message(message);
    }
  };

  readonly #readNote = (chunk: Buffer): void => {
    if (!this.#note.add(chunk)) this.end("It wrote too much to its error output.");
  };

  #finish(code: number | null, signal: NodeJS.Signals | null): void {
    if (this.#gone) return;
    this.#gone = true;
    this.#ending = true;
    this.outbox.close();
    this.#owner.ending();
    this.#owner.gone(this.#reason(code, signal));
    this.#closeFile();
  }

  #reason(code: number | null, signal: NodeJS.Signals | null): string {
    if (this.#failure !== undefined) return this.#failure;
    const why = this.#why;
    // Not even started.
    if (this.#worker === undefined && why !== undefined) return `isotape ended the worker process. ${why}`;
    let maybe = "";
    if (why === undefined) {
      if (this.#isUnasked) maybe = ` ${OUT_OF_MEMORY}`;
      else if (process.platform === "darwin" && signal === "SIGKILL") maybe = ` ${maybeForbidden(this.#worker?.pid)}`;
    }
    return reasonOf("worker process", code, signal, why) + maybe + this.#note.lastLine(this.#noteShown);
  }

  /** The error for what was given to a process that is gone and never `began`. */
  refusal(reason: string): IsotapeError {
    if (this.#unavailable?.what === "sandbox") {
      return new IsotapeError(
        "ISOTAPE_SANDBOX_UNAVAILABLE",
        // As long as a worker makes it: what to do comes last in it, and is not the same on every system.
        `isotape runs no program without its sandbox. The ${this.#unavailable.by} said: ${printable(this.#unavailable.message, MAX_ERROR_TEXT)}.`,
      );
    }
    const why = this.#unavailable === undefined ? reason : printable(this.#unavailable.message);
    return new IsotapeError("ISOTAPE_WORKER_START_FAILED", `A worker process could not start. ${why}`);
  }
}
