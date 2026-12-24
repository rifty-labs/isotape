/** Starts a service for each thing that is looked at, asks it, and ends it. */
import { type ChildProcess, spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { type AddressInfo } from "node:net";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as sleep } from "node:timers/promises";
import { end, filtered, memory, Peak, tree } from "./processes.ts";
import type { Answer, AttackResult, Command, CrowdTimes, GreedyTimes, Times } from "./service.ts";
import { CACHE, environment, HERE, ROOT, type Tools } from "./setup.ts";
import type { Side } from "./sides.ts";
import { type Attack, CROWDS, GREEDY, HEAP_MIB, HELD, type Speed } from "./work.ts";

/** Figures by name, or why there are none. */
export type Cell = { readonly [figure: string]: number } | { readonly none: string };

/** One group of lines of table 1. */
export interface Measure {
  readonly title: string;
  /** Name and unit of each figure, in the order of the lines. */
  readonly figures: Readonly<Record<string, string>>;
  take(tools: Tools, side: Side, short: boolean): Promise<Cell>;
}

/** A service that has given no answer for so long will not. The longest one takes a minute. */
const GIVE_UP_MS = 300_000;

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
    this.#process = spawn(program, args, { cwd: ROOT, env: environment(), stdio: ["pipe", "pipe", "pipe"] });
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
    const service = [tools.node, ...side.flags, ...flags, join(HERE, "service.ts"), side.candidate!];
    return new Service("prlimit", ["--core=0", "setpriv", "--pdeathsig", "KILL", ...service]);
  }

  get pid(): number {
    return this.#process.pid!;
  }

  async line(text: string, giveUpMs = GIVE_UP_MS): Promise<unknown> {
    this.#process.stdin!.write(`${text}\n`);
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

const NO_SERVICE = { none: "the baseline has no service" };

const speedMeasure = (speed: Speed): Measure => ({
  title: speed.title,
  figures: { time: "ms", busy: "ms", stop: "ms" },
  async take(tools, side, short) {
    const { warmUp, samples } = short ? { warmUp: 1, samples: 2 } : speed;
    if (side.candidate === undefined) return bare(tools, speed, warmUp, samples);
    const answer = await withService(Service.of(tools, side), (service) =>
      service.ask({ speed: speed.work, newTenant: speed.newTenant, pauseMs: speed.pauseMs, warmUp, samples }),
    );
    if ("cannot" in answer) return { none: "cannot" };
    const { each, busy, stop } = answer as Times;
    return { time: median(each), busy: median(busy), stop };
  },
});

/** Asks the baseline of `bench/`; `bench/src/engine/mod.rs` says how. The input is a part of the program's text. */
async function bare(tools: Tools, { work, newTenant, pauseMs }: Speed, warmUp: number, samples: number): Promise<Cell> {
  if (work.host.length > 0 || work.id.startsWith("bytes")) return NO_SERVICE;
  const scenario = JSON.stringify({
    id: work.id,
    title: work.id,
    measure: newTenant ? "new_process" : "run",
    snapshot: work.prepared ?? null,
    has_clock: false,
    shared_bytes: null,
    // As with the candidates: a text seen before is compiled already.
    is_known: !newTenant,
    heap_bytes: HEAP_MIB * 1024 * 1024,
    program: {
      source: `export default JSON.stringify((${work.program})(${JSON.stringify(work.input)}))`,
      result: work.expected,
      shared: 0,
    },
  });
  const start = () => new Service(tools.bench, ["engine", "bare-result"]);
  const send = (service: Service, count: number) => service.line(`${scenario}\n${count}`) as Promise<number[]>;
  if (!newTenant) {
    const each = await withService(start(), async (service) => {
      await send(service, warmUp);
      return (await service.line(String(samples))) as number[];
    });
    return { time: median(each) / 1e6 };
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

const crowdMeasure = (many: (typeof CROWDS)[number]): Measure => ({
  title: `${many.tenants} tenants, ${many.atOnce} small programs at once`,
  figures: { rate: "programs a second", p99: "ms", busy: "ms", stop: "ms" },
  async take(tools, side, short) {
    if (side.candidate === undefined) return NO_SERVICE;
    const crowd = short ? { ...many, rounds: 1 as 10 } : many;
    const answer = await withService(Service.of(tools, side), (service) => service.ask({ crowd }));
    const { each, elapsed, busy, stop } = answer as CrowdTimes;
    return { rate: (each.length / elapsed) * 1000, p99: quantile(each, 0.99), busy, stop };
  },
});

const greedyMeasure: Measure = {
  title: `The small program of one tenant while another starts ${GREEDY.programs} endless loops, ${GREEDY.work.timeMs} ms allowed each`,
  figures: { "p99 before": "ms", "p99 meanwhile": "ms", "slowest meanwhile": "ms" },
  async take(tools, side) {
    if (side.candidate === undefined) return NO_SERVICE;
    const answer = await withService(Service.of(tools, side), (service) => service.ask({ greedy: GREEDY }));
    const { alone, beside } = answer as GreedyTimes;
    return {
      "p99 before": quantile(alone, 0.99),
      "p99 meanwhile": quantile(beside, 0.99),
      "slowest meanwhile": Math.max(...beside),
    };
  },
};

const memoryMeasure: Measure = {
  title: `Memory, of ${HELD} tenants`,
  figures: { "a program that waits": "MiB", "a tenant with nothing to run": "MiB" },
  async take(tools, side) {
    if (side.candidate === undefined) return NO_SERVICE;
    return withService(Service.of(tools, side, "--expose-gc"), async (service) => {
      await service.ask({ hold: 0 });
      const before = memory(service.pid);
      await service.ask({ hold: HELD });
      const running = memory(service.pid);
      await service.ask({ release: true });
      const ended = memory(service.pid);
      // What a process keeps after programs is not all a tenant's. What as many new tenants add to it is.
      await service.ask({ hold: HELD });
      await service.ask({ release: true });
      const more = memory(service.pid);
      return {
        "a program that waits": (running - before) / HELD,
        "a tenant with nothing to run": (more - ended) / HELD,
      };
    });
  },
};

export const measures = (speeds: readonly Speed[]): readonly Measure[] => [
  ...speeds.map(speedMeasure),
  ...CROWDS.map(crowdMeasure),
  greedyMeasure,
  memoryMeasure,
];

/** What became of everybody when a hostile program ran. */
export interface Damage {
  /** The candidate's words, or what the program gave. */
  readonly program: string;
  /** The program got at the file or the port. Seen by the harness, not told by the program. */
  readonly gotOut: boolean;
  readonly neighbour: string;
  readonly service: string;
  readonly next: string;
  /** Of the process that grew most. */
  readonly grownMib: number;
}

/** Longer than all that the service waits for itself. */
const STANDS_STILL_MS = 75_000;
const TOO_MUCH_MIB = 3 * 1024;

export async function attack(tools: Tools, side: Side, { work, alone }: Attack): Promise<Damage> {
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

  const service = Service.of(tools, side);
  // It is up once it has answered this. Only then has it the memory that it has without the program.
  await service.ask({ hold: 0 });
  const peak = new Peak(service.pid, TOO_MUCH_MIB);
  // No hostile program ends its process like this. A machine without memory does it, and that is no outcome. isotape says
  // "ended with signal", the others "ended:".
  const refuseOutside = (how: string) => {
    if (/\bended(:| with signal) SIG(KILL|TERM)\b/.test(how) && !peak.tooMuch) {
      throw new Error(`Something outside ended a process, most likely for want of memory. Free some and start again. ${how}`);
    }
  };
  try {
    const { program, neighbour, next, stoodStill } = (await service.ask(
      { attack: { ...work, input } },
      STANDS_STILL_MS,
    )) as AttackResult;
    for (const each of [program && "failed" in program ? program.failed : "", neighbour, next]) refuseOutside(each);
    // A way out can fail after it has connected, because the harness closes the connection at once.
    const value = connected ? "connected" : program && "value" in program ? program.value : undefined;
    return {
      program:
        program === undefined ? "did not end" : "failed" in program ? `stopped: ${program.failed}` : `ended: ${value}`.replace(secret, "the text of the file"),
      gotOut: connected || String(value).includes(secret),
      neighbour,
      service: stoodStill ? "stood still meanwhile" : "went on",
      next,
      grownMib: peak.grown,
    };
  } catch (error) {
    // Hostile programs end a process by a signal. An exit code is a fault in the service, the harness or a candidate.
    if (!(error instanceof ServiceEnded) || error.message.startsWith("ended: exit code")) throw error;
    refuseOutside(error.message);
    const how = peak.tooMuch ? `took more than ${TOO_MUCH_MIB / 1024} GiB, and the harness ended it` : error.message;
    const lost = "lost with the service";
    return { program: lost, gotOut: connected, neighbour: lost, service: how, next: "no service to run it", grownMib: peak.grown };
  } finally {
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
      // How V8 ends a process itself. Not SIGKILL, which would come from somebody else.
      return /^ended: SIG(TRAP|ILL|ABRT)$/.test(service);
    case "reads it":
    case "connects":
      return gotOut;
  }
}

/** Where programs run, as Linux sees it while one tenant's waits, and then another's, too. */
export interface Place {
  readonly process: Side["process"];
  /** A filter on system calls holds for each such process. */
  readonly filtered: boolean;
}

export async function place(tools: Tools, side: Side): Promise<Place> {
  return withService(Service.of(tools, side), async (service) => {
    await service.ask({ hold: 1 });
    const before = tree(service.pid).slice(1);
    await service.ask({ hold: 1 });
    const others = tree(service.pid).slice(1);
    const apart = others.length > before.length ? "a process for each tenant" : "one process for all tenants";
    const process = others.length === 0 ? "the service's process" : apart;
    if (process !== side.process) throw new Error(`programs of ${side.name} run in ${process}`);
    return { process, filtered: (others.length === 0 ? [service.pid] : others).every(filtered) };
  });
}
