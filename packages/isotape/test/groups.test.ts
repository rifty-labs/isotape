/**
 * Memory groups for worker processes, with real programs. They need a group that this process may divide, so without
 * `ISOTAPE_TEST_GROUPS=1` they do not run: crates/isotape-worker/tests/in-groups.sh says how.
 */
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, readFileSync, rmdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import test from "node:test";

const MIB = 2 ** 20;
const time = { timeout: 60_000, skip: process.env.ISOTAPE_TEST_GROUPS !== "1" && "needs a group to divide" };
const index = JSON.stringify(new URL("../src/index.ts", import.meta.url).href);

/** The groups of this process as it began: a service in it would be one that somebody else has laid out. */
function groupOf(name: string, mib: number): string {
  const own = join("/sys/fs/cgroup", readFileSync("/proc/self/cgroup", "utf8").trim().replace("0::", ""));
  const ground = dirname(own);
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
    const { stdout, stderr, signal } = spawnSync("/bin/sh", ["-c", enter, group, ...command], { encoding: "utf8", timeout: 50_000 });
    assert.equal(signal, null, `the service has ended: ${stderr}`);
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

test("a tenant that fills its process costs no other its run, and the service goes on", time, () => {
  const { stdout, stderr } = serve("tenants", 700, `
    const { Isotape } = await import(${index});
    const isotape = new Isotape();
    const begun = Promise.withResolvers();
    const answer = Promise.withResolvers();
    const host = { wait: () => (begun.resolve(), answer.promise) };
    const beside = isotape.run({ tenant: "neighbour", code: "export default async (_, host) => (await host.wait(), 1)", host });
    await begun.promise;
    // It works all the time, in memory that it keeps. One that leaves garbage may take more between two looks than is kept for it: 8 MiB
    // each millisecond are more than 100 MiB before V8 collects them. What happens then is in docs/memory.md, and it is not always the same.
    const memory = Buffer.alloc(8 * 2 ** 20);
    const works = setInterval(() => memory.fill(1), 1);
    const code = "export default () => Array.from({ length: 100 }, () => new Uint8Array(2 ** 24).fill(1)).length";
    const limits = { buffersMiB: 4000, cpuMs: 20_000, wallMs: 20_000 };
    for (let i = 0; i < 3; i++) {
      const { status, reason } = await isotape.run({ tenant: "hostile", code, limits });
      console.log(status, reason);
    }
    clearInterval(works);
    answer.resolve();
    console.log((await beside).status);
    await isotape.close();
    console.log(process.constrainedMemory());
  `);
  const lines = stdout.trimEnd().split("\n");
  assert.equal(lines.length, 5, stdout + stderr);
  // It meets the limit of its own, where an eighth of all is left. If the service takes a little more just then, isotape may come before
  // Linux, for a process with more than half. In both cases it is this process and no other.
  const alone = "It wanted more memory than one process may have here now, \\d+ MiB, and Linux ended it\\. No other process was ended";
  const short = "The machine or its container is short of memory, and Linux counts \\d+ MiB for this process";
  for (const line of lines.slice(0, 3)) {
    assert.match(line, new RegExp(`^lost isotape ended the worker process\\. (${alone}|${short})`));
  }
  assert.deepEqual(lines.slice(3), ["ok", String(700 * MIB)]);
  assert.equal(stderr, "");
});
