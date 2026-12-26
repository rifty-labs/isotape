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

/** A service of its own, because nobody can take back a nice value that was raised. It looks while its programs run. */
function look(own: number): { starter: Thread[]; workers: Thread[][]; stderr: string } {
  const url = (name: string) => JSON.stringify(new URL(name, import.meta.url).href);
  const service = `
    import { setPriority } from "node:os";
    setPriority(${own});
    const { Isotape } = await import(${url("../src/index.ts")});
    const { niceValues, starters, workers } = await import(${url("./processes.ts")});
    const isotape = new Isotape({ keepReady: "nothing" });
    const seen = [];
    // Garbage, so that V8's own threads have work.
    const code = "export default async (_, { look }) => { for (let i = 0; i < 300; i++) new Array(10_000).fill({}); await look(); }";
    for (let i = 0; i < 3; i++) {
      const { status } = await isotape.run({ tenant: "a", code, host: { look: () => void seen.push(niceValues(workers()[0])) } });
      if (status !== "ok") throw new Error(status);
    }
    console.log(JSON.stringify({ starter: niceValues(starters()[0]), workers: seen }));
    await isotape.close();
  `;
  const { stdout, stderr } = spawnSync(process.execPath, ["--input-type=module", "-e", service], { encoding: "utf8" });
  assert.notEqual(stdout, "", stderr);
  return { ...JSON.parse(stdout), stderr };
}

/** Of these there is one or more in each worker, and they work for programs. All others hold programs to their limits. */
const FOR_PROGRAMS = ["isotape-run", "V8 DefaultWorke"];

// This process may itself have been given a higher one.
const usual = getPriority();
for (const [own, theirs] of [[usual, Math.min(usual + 5, 19)], [Math.max(usual, 10), Math.min(Math.max(usual, 10) + 5, 19)], [19, 19]] as const) {
  test(`programs have their turn after a service with the nice value ${own}, and what holds them to their limits does not`, onLinux, () => {
    const { starter, workers, stderr } = look(own);
    assert.deepEqual(new Set(starter.map(({ nice }) => nice)), new Set([own]));
    for (const threads of workers) {
      const names = new Set(threads.map(({ name }) => name));
      // The first is the one that reads what the service says.
      for (const name of ["isotape-worker", "isotape-watch", "isotape-pages", "isotape-lost", "isotape-write", "isotape-late", "isotape-leave", ...FOR_PROGRAMS]) {
        assert.ok(names.has(name), `${name} is not among ${[...names]}`);
      }
      const wrong = threads.filter(({ name, nice }) => nice !== (FOR_PROGRAMS.includes(name) ? theirs : own));
      assert.deepEqual(wrong, []);
    }
    // One thread had more than one of these runs, and is as it was.
    const ids = workers.map((threads) => threads.filter(({ name }) => name === "isotape-run").map(({ thread }) => thread));
    assert.ok(ids[2]!.some((id) => ids[0]!.includes(id)), JSON.stringify(ids));
    assert.doesNotMatch(stderr, /ISOTAPE_NO_PRIORITY/);
  });
}
