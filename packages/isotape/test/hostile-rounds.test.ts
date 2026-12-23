/**
 * Many runs of several tenants, each tenant with a worker process that a program has taken over. Such a process says
 * what it likes about its own runs. It must not reach anybody else's, nor what the service holds, nor its end.
 */
import assert from "node:assert/strict";
import { chmodSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test, type TestContext } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { isDeepStrictEqual } from "node:util";
import { ErrorForGuest, IsotapeError, type HostContext, type RunResult } from "isotape";
import { readPoolOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import { watchSteps } from "./holds.ts";
import { cases, Random } from "./protocol/random.ts";

const RUNS = 60;
const LARGE = 1 << 20;
const HOST_CALLS = 4;
const STORE = 8 << 20;

const folder = mkdtempSync(join(tmpdir(), "isotape-"));
const notes = join(folder, "notes");
after(() => rmSync(folder, { recursive: true }));

function worker(seed: number): string {
  const file = join(folder, `worker-${seed}`);
  const program = join(import.meta.dirname, "hostile-worker.ts");
  // The process starts with an empty environment, so nothing can look for `node`.
  writeFileSync(file, `#!/bin/sh\nexec '${process.execPath}' '${program}' ${process.pid} ${seed} '${notes}'\n`);
  chmodSync(file, 0o755);
  return file;
}

interface Counts {
  calls: number;
  values: number;
  readonly ends: Record<string, number>;
}

/** What the worker made with `valueOf` for this run, or what is wrong with it. */
function check(value: unknown, token: string): string | undefined {
  const { token: of, seed, any, large } = value as { token: string; seed: number; any: unknown; large?: Uint8Array };
  if (of !== token) return `${token} gets what is for ${of}`;
  if (!isDeepStrictEqual(any, new Random(seed).value(3))) return `${token} gets a value that was changed`;
  if (large !== undefined && !(large.length === 200_000 && large.every((byte) => byte === seed % 256))) {
    return `${token} gets bytes that were changed`;
  }
  return undefined;
}

async function play(t: TestContext, seed: number, wrong: string[], counts: Counts): Promise<void> {
  const random = new Random(seed);
  const pool = new Pool(readPoolOptions({
    maxProcesses: 1 + random.below(4),
    maxRuns: 1 + random.below(10),
    maxRunsPerTenant: 1 + random.below(5),
    idleProcessMs: random.pick([0, 50, 60_000]),
  }), worker(seed));
  const results: Promise<void>[] = [];
  let open = 0;

  const start = (i: number) => {
    const tenant = `tenant ${random.below(4)}`;
    const token = `${tenant}, run ${i}`;
    const controller = new AbortController();
    let [calls, atWork] = [0, 0];
    const host = async (value: unknown, context: HostContext): Promise<unknown> => {
      calls++;
      counts.calls++;
      if (context.tenant !== tenant) wrong.push(`${token} is called in the name of ${context.tenant}`);
      const run = [...pool.state.runs].find((run) => run.request === request);
      if (run === undefined || run.settled) wrong.push(`${token} is called after its end`);
      else if ((value as { token: string }).token === "a guess") {
        // The worker may guess the number of its next run. It must not be believed before it has that run.
        if (run.start?.sent !== true) wrong.push(`${token} is called before it was sent`);
      } else {
        const problem = check(value, token);
        if (problem !== undefined) wrong.push(`a call: ${problem}`);
      }
      if (++atWork > HOST_CALLS) wrong.push(`${token} has more than \`hostCalls\` calls at work`);
      try {
        if (random.below(2) === 0) await sleep(random.below(10));
        switch (random.below(12)) {
          case 0:
            throw new ErrorForGuest(token);
          case 1:
            throw new Error("internal");
          case 2:
            return { token, large: new Uint8Array(LARGE) };
          case 3:
            return () => {};
          default:
            return { token };
        }
      } finally {
        atWork--;
      }
    };
    const request = readRunOptions({
      tenant,
      code: `// ${tenant}${random.below(6) === 0 ? ` ${i}${"x".repeat(3 << 20)}` : ""}`,
      input: { token, large: random.below(8) === 0 ? new Uint8Array(LARGE) : undefined },
      host: { one: host, two: host },
      signal: controller.signal,
      limits: { wallMs: random.pick([50, 5000]), hostCalls: HOST_CALLS, valueBytes: LARGE, outputBytes: 1000 },
    });
    const settled = (kind: string) => {
      open--;
      counts.ends[kind] = (counts.ends[kind] ?? 0) + 1;
    };
    const ended = (result: RunResult) => {
      settled(result.status);
      if (result.status === "ok") {
        counts.values++;
        const problem = check(result.value, token);
        if (problem !== undefined) wrong.push(`a result: ${problem}`);
      }
      if (result.status === "error" && !(result.error.message === token && result.error.code === token)) {
        wrong.push(`${token} gets the error of ${result.error.message}`);
      }
      if (result.status === "cancelled" && !controller.signal.aborted) wrong.push(`${token} was not cancelled by anybody`);
      if (result.status === "lost" && !/^[\x20-\x7e]{1,500}$/.test(result.reason)) wrong.push(`${token}: odd reason`);
      const { stdout, stderr } = result.output;
      if (stdout !== "" && !(stdout === `${token} out` && stderr === `${token} err`)) {
        wrong.push(`${token} gets the output ${stdout}`);
      }
      if (result.hostErrors.length > 16) wrong.push(`${token} has ${result.hostErrors.length} host errors`);
    };
    const refused = (error: unknown) => {
      settled(error instanceof IsotapeError ? error.code : "other");
      if (!(error instanceof IsotapeError)) wrong.push(`${token} is rejected with ${error}`);
      // The caller may run it again.
      if (calls > 0) wrong.push(`${token} is told that nothing ran, after a call`);
    };
    open++;
    results.push(pool.run(request).then(ended, refused));
    if (random.below(4) === 0) setTimeout(() => controller.abort(), random.below(200));
  };

  const look = () => {
    for (const { state } of pool.state.processes) {
      if (state.wasEnded) continue;
      let bytes = 0;
      for (const { frames, next } of state.outbox) {
        for (const frame of frames.slice(next)) for (const piece of frame) bytes += piece.length;
      }
      // The store, and for each run its programs, its input and the answers to its open calls.
      const most = 2 * STORE + state.runs.size * (STORE + (1 + HOST_CALLS) * 1.1 * LARGE);
      if (bytes > most) wrong.push(`${bytes} bytes wait for one process with ${state.runs.size} runs`);
    }
  };

  t.after(async () => {
    // Only after a failure is anything left. Nobody waits for the time limits then.
    for (const process of [...pool.state.processes]) process.end();
    await pool.close(true);
  });
  for (let i = 0; i < RUNS; i++) {
    start(i);
    if (random.below(2) === 0) await sleep(random.below(30));
    look();
  }
  // First they go on for as long as something happens. Then it is later than every limit: the wall limit, 30 seconds to
  // read and 10 to end. Whatever a process does, one that has a run is ended then. So each turn settles a run or hands
  // it on, at most three times.
  for (let turns = 0; open > 0; ) {
    const before = [open, counts.calls, pool.state.processes.size];
    await sleep(50);
    look();
    if (wrong.length > 0) return;
    if (!isDeepStrictEqual(before, [open, counts.calls, pool.state.processes.size])) continue;
    const later = performance.now() + 60_000;
    for (const process of [...pool.state.processes]) {
      if (!process.state.isReady || process.state.wasEnded) continue;
      process.check(later);
      process.check(later + 1000);
      if (process.idle) continue;
      if (++turns > 4 * RUNS) throw new Error(`${open} runs do not end`);
      if (!process.state.wasEnded) wrong.push("a process with a run goes on for ever");
    }
  }
  await Promise.all(results);
  await pool.close(false);
  if (({} as { polluted?: unknown }).polluted !== undefined) wrong.push("a prototype was changed");
  if (existsSync(notes)) wrong.push(...readFileSync(notes, "utf8").trimEnd().split("\n"));
}

test("a worker taken over reaches no other run, and none stays open", { timeout: 120_000 }, async (t) => {
  const { ISOTAPE_SEED } = process.env;
  const { count } = cases(12);
  const seen = watchSteps(t);
  const counts: Counts = { calls: 0, values: 0, ends: {} };
  for (let i = 0, seed = Number(ISOTAPE_SEED ?? 1); i < count; i++, seed++) {
    const stuck = setTimeout(() => t.diagnostic(`No end yet. To see it again: ISOTAPE_SEED=${seed}`), 20_000);
    // Those of `seen` too, so that a round ends with the first one.
    const { wrong } = seen;
    try {
      await play(t, seed, wrong, counts);
      assert.deepEqual([...new Set(wrong)].slice(0, 5), []);
    } catch (error) {
      throw new Error(`To see it again: ISOTAPE_SEED=${seed}`, { cause: error });
    } finally {
      clearTimeout(stuck);
    }
  }
  t.diagnostic(`${counts.calls} calls, ${counts.values} values, ${JSON.stringify(counts.ends)}`);
  assert.ok(counts.calls > count && counts.values > count);
});
