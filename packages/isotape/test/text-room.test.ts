/** What the service itself keeps of source texts, in all its processes: docs/api.md, "Placement". Counts, on real workers. */
import assert from "node:assert/strict";
import { test, type TestContext } from "node:test";
import * as v8 from "node:v8";
import { Isotape, type IsotapeOptions } from "isotape";
import { workerBinary } from "../src/binary.ts";
import { readPoolOptions, readRunOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import type { Text } from "../src/process.ts";
import { Session } from "../src/protocol/index.ts";
import { Starter } from "../src/starter.ts";
import { TextRoom, textRoom } from "../src/text-room.ts";
import { watchSteps } from "./holds.ts";

const time = { timeout: 120_000 };
const KIB = 1024;

/** Pools whose service has so much room, and the texts that a run has sent. */
function withRoom(t: TestContext, most: number, ...all: IsotapeOptions[]) {
  const room = new TextRoom(most);
  const seen = watchSteps(t);
  const pools = all.map((options) => {
    const read = readPoolOptions({ keepReady: "nothing", idleProcessMs: 60_000, ...options });
    return new Pool({ ...read, textRoom: room }, new Starter(workerBinary()));
  });
  t.after(async () => {
    await Promise.all(pools.map((pool) => pool.close(true)));
    assert.deepEqual(seen.wrong, []);
    const { bytes, shares, heap } = room.state;
    assert.deepEqual([bytes, shares.size, heap.length], [0, 0, 0], "the room still has something of processes that are gone");
  });
  const { loadText } = Session.prototype;
  let sent = 0;
  t.mock.method(Session.prototype, "loadText", function (this: Session, id: number, source: string) {
    sent++;
    return loadText.call(this, id, source);
  });
  /** How many texts it had to send. */
  const run = async (tenant: string, code: string, pool = pools[0]!) => {
    const before = sent;
    assert.equal((await pool.run(readRunOptions({ tenant, code }))).status, "ok");
    return sent - before;
  };
  return { room, pools, run };
}

const program = (name: number | string, letters: number, letter = "x") => `export default "${name}"; //${letter.repeat(letters)}`;

test("a tenant with ever new small texts pushes out its own, and not those of another", time, async (t) => {
  // Of 5 KiB each with the 4 on top: 200 of them. Each tenant has a process, and is far below what that keeps.
  const { run } = withRoom(t, 1000 * KIB, {});
  const quiet = Array.from({ length: 20 }, (_, i) => program(i, 900));
  for (const code of quiet) assert.equal(await run("quiet", code), 1);
  for (let i = 0; i < 400; i++) assert.equal(await run("busy", program(`new ${i}`, 900)), 1);
  for (const code of quiet) assert.equal(await run("quiet", code), 0);
  // Its last ones stay, and its first ones went.
  assert.equal(await run("busy", program("new 399", 900)), 0);
  assert.equal(await run("busy", program("new 0", 900)), 1);
});

test("a tenant with ever new large texts pushes out its own, and not those of another", time, async (t) => {
  const { run } = withRoom(t, 1000 * KIB, {});
  const quiet = program("quiet", 300 * KIB);
  assert.equal(await run("quiet", quiet), 1);
  for (let i = 0; i < 10; i++) assert.equal(await run("busy", program(i, 300 * KIB)), 1);
  assert.equal(await run("quiet", quiet), 0);
  assert.equal(await run("busy", program(9, 300 * KIB)), 0);
  assert.equal(await run("busy", program(7, 300 * KIB)), 1);
});

test("the room is one for all processes, also for those of another `Isotape`", time, async (t) => {
  const { room, pools, run } = withRoom(t, 1000 * KIB, {}, { placement: "shared-process" });
  const code = program("all", 180 * KIB);
  // Each has a process of its own with one text, and there is room for five.
  for (let i = 0; i < 5; i++) assert.equal(await run(`tenant ${i}`, code), 1);
  for (let i = 0; i < 5; i++) assert.equal(await run(`tenant ${i}`, code), 0);
  for (let i = 5; i < 8; i++) assert.equal(await run(`tenant ${i}`, code, pools[1]), 1);
  assert.equal([...room.state.shares.values()].filter(({ bytes }) => bytes > 0).length, 5);
  // Each that is sent again may push out one more.
  let again = 0;
  for (let i = 0; i < 8; i++) again += await run(`tenant ${i}`, code, pools[i < 5 ? 0 : 1]);
  assert.ok(again >= 3, `${again} were sent again`);
});

test("a text that takes two bytes a character counts so", time, async (t) => {
  const { run } = withRoom(t, 1000 * KIB, {});
  // Two of one byte a character have room, and of two bytes only one.
  for (const [letter, again] of [["x", 0], ["я", 1]] as const) {
    const codes = [1, 2].map((name) => program(name, 300 * KIB, letter));
    for (const code of codes) assert.equal(await run(letter, code), 1);
    assert.equal(await run(letter, codes[0]!), again, letter);
  }
});

test("a text cut out of one with wider characters is kept with one byte a character, as it is counted", time, async (t) => {
  const { room, run } = withRoom(t, 1000 * KIB, {});
  const code = `я${program("cut", 300 * KIB)}`.slice(1);
  assert.equal(v8.isStringOneByteRepresentation(code), false);
  assert.equal(await run("a", code), 1);
  const [text] = room.state.shares.get("a")!.texts.keys();
  assert.equal(text!.source, code);
  assert.equal(v8.isStringOneByteRepresentation(text!.source), true);
  assert.equal(await run("a", code), 0);
});

test("a text that is larger than the room is sent for each run, and pushes out nobody's", time, async (t) => {
  const { run } = withRoom(t, 1000 * KIB, {});
  const small = program("small", 100);
  assert.equal(await run("a", small), 1);
  for (let i = 0; i < 3; i++) assert.equal(await run("b", program("large", 1000 * KIB)), 1);
  assert.equal(await run("a", small), 0);
});

test("all of `Isotape` in a thread share one room, an eighth of what Node lets its heap have", async (t) => {
  assert.equal(textRoom.most, v8.getHeapStatistics().heap_size_limit / 8);
  const before = textRoom.state.bytes;
  const all = [new Isotape(), new Isotape()];
  t.after(() => Promise.all(all.map((isotape) => isotape.close())));
  for (const isotape of all) await isotape.run({ tenant: "a", code: "export default 1" });
  assert.equal(textRoom.state.shares.get("a")!.processes, 2);
  assert.ok(textRoom.state.bytes > before);
  await Promise.all(all.map((isotape) => isotape.close()));
  assert.deepEqual([textRoom.state.bytes, textRoom.state.shares.size], [before, 0]);
});

test("whoever has the most gives way first, whatever came before", () => {
  // Numbers of a fixed series, so that a failure can be repeated.
  let seed = 345;
  const upTo = (most: number) => (seed = (seed * 48_271) % 2_147_483_647) % most;
  const room = new TextRoom(100_000);
  const shares = Array.from({ length: 50 }, (_, i) => room.join(`tenant ${i}`));
  let dropped = 0;
  for (let i = 0; i < 20_000; i++) {
    const share = shares[upTo(50)]!;
    const [first] = share.texts.keys();
    if (first !== undefined && upTo(3) === 0) room.take(share, first);
    const drop = (text: Text) => {
      dropped++;
      const most = Math.max(...shares.map(({ bytes }) => bytes));
      const owner = shares.find(({ texts }) => texts.has(text))!;
      assert.equal(owner.bytes, most);
      assert.equal([...owner.texts.keys()][0], text);
      room.take(owner, text);
    };
    room.keep(share, { size: 1 + upTo(2000) } as Text, { drop });
    room.makeRoom();
    assert.ok(room.state.bytes <= 100_000);
    if (upTo(20) > 0) continue;
    const at = upTo(50);
    for (const text of [...shares[at]!.texts.keys()]) room.take(shares[at]!, text);
    room.leave(shares[at]!);
    shares[at] = room.join(`tenant ${50 + i}`);
  }
  assert.ok(dropped > 1000, `${dropped}`);
});
