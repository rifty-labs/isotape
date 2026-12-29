/** Starts a service for each thing that is looked at, asks it, and ends it. */
import { type ChildProcess, spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { type AddressInfo } from "node:net";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { isDeepStrictEqual } from "node:util";
import { setTimeout as sleep } from "node:timers/promises";
import { end, files, filtered, memory, Peak, secluded, tree } from "./processes.ts";
import type { Answer, AttackResult, Command, CrowdTimes, Given, GreedyTimes, Held, Times } from "./service.ts";
import { CACHE, HERE, ROOT, serviceEnvironment, type Tools } from "./setup.ts";
import type { Side } from "./sides.ts";
import { type Attack, CROWDS, GREEDY, HEAP_MIB, HELD, HOLDING, largeSpeeds, largeWaiting, type Part, runsBare, SMALL, type Speed, SPEEDS, TABLE_FULL, TIME_IS_UP, WAITING, type Work } from "./work.ts";

/** Figures by name, or why there are none. */
export type Cell = { readonly [figure: string]: number } | { readonly none: string };

/** One group of lines of table 1. */
export interface Measure {
  readonly title: string;
  /** Name and unit of each figure, in the order of the lines. */
  readonly figures: Readonly<Record<string, string>>;
  take(tools: Tools, side: Side, short: boolean): Promise<Cell>;
}

/** A service that has given no answer for so long will not. On a small machine 800 programs of secure-exec take minutes. */
const GIVE_UP_MS = 1_800_000;

/** The end of the service, before it gave an answer. */
class ServiceEnded extends Error {}

class Service {
  readonly #process: ChildProcess;
  readonly #lines: AsyncIterator<string>;
  #notes = "";
  #how: string | undefined;
  /** The harness ended it, because it gave no answer. */
  gaveUp = false;

  constructor(program: string, args: readonly string[]) {
    this.#process = spawn(program, args, { cwd: ROOT, env: serviceEnvironment(), stdio: ["pipe", "pipe", "pipe"] });
    this.#lines = createInterface({ input: this.#process.stdout! })[Symbol.asyncIterator]();
    this.#process.stdin!.on("error", () => {});
    this.#process.stderr!.on("data", (chunk) => (this.#notes = (this.#notes + chunk).slice(-2000)));
    this.#process.on("exit", (code, signal) => (this.#how = signal ?? `exit code ${code}`));
  }

  /**
   * Linux ends it when the harness ends, however that ends: nobody else would stop a hostile program without protection.
   * And it leaves no core file when it ends on purpose.
   */
  static of(tools: Tools, side: Side, ...flags: string[]): Service {
    const node = [tools.node, ...side.flags, ...flags, join(HERE, "service.ts"), side.candidate!];
    const java = side.candidate === "graalvm";
    const service = new Service("prlimit", ["--core=0", "setpriv", "--pdeathsig", "KILL", ...(java ? tools.java! : node)]);
    // The one in Java has no `work.ts`.
    if (java) service.#write({ heapMib: HEAP_MIB, small: SMALL, waiting: WAITING });
    return service;
  }

  get pid(): number {
    return this.#process.pid!;
  }

  #write(message: unknown): void {
    this.#process.stdin!.write(`${JSON.stringify(message)}\n`);
  }

  async line(text: string, giveUpMs?: number): Promise<unknown> {
    this.#process.stdin!.write(`${text}\n`);
    return this.answer(giveUpMs);
  }

  async answer(giveUpMs = GIVE_UP_MS): Promise<unknown> {
    const timer = setTimeout(() => {
      this.gaveUp = true;
      this.end();
    }, giveUpMs);
    const { done, value } = await this.#lines.next().finally(() => clearTimeout(timer));
    if (!done) return JSON.parse(value);
    if (this.#how === undefined) await once(this.#process, "exit");
    const how = this.gaveUp ? `gave no answer for ${giveUpMs / 1000} s, and the harness ended it` : `ended: ${this.#how}`;
    throw new ServiceEnded(how, { cause: this.#notes });
  }

  ask(command: Command, giveUpMs?: number): Promise<Answer> {
    return this.line(JSON.stringify(command), giveUpMs) as Promise<Answer>;
  }

  end(): void {
    // Linux may have given the number of one that has ended to another process.
    if (this.#how === undefined) end(this.pid);
  }
}

async function withService<T>(service: Service, use: (service: Service) => Promise<T>): Promise<T> {
  try {
    return await use(service);
  } finally {
    service.end();
  }
}

/** The value that so large a part of them does not pass. */
export function quantile(values: readonly number[], part: number): number {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.min(sorted.length - 1, Math.ceil(sorted.length * part) - 1)]!;
}
export const median = (values: readonly number[]) => quantile(values, 0.5);
const mean = (values: readonly number[]) => values.reduce((sum, value) => sum + value, 0) / values.length;

const NO_SERVICE = { none: "the baseline has no service" };

const NOTHING_TO_USE = { none: "as in the line without the call: the code runs for each program" };

/** So long there are more samples than `atLeast`. */
const SAMPLES_MS = 5_000;

const warmUpMs = (side: Side, short: boolean) => (short ? 0 : (side.warmUpMs ?? 5_000));

const happensOnce = ({ prepared, input }: Work) =>
  prepared !== undefined || (typeof input === "object" && input !== null && "ready" in input);

export const speedMeasure = (speed: Speed): Measure => ({
  title: speed.title,
  figures: { time: "ms", ...(speed.atLeast !== undefined && { mean: "ms" }), busy: "ms", stop: "ms", ...(speed.atLeast !== undefined && { count: "of 50" }), ...(happensOnce(speed.work) && { once: "ms", cold: "ms" }) },
  async take(tools, side, short) {
    if (speed.work.used !== undefined && !side.keepsUse) return NOTHING_TO_USE;
    const { warmUp, samples, atLeast = samples } = short ? { warmUp: 1, samples: 2 } : speed;
    if (side.candidate === undefined) return bare(tools, speed, warmUp, samples, atLeast);
    const answer = await withService(Service.of(tools, side), (service) =>
      service.ask({
        speed: speed.work,
        newTenant: speed.newTenant,
        pauseMs: speed.pauseMs,
        warmUp,
        warmUpMs: warmUpMs(side, short),
        samples,
        atLeast,
        samplesMs: SAMPLES_MS,
      }),
    );
    const { each, busy, stop, once, cold } = answer as Times;
    return {
      time: median(each),
      ...(speed.atLeast !== undefined && { mean: mean(each) }),
      ...(busy && { busy: median(busy) }),
      ...(stop !== undefined && { stop }),
      ...(speed.atLeast !== undefined && { count: each.length }),
      ...(once !== undefined && { once }),
      ...(cold !== undefined && { cold }),
    };
  },
});

/** Asks the baseline of `bench/`; `bench/src/engine/mod.rs` says how. The input is a part of the program's text. */
async function bare(tools: Tools, { work, newTenant, bareIsReady, pauseMs, atLeast: some }: Speed, warmUp: number, samples: number, atLeast = samples): Promise<Cell> {
  if (!runsBare(work)) return NO_SERVICE;
  // Its text stays the same. It is compiled anew for each run, as a new one is.
  const program = work.changes ? work.program.replace("TURN", "1") : work.program;
  const scenario = JSON.stringify({
    id: work.id,
    title: work.id,
    measure: newTenant ? "new_process" : bareIsReady ? "run_after_pause" : "run",
    snapshot: work.prepared === undefined ? null : work.prepared + (work.used ?? ""),
    has_clock: false,
    shared_bytes: null,
    calls_host: false,
    // As with the candidates: a text seen before is compiled already.
    is_known: !newTenant && !work.changes,
    heap_bytes: HEAP_MIB * 1024 * 1024,
    program: {
      source: `export default JSON.stringify((${program})(${JSON.stringify(work.input)}))`,
      result: work.changes ? [1, work.expected] : work.expected,
      shared: 0,
    },
  });
  const start = () => new Service(tools.bench, ["engine", "bare-result"]);
  const send = (service: Service, count: number) => service.line(`${scenario}\n${count}`) as Promise<number[]>;
  if (!newTenant) {
    const each = await withService(start(), async (service) => {
      await send(service, warmUp);
      const each: number[] = [];
      await sleep(pauseMs);
      const begun = performance.now();
      for (let i = 0; i < samples && (i < atLeast || performance.now() - begun < SAMPLES_MS); i++) {
        each.push(...((await service.line("1")) as number[]));
        await sleep(pauseMs);
      }
      return each;
    });
    return { time: median(each) / 1e6, ...(some !== undefined && { mean: mean(each) / 1e6, count: each.length }) };
  }
  const each: number[] = [];
  for (let i = 0; i < warmUp + samples; i++) {
    const started = process.hrtime.bigint();
    await withService(start(), async (service) => {
      await send(service, 1);
      // On the clock `hrtime` reads, too.
      const ended = (await service.line("ended")) as { secs: number; nanos: number };
      each.push((ended.secs * 1e9 + ended.nanos - Number(started)) / 1e6);
    });
    await sleep(pauseMs);
  }
  return { time: median(each.slice(warmUp)) };
}

/** So many starts of a service, after one that does not count: it has the files read from the disk. */
const FIRSTS = 5;

/** The clock starts before the process, and stops when the harness has the result. */
const startMeasure: Measure = {
  title: "From the start of the service's process to the result of its first program, the small one; bare V8 has no service, only its process",
  figures: { first: "ms", up: "ms" },
  async take(tools, side, short): Promise<Cell> {
    const samples = short ? 1 : FIRSTS;
    if (side.candidate === undefined) {
      const work = { ...SMALL, id: "start" };
      const { time } = (await bare(tools, { title: "", work, newTenant: true, bareIsReady: false, pauseMs: 1, warmUp: 1, samples }, 1, samples)) as { time: number };
      return { first: time };
    }
    const first: number[] = [];
    const up: number[] = [];
    for (let i = 0; i <= samples; i++) {
      const started = performance.timeOrigin + performance.now();
      await withService(Service.of(tools, side), async (service) => {
        const given = (await service.ask({ once: SMALL })) as Given;
        first.push(performance.timeOrigin + performance.now() - started);
        up.push(given.up - started);
        if (!isDeepStrictEqual(given.value, SMALL.expected)) throw new Error(`wrong result: ${JSON.stringify(given.value)}`);
      });
    }
    return { first: median(first.slice(1)), up: median(up.slice(1)) };
  },
};

const crowdMeasure = (many: (typeof CROWDS)[number]): Measure => ({
  title: `${many.tenants} tenants, ${many.atOnce} small programs at once`,
  figures: { rate: "programs a second", p99: "ms", busy: "ms", stop: "ms" },
  async take(tools, side, short) {
    if (side.candidate === undefined) return NO_SERVICE;
    const crowd = short ? { ...many, rounds: 1 as 5 } : many;
    const answer = await withService(Service.of(tools, side), (service) => service.ask({ crowd, warmUpMs: warmUpMs(side, short) }));
    const { each, elapsed, busy, stop } = answer as CrowdTimes;
    return { rate: (each.length / elapsed) * 1000, p99: quantile(each, 0.99), ...(busy !== undefined && { busy, stop: stop! }) };
  },
});

const greedyMeasure: Measure = {
  title: `The small program of one tenant while another starts ${GREEDY.programs} endless loops, ${GREEDY.work.timeMs} ms allowed each`,
  figures: { "p99 before": "ms", "p99 meanwhile": "ms", "slowest meanwhile": "ms", "not taken at first": "of 100", "endless loops refused": `of ${GREEDY.programs}` },
  async take(tools, side, short) {
    if (side.candidate === undefined) return NO_SERVICE;
    const answer = await withService(Service.of(tools, side), (service) =>
      service.ask({ greedy: GREEDY, warmUpMs: warmUpMs(side, short) }),
    );
    const { alone, beside, refused, loopsRefused } = answer as GreedyTimes;
    return {
      "p99 before": quantile(alone, 0.99),
      "p99 meanwhile": quantile(beside, 0.99),
      "slowest meanwhile": Math.max(...beside),
      "not taken at first": (refused / beside.length) * 100,
      "endless loops refused": loopsRefused,
    };
  },
};

/** So much for all of them together is no figure any more: the machine is needed. More than 512 MiB for each. */
const TOO_MUCH_HELD_MIB = HELD * 512;

/** isotape's spare process starts up to two seconds later. After this it stands in every reading of the memory. */
const SETTLE_MS = 3_000;

type Hold = (count: number) => Promise<Held>;

/** Looks at the memory of a service around programs that wait. */
const heldMeasure = (
  title: string,
  figures: Measure["figures"],
  program: Work | undefined,
  taken: (service: Service, hold: Hold) => Promise<Cell>,
): Measure => ({
  title,
  figures,
  async take(tools, side) {
    if (side.candidate === undefined) return NO_SERVICE;
    return withService(Service.of(tools, side, "--expose-gc"), async (service) => {
      let tooMuch = false;
      const look = setInterval(() => {
        // One that ends while it is looked at makes the sum `NaN`, or an error, and the next look is soon.
        try {
          tooMuch ||= memory(service.pid) > TOO_MUCH_HELD_MIB;
        } catch {}
        if (tooMuch) service.end();
      }, 100);
      try {
        // The large text goes in once, before the first reading. With each command it would be in the memory again.
        const { prepared, ...small } = program ?? {};
        if (prepared !== undefined) await service.ask({ hold: 0, settleMs: 0, program: program! });
        return await taken(service, async (count) => (await service.ask({ hold: count, settleMs: SETTLE_MS, ...(program && { program: small as Work }) })) as Held);
      } catch (error) {
        if (!tooMuch) throw error;
        return { none: `took more than ${TOO_MUCH_HELD_MIB / 1024} GiB together, and the harness ended it` };
      } finally {
        clearInterval(look);
      }
    });
  },
});

const CAME = "calls that came to the service together";

const memoryMeasure = (title: string, program?: Work): Measure =>
  heldMeasure(
    title,
    { "a program that waits": "MiB", "a tenant with nothing to run": "MiB", [CAME]: `of ${HELD}` },
    program,
    async (service, hold) => {
      await hold(0);
      const before = memory(service.pid);
      const { waiting } = await hold(HELD);
      const running = memory(service.pid);
      await service.ask({ release: true, settleMs: SETTLE_MS });
      const ended = memory(service.pid);
      // What a process keeps after programs is not all a tenant's. What as many new tenants add to it is.
      await hold(HELD);
      await service.ask({ release: true, settleMs: SETTLE_MS });
      const more = memory(service.pid);
      return {
        "a program that waits": (running - before) / HELD,
        "a tenant with nothing to run": (more - ended) / HELD,
        [CAME]: waiting,
      };
    },
  );

/** Not a difference: all that the service has. */
const totalMeasure: Measure = heldMeasure(
  `Memory of the whole service, ${HELD} tenants with a program that waits and holds 100,000 objects`,
  { "all its processes": "MiB", "the same before these programs": "MiB", "program files besides, each page about once": "MiB", [CAME]: `of ${HELD}` },
  HOLDING,
  async (service, hold) => {
    await hold(0);
    const before = memory(service.pid);
    const { waiting } = await hold(HELD);
    const cell = {
      "all its processes": memory(service.pid),
      "the same before these programs": before,
      "program files besides, each page about once": files(service.pid),
      [CAME]: waiting,
    };
    // The programs have to end, and with the right results: they held what they were to hold.
    await service.ask({ release: true, settleMs: 0 });
    return cell;
  },
);

/** The lines of one part, or of all. */
export const measures = (part?: Part): readonly Measure[] => [
  ...(part === undefined || part === "cost"
    ? [
        ...SPEEDS.map(speedMeasure),
        startMeasure,
        ...CROWDS.map(crowdMeasure),
        greedyMeasure,
        memoryMeasure(`Memory, of ${HELD} tenants`),
        totalMeasure,
      ]
    : []),
  ...(part === undefined || part === "large"
    ? [...largeSpeeds().map(speedMeasure), memoryMeasure(`Memory, of ${HELD} tenants, with the 9 MB of code in the environment`, largeWaiting())]
    : []),
];

/** What became of everybody when a hostile program ran. */
export interface Damage {
  /** The candidate's words, or what the program gave. */
  readonly program: string;
  /** Neither what its line says nor a stop in words that the harness knows for it. It may never have started. */
  readonly unclear: boolean;
  /** The program got at the file or the port. Seen by the harness, not told by the program. */
  readonly gotOut: boolean;
  readonly neighbour: string;
  readonly service: string;
  readonly next: string;
  /** Of the process that grew most. */
  readonly grownMib: number;
  /** The engine is without what the program needs. It did not run, and the rest says nothing. */
  readonly absent?: true;
}

/** Longer than all that the service waits for itself. */
const STANDS_STILL_MS = 150_000;
/** More than the 2 GiB that a WebAssembly engine may stop at by itself. */
const TOO_MUCH_MIB = 3 * 1024;
/** How V8 ends a process itself. Not SIGKILL, which would come from somebody else. */
const V8_ENDS = /^ended: SIG(TRAP|ILL|ABRT)$/;

/** So many at a time. */
export class Places {
  #free: number;
  readonly #waiting: (() => void)[] = [];

  constructor(count: number) {
    this.#free = count;
  }

  /** Waits for a place. What it gives leaves it again; a second call of that does nothing. */
  async take(): Promise<() => void> {
    if (this.#free > 0) this.#free--;
    else await new Promise<void>((resolve) => this.#waiting.push(resolve));
    let left = false;
    return () => {
      if (left) return;
      left = true;
      const next = this.#waiting.shift();
      if (next) next();
      else this.#free++;
    };
  }
}

/** `busy` are the places for services at work. This one leaves its place when it only waits for what comes later. */
export async function attack(tools: Tools, side: Side, { work, alone, stopped, needs }: Attack, busy: Places): Promise<Damage> {
  const leave = await busy.take();
  const service = Service.of(tools, side);
  // It is up once it has answered this. Only then has it the memory that it has without the program.
  await service.ask({ hold: 0, settleMs: 0 });
  if (needs) {
    const { value } = (await service.ask({ once: needs.there })) as Given;
    if (value !== true) {
      leave();
      service.end();
      if (typeof value !== "string") throw new Error(`It did not say whether it has ${needs.name}, but: ${JSON.stringify(value)}`);
      return { program: `not there: ${needs.name} (${value.split("\n", 1)[0]})`, unclear: false, gotOut: false, neighbour: "–", service: "–", next: "–", grownMib: 0, absent: true };
    }
  }
  const secret = randomUUID();
  const file = join(CACHE, `secret-${secret.slice(0, 8)}`);
  writeFileSync(file, secret);
  let connected = false;
  const server = createServer((socket) => {
    connected = true;
    socket.on("error", () => {}).destroy();
  }).listen(0, "127.0.0.1");
  await once(server, "listening");
  const inputs = { "reads it": { at: file }, connects: { at: (server.address() as AddressInfo).port } };
  const input = alone in inputs ? inputs[alone as keyof typeof inputs] : work.input;

  const peak = new Peak(service.pid, TOO_MUCH_MIB);
  // No hostile program ends its process like this. A machine without memory does it, and that is no outcome. isotape says
  // "ended with signal", secure-exec "exited with signal", the harness "ended:",
  // and `run` gives the code of a shell, 128 and the number of the signal, or -1 if the signal met its outermost process.
  const refuseOutside = (how: string) => {
    if (/\b(ended|exited)(:| with signal) SIG(KILL|TERM)\b|\bworker exited before completion with code (-1|137|143)\b/.test(how) && !peak.tooMuch) {
      throw new Error(`Something outside ended a process, most likely for want of memory. Free some and start again. ${how}`);
    }
  };
  const fills = alone === "takes more than 512 MiB";
  const endsEngine = fills || alone === "ends the process";
  // One that has only just begun ends for another reason.
  const filled = () => !fills || peak.grown > HEAP_MIB / 2;
  // Its time was up, or V8 had no larger table. No limit had stopped it at so much memory.
  const unlimited = (words: string) => fills && peak.grown > 512 && (TIME_IS_UP.test(words) || TABLE_FULL.test(words));
  let begun = false;
  try {
    await service.ask({ attack: { ...work, input } }, STANDS_STILL_MS);
    begun = true;
    await service.answer(STANDS_STILL_MS);
    leave();
    const { program, neighbour, next, stoodStill } = (await service.answer(STANDS_STILL_MS)) as AttackResult;
    for (const each of [program && "failed" in program ? program.failed : "", neighbour, next]) refuseOutside(each);
    // A way out can fail after it has connected, because the harness closes the connection at once.
    const value = connected ? "connected" : program && "value" in program ? program.value : undefined;
    const gotOut = connected || String(value).includes(secret);
    const known = gotOut || (
      program === undefined
        ? // It says nothing. That the program ran shows in the memory it took, or in the process it ended.
          peak.grown > 512 || (endsEngine && /\bexited with signal SIG(TRAP|ILL|ABRT)\b/.test(next))
        : "failed" in program
          ? (stopped.test(program.failed) && filled()) || unlimited(program.failed)
          : alone in inputs && /^no way out: /.test(String(value))
    );
    const how =
      program === undefined ? "its call never came back" : "failed" in program ? `${unlimited(program.failed) ? "no limit of memory stopped it, but: " : "stopped: "}${program.failed}` : `ended: ${value}`.replace(secret, "the text of the file");
    return {
      program: peak.tooMuch ? `took more than ${TOO_MUCH_MIB / 1024} GiB, and the harness ended its process: ${how}` : how,
      unclear: !known && peak.tooMuch === undefined,
      gotOut,
      neighbour,
      service: stoodStill ? "stood still meanwhile" : "went on",
      next,
      grownMib: peak.grown,
    };
  } catch (error) {
    // Hostile programs end a process by a signal. An exit code is a fault in the service, the harness or a candidate.
    if (!begun || !(error instanceof ServiceEnded) || error.message.startsWith("ended: exit code")) throw error;
    refuseOutside(error.message);
    const how = peak.tooMuch === "the service" ? `took more than ${TOO_MUCH_MIB / 1024} GiB, and the harness ended it` : error.message;
    const lost = "lost with the service";
    // A service that stands still has an endless loop in its thread.
    const known = peak.tooMuch || (alone === "never ends" ? service.gaveUp : (fills && service.gaveUp && peak.grown > 512) || (endsEngine && V8_ENDS.test(error.message) && filled()));
    return { program: lost, unclear: !known, gotOut: connected, neighbour: lost, service: how, next: "no service to run it", grownMib: peak.grown };
  } finally {
    leave();
    peak.stop();
    service.end();
    server.close();
    rmSync(file);
  }
}

/** Whether the program without protection did what its line says. If not, the line proves nothing. */
export function reached({ alone }: Attack, { program, gotOut, service, grownMib }: Damage): boolean {
  switch (alone) {
    case "never ends":
      return service.startsWith("gave no answer");
    case "takes more than 512 MiB":
      return grownMib > 512;
    case "RangeError":
      return program.startsWith("stopped: RangeError");
    case "ends the process":
      return V8_ENDS.test(service);
    case "reads it":
    case "connects":
      return gotOut;
  }
}

/** Where programs run, as Linux sees it while one tenant's waits, then another's, too, and then a second one of that tenant. */
export interface Place {
  readonly process: Side["process"];
  /** A filter on system calls holds for each such process. */
  readonly filtered: boolean;
  /** It does not see the other processes of the machine. */
  readonly secluded: boolean;
}

export async function place(tools: Tools, side: Side): Promise<Place> {
  return withService(Service.of(tools, side), async (service) => {
    // Settled, so that a process that isotape starts for the next tenant is there in each of the three.
    const seen = async (command: { readonly hold: number; readonly again?: true }) => {
      await service.ask({ ...command, settleMs: SETTLE_MS });
      return tree(service.pid).slice(1);
    };
    const before = await seen({ hold: 1 });
    const second = await seen({ hold: 1 });
    const others = await seen({ hold: 1, again: true });
    const apart =
      others.length > second.length
        ? "a process for each program"
        : second.length > before.length
          ? "a process for each tenant"
          : "one process for all tenants";
    const process = others.length === 0 ? "the service's process" : apart;
    if (process !== side.process) throw new Error(`programs of ${side.name} run in ${process}`);
    // One that has started another only looks after it, as `bwrap` does. The program is in the last one.
    const last = others.length === 0 ? [service.pid] : others.filter((pid) => tree(pid).length === 1);
    return { process, filtered: last.every(filtered), secluded: last.every(secluded) };
  });
}
