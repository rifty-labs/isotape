// Whose turn it is on a processor. By what the system says of each thread, and never by time.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { getPriority } from "node:os";
import { test } from "node:test";

const onLinux = { timeout: 30_000, skip: process.platform !== "linux" && "only on Linux a thread has a nice value of its own" };

interface Thread {
  name: string;
  thread: number;
  nice: number;
}

/** Of these there is one or more in each worker, and they work for programs. All others hold programs to their limits. */
const FOR_PROGRAMS = ["isotape-run", "V8 DefaultWorke"];
/** The first is the one that reads what the service says. */
const ALL = ["isotape-worker", "isotape-watch", "isotape-pages", "isotape-lost", "isotape-write", "isotape-late", "isotape-leave", ...FOR_PROGRAMS];

const RUNS = 6;

/**
 * A service of its own, because nobody can take back a nice value that was raised. It looks while its programs run. A thread
 * that has just started has the name and the value of another one for a moment, so it looks until all
 * are there with the value they should have, or for 5 seconds.
 */
function look(own: number, theirs: number): { starter: Thread[]; workers: Thread[][]; stderr: string } {
  const url = (name: string) => JSON.stringify(new URL(name, import.meta.url).href);
  const service = `
    import { setPriority } from "node:os";
    setPriority(${own});
    const { Isotape } = await import(${url("../src/index.ts")});
    const { niceValues, starters, until, workers } = await import(${url("./processes.ts")});
    const isotape = new Isotape({ keepReady: "nothing" });
    const seen = [];
    const look = async () => {
      let threads;
      const isRight = ({ name, nice }) => nice === (${JSON.stringify(FOR_PROGRAMS)}.includes(name) ? ${theirs} : ${own});
      const areAll = () => ${JSON.stringify(ALL)}.every((name) => threads.some((thread) => thread.name === name));
      const over = performance.now() + 5_000;
      await until(() => ((threads = niceValues(workers()[0])).every(isRight) && areAll()) || performance.now() > over);
      seen.push(threads);
    };
    // Garbage, so that V8's own threads have work.
    const code = "export default async (_, { look }) => { for (let i = 0; i < 300; i++) new Array(10_000).fill({}); await look(); }";
    for (let i = 0; i < ${RUNS}; i++) {
      const { status } = await isotape.run({ tenant: "a", code, host: { look } });
      if (status !== "ok") throw new Error(status);
    }
    console.log(JSON.stringify({ starter: niceValues(starters()[0]), workers: seen }));
    await isotape.close();
  `;
  const { status, stdout, stderr } = spawnSync(process.execPath, ["--input-type=module", "-e", service], { encoding: "utf8" });
  assert.equal(status, 0, stderr);
  return { ...JSON.parse(stdout), stderr };
}

// This process may itself have been given a higher one.
const usual = getPriority();
for (const own of new Set([usual, Math.max(usual, 10), 19])) {
  const theirs = Math.min(own + 5, 19);
  test(`programs have their turn after a service with the nice value ${own}, and what holds them to their limits does not`, onLinux, () => {
    const { starter, workers, stderr } = look(own, theirs);
    assert.deepEqual(new Set(starter.map(({ nice }) => nice)), new Set([own]));
    for (const threads of workers) {
      const names = new Set(threads.map(({ name }) => name));
      for (const name of ALL) {
        assert.ok(names.has(name), `${name} is not among ${[...names]}`);
      }
      const wrong = threads.filter(({ name, nice }) => nice !== (FOR_PROGRAMS.includes(name) ? theirs : own));
      assert.deepEqual(wrong, []);
    }
    // They stay, so if there are fewer than there were runs, one had more than one run, and is as it was.
    const forRuns = workers.at(-1)!.filter(({ name }) => name === "isotape-run");
    assert.ok(forRuns.length < RUNS, JSON.stringify(forRuns));
    assert.doesNotMatch(stderr, /ISOTAPE_NO_PRIORITY/);
  });
}
