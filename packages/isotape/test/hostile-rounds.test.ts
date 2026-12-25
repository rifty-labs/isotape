/**
 * Many runs of several tenants, each tenant with a worker process that a program has taken over. Such a process says
 * what it likes about its own runs. It must not reach anybody else's, nor what the service holds, nor its end.
 */
import assert from "node:assert/strict";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test, type TestContext } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { isDeepStrictEqual } from "node:util";
import { ErrorForGuest, IsotapeError, type HostContext, type RunResult } from "isotape";
import { workerBinary } from "../src/binary.ts";
import { Note } from "../src/end.ts";
import { readPoolOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import type { WorkerProcess } from "../src/process.ts";
import { writeValue } from "../src/protocol/value.ts";
import { HEADER_BYTES, Writer } from "../src/protocol/wire.ts";
import { Starter } from "../src/starter.ts";
import { watchSteps } from "./holds.ts";
import { cases, limit, pattern, patternOf, Random } from "./protocol/random.ts";

const RUNS = 60;
const LARGE = 1 << 20;
const HOST_CALLS = 4;

const folder = mkdtempSync(join(tmpdir(), "isotape-"));
after(() => rmSync(folder, { recursive: true }));

function worker(seed: number): string {
  const file = join(folder, `worker-${seed}`);
  const program = join(import.meta.dirname, "hostile-worker.ts");
  // The process starts with an empty environment, so nothing can look for `node`.
  writeFileSync(file, `#!/bin/sh\nexec '${process.execPath}' '${program}' ${seed}\n`);
  chmodSync(file, 0o755);
  return file;
}

interface Counts {
  calls: number;
  values: number;
  readonly ends: Record<string, number>;
}

/** To compare values: for `isDeepStrictEqual` two invalid dates differ in Node 24.14.1, but not in 24.16.0. */
function bytesOf(value: unknown): Buffer {
  const writer = new Writer();
  writer.begin();
  writeValue(writer, value, () => undefined);
  return writer.finish().subarray(HEADER_BYTES);
}

interface FromWorker {
  readonly token: string;
  readonly seed: number;
  /** The place of the function it calls. */
  readonly fn?: number;
  readonly any: unknown;
  readonly length: number;
  readonly large: Uint8Array;
}

/** What the worker made with `valueOf` for this run, or what is wrong with it. */
function check(value: unknown, token: string): string | undefined {
  const { token: of, seed, any, length, large } = value as FromWorker;
  if (of !== token) return `${token} gets what is for ${of}`;
  if (!bytesOf(any).equals(bytesOf(new Random(seed).value(3)))) return `${token} gets a value that was changed`;
  if (Buffer.compare(large, pattern(length)) !== 0) return `${token} gets bytes that were changed`;
  return undefined;
}

async function play(t: TestContext, seed: number, wrong: string[], counts: Counts): Promise<void> {
  const random = new Random(seed);
  const pool = new Pool(readPoolOptions({
    maxProcesses: 1 + random.below(4),
    maxRuns: 1 + random.below(10),
    maxRunsPerTenant: 1 + random.below(5),
    idleProcessMs: random.pick([0, 50, 60_000]),
  }), new Starter(workerBinary(), worker(seed)));
  const largeTexts = random.pick([2, 6]);
  const results: Promise<void>[] = [];
  let open = 0;

  const start = (i: number) => {
    const tenant = `tenant ${random.below(4)}`;
    const token = `${tenant}, run ${i}`;
    // Its own, so that those of another run show.
    const large = patternOf(token, LARGE);
    const controller = new AbortController();
    let [calls, atWork] = [0, 0];
    const host = (fn: number) => async (value: unknown, context: HostContext): Promise<unknown> => {
      calls++;
      counts.calls++;
      if (context.tenant !== tenant) wrong.push(`${token} is called in the name of ${context.tenant}`);
      const { token: of, seed, fn: named } = value as FromWorker;
      if (named !== fn) wrong.push(`${token}: function ${named} is called, and ${fn} runs`);
      const run = [...pool.state.runs].find((run) => run.request === request);
      if (run === undefined || run.settled) wrong.push(`${token} is called after its end`);
      else if (of === "a guess") {
        // The worker may guess the number of its next run. It must not be believed before it has that run.
        if (run.start?.sent !== true) wrong.push(`${token} is called before it was sent`);
      } else {
        const problem = check(value, token);
        if (problem !== undefined) wrong.push(`a call: ${problem}`);
      }
      if (++atWork > HOST_CALLS) wrong.push(`${token} has more than \`hostCalls\` calls at work`);
      try {
        if (random.below(2) === 0) await sleep(random.pick([1, 5, 50]));
        switch (random.below(12)) {
          case 0:
            throw new ErrorForGuest(token, { code: seed });
          case 1:
            throw new Error(`${token}, ${["one", "two"][fn]}`);
          case 2:
            return { token, seed, large };
          case 3:
            return () => {};
          default:
            return { token, seed };
        }
      } finally {
        atWork--;
      }
    };
    // Three programs for each tenant, and now and then a large one of its own.
    const begins = `// ${tenant}, program ${random.below(largeTexts) === 0 ? token : random.below(3)};`;
    const request = readRunOptions({
      tenant,
      code: begins.includes(token) ? begins.padEnd(3 << 20, "x") : begins,
      input: { token, begins, large: random.below(3) === 0 ? large : undefined },
      host: { one: host(0), two: host(1) },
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
      if (result.status === "error") {
        const { name, message, stack, code } = result.error;
        const isRight = isDeepStrictEqual([name, message, stack, code], ["Error", token, `at ${token}`, token]);
        if (!isRight) wrong.push(`${token} gets the error ${name}: ${message}, ${code}, ${stack}`);
      }
      if (result.status === "cancelled" && !controller.signal.aborted) wrong.push(`${token} was not cancelled by anybody`);
      if (result.status === "lost") {
        // What isotape says, and behind it the line of the worker, which may be as long as docs/api.md says for `reason`.
        const [, ours = "", its = ""] = /^(.*?)(?: Its last line: (.*))?$/s.exec(result.reason)!;
        const isRight = /^[\x20-\x7e]{1,500}$/.test(ours) && /^[\x20-\x7e]{0,300}$/.test(its);
        if (!isRight) wrong.push(`${token}: odd reason: ${JSON.stringify(result.reason.slice(0, 2000))}`);
      }
      // Its first call may have come too late, if it was cancelled.
      const noneCame = calls === 0 && !controller.signal.aborted;
      if (noneCame && (result.callsNotSent ?? 0) > 0) wrong.push(`${token} left calls unsent, and sent none`);
      const { stdout, stderr } = result.output;
      const hasOutput = result.status !== "lost" && result.status !== "cancelled";
      if ((hasOutput || stdout + stderr !== "") && !(stdout === `${token} out` && stderr === `${token} err`)) {
        wrong.push(`${token} gets the output ${stdout}, ${stderr}`);
      }
      for (const { name, error } of result.hostErrors) {
        const { message } = error as Error;
        // The other kind: it returned a function, which cannot cross.
        const isRight = error instanceof IsotapeError ? message.includes(`"${name}"`) : message === `${token}, ${name}`;
        if (!isRight) wrong.push(`${token} gets the host error of ${name}: ${message}`);
      }
    };
    const refused = (error: unknown) => {
      settled(error instanceof IsotapeError ? error.code : "other");
      if (!(error instanceof IsotapeError)) wrong.push(`${token} is rejected with ${error}`);
      // The caller may run it again.
      if (calls > 0) wrong.push(`${token} is told that nothing ran, after a call`);
    };
    open++;
    results.push(pool.run(request).then(ended, refused).catch((error) => void wrong.push(`${token}: ${error}`)));
    if (random.below(4) === 0) setTimeout(() => controller.abort(), random.below(200));
  };

  t.after(async () => {
    // Only after a failure is anything left. Nobody waits for the time limits then.
    for (const process of [...pool.state.processes]) process.end();
    await pool.close(true);
  }, { timeout: 20_000 });
  for (let i = 0; i < RUNS; i++) {
    start(i);
    if (random.below(2) === 0) await sleep(random.below(30));
  }
  // First they go on for as long as something happens. Then it is later than every limit: the wall limit, 30 seconds to
  // read and 10 to end. Whatever a process does, one that has a run is ended then, also a run that is over and whose
  // answers it does not read. So each turn frees the place of a run or hands it on, at most three times.
  const isBusy = () => [...pool.state.processes].some(({ idle }) => !idle);
  for (let turns = 0; open > 0 || isBusy(); ) {
    t.signal.throwIfAborted();
    const before = [open, counts.calls, pool.state.processes.size];
    await sleep(50);
    if (wrong.length > 0) return;
    if (!isDeepStrictEqual(before, [open, counts.calls, pool.state.processes.size])) continue;
    // One with a program that did not stop has an end too: until then that program has a place of its tenant.
    const isDone = ({ idle, isReady, state }: WorkerProcess) => idle && isReady && !state.wasEnded && state.staying.size === 0;
    if (open > 0 && [...pool.state.processes].every(isDone)) throw new Error(`${open} runs do not end, and no process has them`);
    const later = performance.now() + 60_000;
    for (const process of [...pool.state.processes]) {
      if (!process.isReady || process.state.wasEnded) continue;
      process.check(later);
      process.check(later + 1000);
      if (process.idle) continue;
      if (++turns > 4 * RUNS) throw new Error(`${open} runs do not end`);
      if (!process.state.wasEnded) wrong.push("a process with a run goes on for ever");
    }
  }
  await Promise.all(results);
  await pool.close(false);
}

// Nearly all of its work is done in the workers. Each is a Node of its own, and most runs cost one. It takes up to 95
// seconds in CI. The limit is for a hang.
test("a worker taken over reaches no other run, and none stays open", limit(300_000), async (t) => {
  const { ISOTAPE_SEED } = process.env;
  const { count } = cases(12);
  const seen = watchSteps(t);
  const counts: Counts = { calls: 0, values: 0, ends: {} };
  // What the workers found wrong.
  const { add } = Note.prototype;
  const unfinished = new WeakMap<Note, string>();
  t.mock.method(Note.prototype, "add", function (this: Note, chunk: Buffer) {
    const lines = ((unfinished.get(this) ?? "") + chunk).split("\n");
    unfinished.set(this, lines.pop()!);
    for (const line of lines) if (line.includes("WRONG: ")) seen.wrong.push(line);
    return add.call(this, chunk);
  });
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
  // Else nobody looked whether such places are kept.
  t.diagnostic(`${seen.kept} looks at places of programs that go on`);
  if (process.platform === "linux") assert.ok(seen.kept > count);
});
