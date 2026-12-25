/** A service with more tenants than processes, whose runs are cancelled, refused and lost at any moment. */
import assert from "node:assert/strict";
import { test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { isDeepStrictEqual } from "node:util";
import { Isotape, IsotapeError, type PreparedEnvironment, type RunOptions, type SharedBytes } from "isotape";
import { workerBinary } from "../src/binary.ts";
import { readPoolOptions, readPrepareOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import { Session } from "../src/protocol/index.ts";
import { Spare } from "../src/spare.ts";
import { Starter } from "../src/starter.ts";
import { mostWithSpare, watchSteps } from "./holds.ts";
import { signalIfThere, until, workers } from "./processes.ts";
import { onStart } from "./starts.ts";
import { cases, limit, Random } from "./protocol/random.ts";

const DEAF = "export default () => [].indexOf.call({ length: 2 ** 53 - 1 }, 1)";
const large = new Uint8Array(3 << 20);
/** Says whether all its bytes are those of one run, and which. */
const MARK = "export default (x) => x instanceof Uint8Array ? [x.length, x.every((byte) => byte === x[0]) && x[0]] : 0";
const programs = [
  MARK, MARK,
  "export default (x) => 1",
  // It ends while an answer is on its way.
  "export default (_, host) => { host.large(); host.large(); host.large(); return host.now(); }",
  // Shared bytes come with an answer, also after it was cancelled or beside others.
  "export default async (_, host) => { await Promise.all([host.bytes(), host.bytes()]).catch(() => {}); return host.soon(); }",
  "export default (_, host) => host.never()", "export default (_, host) => host.soon()", "export default (_, host) => host.large()", "throw 1",
];

async function play(seed: number, seen: ReturnType<typeof watchSteps>): Promise<void> {
  const random = new Random(seed);
  // Few tenants with programs of which the store has room for one, and workers that are slow to read them.
  const isHeavy = random.below(3) === 0;
  // Three tenants that always have a next run, for two processes: which one makes room changes all the time.
  const isBusy = !isHeavy && random.below(3) === 0;
  // Runs start from states that come and go, and setups have processes beside those of the runs.
  const hasStates = random.below(3) === 0;
  // Runs are given shared bytes that come and go, in the input or by a host function.
  const hasBytes = random.below(3) === 0;
  // Programs that ignore their stop, so their process takes no more runs and goes on for a second.
  let deaf = random.below(6) === 0 ? 2 : 0;
  const tenants = isHeavy ? 2 : isBusy ? 3 : 6;
  const maxProcesses = isBusy ? 2 : 1 + random.below(3);
  const maxRuns = isBusy ? 1000 : random.pick([1, 3, 8, 1000]);
  const options = {
    placement: isBusy ? "process-per-tenant" as const : random.pick(["process-per-tenant", "process-per-tenant", "shared-process"] as const),
    maxProcesses,
    maxRuns,
    maxRunsPerTenant: random.pick([1, 2, 8]),
    idleProcessMs: random.pick([0, 20, 10_000]),
    keepReady: random.pick(["nothing", "auto", "everything"] as const),
  };
  const isotape = new Isotape(options);
  const most = mostWithSpare(readPoolOptions(options), Math.max(maxProcesses, maxRuns + 1));
  const handles: SharedBytes[] = [];
  const bytes = () => random.pick(handles.slice(-3));
  const share = () => {
    results.push(isotape.shareBytes(random.pick([large, large.subarray(0, 9)])).then(
      (handle) => void handles.push(handle),
      // While it closes, it still starts processes for the runs that wait, and we come from there.
      (error) => void (error.code === "ISOTAPE_CLOSED" || seen.wrong.push(`shareBytes is rejected with ${error}`)),
    ));
  };
  const host = {
    now: () => 1, never: () => new Promise(() => {}), soon: () => sleep(random.below(8)), large: () => large,
    bytes: () => [bytes(), bytes()],
  };
  const results: Promise<unknown>[] = [];
  const controllers: AbortController[] = [];
  const environments: PreparedEnvironment[] = [];
  const setups = ["globalThis.x = 1", "globalThis.x = new Uint8Array(3 << 20)", "throw 1", "for (;;);"];
  const prepare = (trustedCode = random.pick(setups)) => {
    results.push(isotape.prepare({ trustedCode, limits: { cpuMs: 200, wallMs: random.pick([20, 5000]) } }).then(
      (environment) => void environments.push(environment),
      (error) => void (error instanceof IsotapeError || error.message === "no timer" || seen.wrong.push(`a setup is rejected with ${error}`)),
    ));
  };
  // Also twice, and before a run that wants it.
  const release = () => random.pick(environments.slice(-3))?.release();
  const run = (odd = random.below(20)) => {
    const controller = new AbortController();
    const { signal } = controller;
    const listen = signal.addEventListener.bind(signal);
    if (odd === 0) {
      signal.addEventListener = () => {
        throw new Error("no listener");
      };
    }
    if (odd === 2) {
      signal.removeEventListener = () => {
        throw new Error("no removal");
      };
    }
    if (odd === 1) signal.addEventListener = (...args: Parameters<typeof listen>) => (listen(...args), controller.abort());
    controllers.push(controller);
    const own = random.below(isHeavy ? 2 : 10) === 0 ? ` //${seed} ${results.length}${"x".repeat(5 << 20)}` : "";
    const isDeaf = deaf > 0 && random.below(4) === 0;
    if (isDeaf) deaf--;
    const code = (isDeaf ? DEAF : random.pick(programs)) + own;
    const mark = 1 + (results.length % 250);
    const marked = random.below(3) === 0 ? new Uint8Array(65_536 + random.below(200_000)).fill(mark) : undefined;
    const options: RunOptions = {
      tenant: `tenant ${random.below(tenants)}`,
      code,
      input: marked ?? (random.below(8) === 0 ? large : random.below(2) === 0 ? [bytes(), bytes()] : 0),
      host,
      limits: { heapMiB: random.pick([64, 64, 1024, 2048]), wallMs: isDeaf || code.includes("never") ? random.pick([20, 60]) : random.pick([20, 5000]) },
      signal,
      environment: random.below(3) > 0 ? random.pick(environments.slice(-3)) : undefined,
    };
    const length = marked?.length;
    results.push(isotape.run(options).then((result) => {
      if (length === undefined || !code.startsWith(MARK) || result.status !== "ok") return;
      if (!isDeepStrictEqual(result.value, [length, mark])) seen.wrong.push(`a run got ${result.value} and not ${length} times ${mark}`);
    }).catch((error) => {
      const isOurs = error instanceof IsotapeError || error.message === "no timer" || error.message === "no listener";
      if (!isOurs) seen.wrong.push(`a run is rejected with ${error}`);
    }));
    // What the caller does with it now is no business of the run.
    marked?.fill(0);
    if (random.below(3) === 0) setTimeout(() => controller.abort(), random.below(40));
  };
  const cancel = () => random.pick(controllers.slice(-8))?.abort();
  // The pool asks for a process in the middle of a step.
  const inside = () => {
    if (random.below(3) > 0) return;
    if (hasStates && random.below(3) === 0) random.pick([() => prepare(), release])();
    else if (hasBytes && random.below(3) === 0) random.pick([share, () => bytes()?.release()])();
    else if (random.below(2) === 0) cancel();
    else run(random.below(4));
  };
  const stop = onStart(inside);
  const { start } = Session.prototype;
  Session.prototype.start = function (message) {
    if (random.below(isHeavy ? 3 : 25) === 0) throw new Error("too large");
    return start.call(this, message);
  };
  const { setInterval } = globalThis;
  if (random.below(4) === 0) {
    // The first step of all fails.
    globalThis.setInterval = (() => {
      globalThis.setInterval = setInterval;
      throw new Error("no timer");
    }) as unknown as typeof setInterval;
  }
  if (hasStates) {
    prepare("globalThis.x = 1");
    await results[0];
  }
  if (hasBytes) share();
  for (let i = 0; i < 60; i++) {
    if (random.below(3) === 0) cancel();
    else run();
    if (hasStates && random.below(12) === 0) prepare();
    if (hasStates && random.below(12) === 0) release();
    if (hasBytes && random.below(8) === 0) share();
    if (hasBytes && random.below(8) === 0) bytes()?.release();
    if (random.below(isHeavy ? 8 : 20) === 0) {
      const worker = workers()[0];
      if (worker !== undefined) {
        const signal = random.pick(["SIGKILL", "SIGSTOP", "SIGSTOP"] as const);
        signalIfThere(worker, signal);
        if (signal === "SIGSTOP") setTimeout(() => workers().includes(worker) && signalIfThere(worker, "SIGCONT"), isHeavy ? 100 : 20);
      }
    }
    if (random.below(5) === 0) await sleep(random.below(8));
    seen.look();
    if (random.below(8) === 0 && workers().length > most + (hasStates ? maxProcesses : 0)) seen.wrong.push("more processes live than may");
  }
  await isotape.close({ cancelRuns: random.below(2) === 0 });
  stop();
  Session.prototype.start = start;
  await Promise.all(results);
  assert.deepEqual(workers(), []);
}

/** Most runs are of a tenant that is new, and the process that stands ready is loaded for them, for others or for nobody. */
async function playNewTenants(seed: number, seen: ReturnType<typeof watchSteps>): Promise<void> {
  const random = new Random(seed);
  const pool = new Pool(readPoolOptions({ maxProcesses: 1 + random.below(3), keepReady: "everything", idleProcessMs: 60_000 }), new Starter(workerBinary()));
  let last = 0;
  const prepare = async () => {
    const x = ++last;
    return { x, environment: await pool.prepare(readPrepareOptions({ trustedCode: `globalThis.x = ${x}` })) };
  };
  const environments = [await prepare(), await prepare()];
  const results: Promise<unknown>[] = [];
  const controllers: AbortController[] = [];
  let tenants = 0;
  const run = () => {
    const from = random.pick([environments[0], environments[0], environments[1], undefined]);
    const controller = new AbortController();
    controllers.push(controller);
    const tenant = `tenant ${random.below(5) === 0 ? random.below(tenants + 1) : tenants++}`;
    const code = "export default typeof x === 'undefined' ? 0 : x";
    results.push(pool.run(readRunOptions({ tenant, code, environment: from?.environment, signal: controller.signal })).then(
      (result) => {
        if (result.status === "cancelled" || (result.status === "ok" && result.value === (from?.x ?? 0))) return;
        seen.wrong.push(`a run from ${from?.x} ended as ${JSON.stringify(result)}`);
      },
      (error) => void (error.code === "ISOTAPE_VALUE_CANNOT_CROSS" || seen.wrong.push(`a run is rejected with ${error}`)),
    ));
    if (random.below(6) === 0) controller.abort();
  };
  const cancel = () => random.pick(controllers.slice(-4))?.abort();
  const replace = async () => {
    const next = await prepare();
    const [old] = environments.splice(random.below(2), 1, next);
    old!.environment.release();
  };
  // The pool asks for a process in the middle of a step.
  let isOpen = true;
  const stop = onStart(() => {
    if (isOpen && random.below(4) === 0) random.pick([run, cancel])();
  });
  const { start } = Session.prototype;
  Session.prototype.start = function (message) {
    if (random.below(10) === 0) throw new Error("too large");
    return start.call(this, message);
  };
  for (let i = 0; i < 30; i++) {
    const what = random.below(10);
    if (what === 0) await replace();
    else if (what === 1) cancel();
    else if (what < 6) run();
    else {
      // The next tenant finds one that is up, with what it was sent. There is none once all processes are gone, also those that end just now.
      await Promise.all(results);
      await until(() => pool.state.processes.size === 0 || pool.state.spare?.isReady === true);
      run();
    }
    seen.look();
  }
  isOpen = false;
  await pool.close(random.below(2) === 0);
  stop();
  Session.prototype.start = start;
  await Promise.all(results);
  assert.deepEqual(workers(), []);
}

test("no new tenant gets a process that is loaded for others, whatever comes in between", limit(120_000), async (t) => {
  const { count } = cases(20);
  const first = Number(process.env.ISOTAPE_SEED ?? 1);
  const seen = watchSteps(t);
  let [given, passedOver] = [0, 0];
  const { giveTo, passOver } = Spare.prototype;
  t.after(() => Object.assign(Spare.prototype, { giveTo, passOver }));
  Spare.prototype.giveTo = function (owner) {
    const all = giveTo.call(this, owner);
    if (all.has !== undefined) given++;
    return all;
  };
  Spare.prototype.passOver = function () {
    if (this.state.has !== undefined) passedOver++;
    passOver.call(this);
  };
  for (let seed = first; seed < first + count; seed++) {
    try {
      await playNewTenants(seed, seen);
      assert.deepEqual(seen.wrong, []);
    } catch (error) {
      throw new Error(`To see it again: ISOTAPE_SEED=${seed}. ${seen.wrong.join("; ")}`, { cause: error });
    }
  }
  t.diagnostic(`${given} got a loaded process, and ${passedOver} got another one instead`);
  assert.ok(given > 0 && passedOver > 0);
});

test("what must hold in a pool holds after every step", limit(120_000), async (t) => {
  const { ISOTAPE_SEED } = process.env;
  const { count } = cases(50);
  const seen = watchSteps(t);
  for (let i = 0, seed = Number(ISOTAPE_SEED ?? 1); i < count; i++, seed++) {
    const stuck = setTimeout(() => t.diagnostic(`No end yet. To see it again: ISOTAPE_SEED=${seed}`), 10_000);
    try {
      await play(seed, seen);
      assert.deepEqual(seen.wrong, []);
    } catch (error) {
      throw new Error(`To see it again: ISOTAPE_SEED=${seed}. ${seen.wrong.join("; ")}`, { cause: error });
    } finally {
      clearTimeout(stuck);
    }
  }
  t.diagnostic(`${seen.steps} steps`);
  assert.ok(seen.steps > 50 * count);
});
