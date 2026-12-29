/**
 * Memory groups for worker processes, with real programs. They need a group that this process may divide, so without
 * `ISOTAPE_TEST_GROUPS=1` they do not run: crates/isotape-worker/tests/in-groups.sh says how.
 */
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, readFileSync, rmdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import test from "node:test";
import { memoryGroupPath } from "./processes.ts";

const MIB = 2 ** 20;
const time = { timeout: 60_000, skip: process.env.ISOTAPE_TEST_GROUPS !== "1" && "needs a group to divide" };
const index = JSON.stringify(new URL("../src/index.ts", import.meta.url).href);

test("the service check reads only the cgroup v2 path, including spaces", () => {
  assert.equal(memoryGroupPath("1:cpu:/x\n0::/a\n"), "/a");
  assert.equal(memoryGroupPath("0::/a b/leaf \n1:cpu:/x\n"), "/a b/leaf ");
  assert.equal(memoryGroupPath("0::/\n"), "/");
  assert.equal(memoryGroupPath("1:cpu:/x\n"), undefined);
  assert.equal(memoryGroupPath("0::/../outside\n"), undefined);
});

/** The groups of this process as it began: a service in it would be one that somebody else has laid out. */
function groupOf(name: string, mib: number): string {
  const own = memoryGroupPath(readFileSync("/proc/self/cgroup", "utf8"));
  assert.ok(own && own !== "/", "run in a subgroup of a delegated cgroup v2 group");
  const ground = join("/sys/fs/cgroup", dirname(own));
  writeFileSync(join(ground, "cgroup.subtree_control"), "+memory +pids");
  const group = join(ground, `case-${name}-${process.pid}`);
  mkdirSync(group);
  writeFileSync(join(group, "memory.max"), String(mib * MIB));
  writeFileSync(join(group, "memory.swap.max"), "0");
  return group;
}

/** Runs `script` as a service of its own in a group with so much memory. */
function serve(name: string, mib: number, script: string): { readonly stdout: string; readonly stderr: string } {
  const group = groupOf(name, mib);
  try {
    // As systemd marks a group that it hands down. Node has no call for it.
    const mark = 'import os, sys; os.setxattr(sys.argv[1], "user.delegate", b"1")';
    assert.equal(spawnSync("python3", ["-I", "-c", mark, group]).status, 0);
    const enter = 'echo 0 > "$0/cgroup.procs" && exec "$@"';
    const command = [process.execPath, "--input-type=module", "-e", script];
    const { stdout, stderr, signal, status } = spawnSync("/bin/sh", ["-c", enter, group, ...command], { encoding: "utf8", timeout: 50_000 });
    assert.equal(signal, null, `the service has ended: ${stderr}`);
    assert.equal(status, 0, stdout + stderr);
    return { stdout, stderr };
  } finally {
    for (const below of ["isotape-workers/common", "isotape-workers", "isotape-service", ""]) remove(join(group, below));
  }
}

/** The last process may still be leaving it. */
function remove(group: string): void {
  for (let i = 0; ; i++) {
    try {
      return rmdirSync(group);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "ENOENT") return;
      if (i > 400) throw error;
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10);
    }
  }
}

test("the memory groups example runs in a delegated group without withdrawing readiness", time, () => {
  const example = new URL("../examples/memory-groups.ts", import.meta.url);
  const { stdout, stderr } = serve("example", 700, `
    import { readFileSync } from "node:fs";
    import { memoryGroupPath } from ${JSON.stringify(new URL("./processes.ts", import.meta.url).href)};
    await import(${JSON.stringify(example.href)});
    console.log(memoryGroupPath(readFileSync("/proc/self/cgroup", "utf8")));
  `);
  assert.equal(stderr, "");
  assert.match(stdout, /^42\n.*\/isotape-service\n$/);
});

// A program meets the limit of its own, where an eighth of all is left. If the service takes a little more just then, isotape may come
// before Linux, for a process with more than half. In both cases it is this process and no other.
const alone = "It wanted more memory than one process may have here now, \\d+ MiB, and Linux ended it\\. No other process was ended";
const short = "Either the machine or its container was short of memory, or the workers exceeded their combined limit\\. The starter reported \\d+ MiB for this worker";
const itself = `isotape ended the worker process\\. (${alone}|${short})`;
/** Linux can also end a worker when the group fills. The signal alone does not tell us why. */
const anyOfAll = "The worker process ended with signal SIGKILL\\. Often the system does that because no memory is left";

/** What becomes of three runs that take all they can, and then of one of a neighbour that waits meanwhile. The service does `work` all the time. */
function besideOneThatFills(name: string, work: string): { readonly hostile: string[]; readonly neighbour: string } {
  const { stdout, stderr } = serve(name, 700, `
    const { Isotape } = await import(${index});
    const isotape = new Isotape({ memoryGroups: { keepForServiceMiB: 256 } });
    const begun = Promise.withResolvers();
    const answer = Promise.withResolvers();
    const host = { wait: () => (begun.resolve(), answer.promise) };
    const beside = isotape.run({ tenant: "neighbour", code: "export default async (_, host) => (await host.wait(), 1)", host });
    await begun.promise;
    const kept = Buffer.alloc(8 * 2 ** 20);
    const works = setInterval(() => ${work}, 1);
    const code = "export default () => Array.from({ length: 100 }, () => new Uint8Array(2 ** 24).fill(1)).length";
    const limits = { buffersMiB: 4000, cpuMs: 20_000, wallMs: 20_000 };
    for (let i = 0; i < 3; i++) {
      const { status, reason } = await isotape.run({ tenant: "hostile", code, limits });
      console.log(status, reason);
    }
    clearInterval(works);
    answer.resolve();
    const { status, reason } = await beside;
    console.log(status, reason ?? "");
    const next = await isotape.run({ tenant: "hostile", code: "export default x => x + 1", input: 41 });
    if (next.status !== "ok" || next.value !== 42) throw new Error(JSON.stringify(next));
    await isotape.close();
    console.log(process.constrainedMemory());
  `);
  const lines = stdout.trimEnd().split("\n");
  assert.equal(lines.length, 5, stdout + stderr);
  assert.equal(lines[4], String(700 * MIB));
  assert.equal(stderr, "");
  return { hostile: lines.slice(0, 3), neighbour: lines[3]!.trimEnd() };
}

test("a tenant that fills its process costs no other its run, and the service goes on", time, () => {
  const { hostile, neighbour } = besideOneThatFills("tenants", "kept.fill(1)");
  for (const line of hostile) assert.match(line, new RegExp(`^lost ${itself}`));
  assert.equal(neighbour, "ok");
});

// Garbage also needs room within the configured 256 MiB until V8 collects it.
test("a service that leaves much garbage goes on, and workers can also be lost to SIGKILL", time, () => {
  const { hostile, neighbour } = besideOneThatFills("garbage", "Buffer.alloc(8 * 2 ** 20, 1)");
  for (const line of hostile) assert.match(line, new RegExp(`^lost (${itself}|${anyOfAll})`));
  assert.match(neighbour, new RegExp(`^(ok|lost (${itself}|${anyOfAll}).*)$`));
});

test("a smaller worker budget can cost a run even with free memory, and restoring it lets the service go on", time, () => {
  const { stdout, stderr } = serve("resize", 700, `
    import { readFileSync, writeFileSync } from "node:fs";
    import { dirname, join } from "node:path";
    import { memoryGroupPath, until } from ${JSON.stringify(new URL("./processes.ts", import.meta.url).href)};
    const { Isotape } = await import(${index});
    const iso = new Isotape({ memoryGroups: { keepForServiceMiB: 400 }, keepReady: "nothing" });
    const answer = Promise.withResolvers();
    let group;
    const host = { resize() {
      const own = memoryGroupPath(readFileSync("/proc/self/cgroup", "utf8"));
      group = join("/sys/fs/cgroup", dirname(own));
      // Leave 24 MiB for workers while this one holds 32 MiB.
      writeFileSync(join(group, "memory.max"), String(424 * 2 ** 20));
      return answer.promise;
    }};
    const code = "export default async (_, host) => { const data = new Uint8Array(32 * 2 ** 20).fill(1); await host.resize(); return data[0]; }";
    const result = await iso.run({ tenant: "a", code, host });
    answer.resolve();
    console.log(result.status, result.reason);
    const budget = () => Number(readFileSync(join(group, "isotape-workers/memory.max")));
    await until(() => budget() === 24 * 2 ** 20);
    writeFileSync(join(group, "memory.max"), String(700 * 2 ** 20));
    await until(() => budget() === 300 * 2 ** 20);
    const next = await iso.run({ tenant: "a", code: "export default x => x + 1", input: 41 });
    console.log(next.status, next.value);
    await iso.close();
  `);
  assert.equal(stderr, "");
  const [lost, next] = stdout.trim().split("\n");
  assert.match(lost!, /^lost isotape ended the worker process\. Either the machine or its container was short of memory, or the workers exceeded their combined limit\. /);
  assert.match(lost!, /\d+ MiB.*outer limit.*keepForServiceMiB.*peak.*all workers/);
  assert.equal(next, "ok 42");
});

test("starters share one reserve until the last closes and report a different request", time, () => {
  for (const requested of [128, 320]) {
    const { stdout, stderr } = serve("agreement", 700, `
      import { readFileSync } from "node:fs";
      import { dirname, join } from "node:path";
      import { memoryGroupPath } from ${JSON.stringify(new URL("./processes.ts", import.meta.url).href)};
      const { Isotape } = await import(${index});
      const start = async keepForServiceMiB => {
        const iso = new Isotape({ memoryGroups: { keepForServiceMiB }, keepReady: "nothing" });
        const result = await iso.run({ tenant: "a", code: "export default 42" });
        if (result.status !== "ok") throw new Error(JSON.stringify(result));
        const path = memoryGroupPath(readFileSync("/proc/self/cgroup", "utf8"));
        console.log(Number(readFileSync(join("/sys/fs/cgroup", dirname(path), "isotape-workers/memory.max"))) / 2 ** 20);
        return iso;
      };
      const first = await start(256);
      const second = await start(256);
      await first.close();
      const joining = await start(${requested});
      await second.close();
      await joining.close();
      await (await start(${requested})).close();
    `);
    assert.deepEqual(stdout.trim().split("\n").map(Number), [444, 444, 444, 700 - requested]);
    assert.equal(stderr.split("ISOTAPE_NO_MEMORY_GROUPS").length, 2, stderr);
    assert.match(stderr, new RegExp("keepForServiceMiB.*" + requested + ".*256.*same"));
  }
});

test("a reserve that leaves too little room warns even if a worker cannot start", time, () => {
  const { stderr } = serve("floor", 700, `
    const { Isotape } = await import(${index});
    const iso = new Isotape({ memoryGroups: { keepForServiceMiB: 700 }, keepReady: "nothing" });
    try {
      await iso.run({ tenant: "a", code: "export default 42" });
    } catch (error) {
      if (error.code !== "ISOTAPE_WORKER_START_FAILED") throw error;
    } finally {
      await iso.close();
    }
  `);
  assert.match(stderr, /ISOTAPE_NO_MEMORY_GROUPS.*keepForServiceMiB.*8 MiB.*Raise the outer memory limit/);
});
