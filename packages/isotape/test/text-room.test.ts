/** What the service itself keeps of source texts, in all its processes: docs/memory.md, "How much room is there for source texts?" Counts, on real workers. */
import assert from "node:assert/strict";
import { createHook } from "node:async_hooks";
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

const time = { timeout: 30_000 };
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
    const { bytes, shares, large, texts } = room.state;
    assert.deepEqual([bytes, shares.size, large.size, texts.size], [0, 0, 0, 0], "the room still has something of processes that are gone");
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

// docs/memory.md, the ⚠️ under "How much room is there for source texts?": a tenant with ever new texts takes from the others
// until it has as much as the one with the most, half of the room at most, and an eighth only if nobody had more than that.
// The test after this one has the text more that it can be.
for (const [others, eighths, share] of [
  [{ a: 6, b: 6, c: 4 }, 2, "two eighths"],
  [{ a: 16 }, 4, "half"],
  [{ a: 2, b: 2, c: 2, e: 2, f: 2, g: 2, h: 2, i: 2 }, 1, "an eighth"],
] as const) {
  test(`a new tenant takes ${share} of a full room from tenants with ${JSON.stringify(others)} texts`, time, async (t) => {
    // Each text counts its letters, 4 KiB and a frame of less than 512 bytes: 16 have room, and not 17. An eighth is 2 and a bit.
    const letters = 96 * KIB;
    const { room, run } = withRoom(t, 16 * (letters + 4 * KIB) + 8 * KIB, {});
    for (const [tenant, texts] of Object.entries(others)) for (let i = 0; i < texts; i++) assert.equal(await run(tenant, program(i + 10, letters)), 1);
    const textsOf = (tenant: string) => room.state.shares.get(tenant)?.texts.size ?? 0;
    const left = () => Object.keys(others).map(textsOf);
    assert.equal(left().reduce((all, texts) => all + texts), 16, "the room is not full");
    for (let i = 0; i < 12; i++) assert.equal(await run("new", program(i + 10, letters)), 1);
    const taken = 16 - left().reduce((all, texts) => all + texts);
    assert.ok(taken <= 8, `${taken} of 16 were taken from the others`);
    assert.equal(taken, 2 * eighths);
    assert.equal(textsOf("new"), eighths === 1 ? 2 : Math.max(...left()));
  });
}

// In KiB, of a room of 1000. Each text counts 4 more, and a frame of less than half of one.
for (const { share, most, others, letters, left } of [
  { share: "half", most: 500, others: [["a", 600], ["a", 300]], letters: 96, left: 1 },
  { share: "an eighth", most: 125, others: Array.from({ length: 9 }, (_, i) => [`${i}`, 106] as const), letters: 11, left: 7 },
] as const) {
  test(`texts leave whole, so a new tenant takes more than ${share} of the room from others, by less than one text`, time, async (t) => {
    const { room, run } = withRoom(t, 1000 * KIB, {});
    for (const [i, [tenant, size]] of others.entries()) assert.equal(await run(tenant, program(i, size * KIB)), 1);
    const ofOthers = () => [...room.state.texts.values()].filter(({ tenant }) => tenant.name !== "new");
    const bytes = () => ofOthers().reduce((all, { size }) => all + size, 0);
    const before = bytes();
    const largest = Math.max(...ofOthers().map(({ size }) => size));
    for (let i = 0; i < 20; i++) assert.equal(await run("new", program(i, letters * KIB)), 1);
    assert.equal(ofOthers().length, left);
    const taken = before - bytes();
    assert.ok(taken > most * KIB && taken < most * KIB + largest, `${taken} were taken from the others`);
  });
}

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
  // What a text counts for on top of its size must not hide what it takes, however short it is and however long the name.
  for (const [tenant, letters] of [["a", 200 * KIB], ["b".repeat(1000), 200 * KIB], ["c", 3000]] as const) {
    const code = `я${program("cut", letters)}`.slice(1);
    assert.equal(v8.isStringOneByteRepresentation(code), false);
    assert.equal(await run(tenant, code), 1);
    const [text] = room.state.shares.get(tenant)!.texts.values();
    assert.equal(text!.source, code);
    assert.equal(v8.isStringOneByteRepresentation(text!.source), true);
    assert.equal(await run(tenant, code), 0);
  }
});

for (const [what, over] of [
  ["a new module", { code: program("first", 700 * KIB), modules: { m: "export {}" } }],
  ["other code", { code: program("second", 100) }],
] as const) {
  test(`a run with ${what} starts whole, also if another \`Isotape\` needs room in the middle of it`, time, async (t) => {
    const { room, pools, run } = withRoom(t, 1000 * KIB, {}, {});
    const [one, other] = pools as [Pool, Pool];
    assert.equal(await run("a", program("first", 700 * KIB)), 1);
    // It waits for its process. Once it is cancelled its text counts, and that of `a` has to leave.
    const waits = new AbortController();
    const cancelled = other.run(readRunOptions({ tenant: "b", code: program("other", 400 * KIB), signal: waits.signal }));
    let isInside = false;
    let nested: Promise<unknown> | undefined;
    // Node calls this in the middle of a write.
    const hook = createHook({
      init(_, type) {
        if (type !== "TickObject" || isInside) return;
        isInside = true;
        // This start is over before the one around it.
        nested = other.run(readRunOptions({ tenant: "c", code: "export default 1" }));
        waits.abort();
      },
    }).enable();
    const result = one.run(readRunOptions({ tenant: "a", ...over }));
    hook.disable();
    assert.ok(isInside, "nothing was written in the middle of the start");
    assert.equal((await result).status, "ok");
    assert.equal((await cancelled).status, "cancelled");
    assert.equal(((await nested) as { status: string }).status, "ok");
    assert.ok(room.state.bytes <= room.most);
    assert.equal(await run("a", program("third", 100)), 1);
  });
}

test("the room is kept to also after a start that failed", time, async (t) => {
  const { room, pools, run } = withRoom(t, 1000 * KIB, {});
  assert.equal(await run("a", program("first", 100)), 1);
  const { start } = Session.prototype;
  const failing = t.mock.method(Session.prototype, "start", () => {
    throw new Error("too large");
  });
  await assert.rejects(pools[0]!.run(readRunOptions({ tenant: "a", code: program("refused", 100) })), { code: "ISOTAPE_VALUE_CANNOT_CROSS" });
  failing.mock.mockImplementation(start as never);
  for (let i = 0; i < 5; i++) assert.equal(await run("b", program(i, 300 * KIB)), 1);
  assert.ok(room.state.bytes <= room.most, `${room.state.bytes}`);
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

test("one customer who fills the room under many names does not make an active neighbour send its text at every run", time, async (t) => {
  const { room, run } = withRoom(t, 1000 * KIB, { placement: "shared-process", maxProcesses: 1 });
  // Little under each name, and together more than there is room for. The neighbour has more than any of them.
  for (let i = 0; i < 300; i++) assert.equal(await run(`name ${i}`, "export default 1"), 1);
  assert.ok(room.state.bytes > 990 * KIB, "the room is not full");
  const code = program("neighbour", 50 * KIB);
  assert.equal(await run("neighbour", code), 1);
  for (let i = 0; i < 10; i++) assert.equal(await run("neighbour", code), 0);
  // Nor if the customer goes on, as long as it does not bring a whole room of texts between two runs of the neighbour.
  for (let i = 300; i < 700; i++) {
    assert.equal(await run(`name ${i}`, "export default 1"), 1);
    if (i % 100 === 0) assert.equal(await run("neighbour", code), 0);
  }
});

test("the largest with more than an eighth gives way first, else the text unused for longest", () => {
  // Numbers of a fixed series, so that a failure can be repeated.
  let seed = 345;
  const upTo = (most: number) => (seed = (seed * 48_271) % 2_147_483_647) % most;
  const room = new TextRoom(100_000);
  const shares = Array.from({ length: 50 }, (_, i) => room.join(`tenant ${i}`));
  /** Of all, the longest unused first. */
  let all: { text: Text; share: number }[] = [];
  const take = (text: Text, share: number) => {
    all = all.filter((other) => other.text !== text);
    room.take(shares[share]!, text);
  };
  const dropped = { ofLarge: 0, ofAll: 0 };
  for (let i = 0; i < 20_000; i++) {
    // For a while a few bring the most, and then all the same.
    const at = upTo(i % 4000 < 2000 ? 4 : 50);
    const drop = (text: Text) => {
      const sizes = shares.map(({ bytes }) => bytes);
      const largest = Math.max(...sizes);
      const isLarge = largest > 12_500;
      dropped[isLarge ? "ofLarge" : "ofAll"]++;
      const { share } = all.find((other) => other.text === text)!;
      if (isLarge) assert.equal(sizes[share], largest);
      assert.equal(all.find((other) => !isLarge || other.share === share)!.text, text);
      take(text, share);
    };
    const text = { size: 1 + upTo(2000), keeper: { drop } } as Text;
    all.push({ text, share: at });
    // Used again before it stays: under a new key each time, or the map would be slower with each use.
    room.keep(shares[at]!, text);
    const { turn } = text;
    room.take(shares[at]!, text);
    room.keep(shares[at]!, text);
    assert.ok(text.turn > turn);
    room.makeRoom();
    assert.ok(room.state.bytes <= 100_000);
    assert.equal(room.state.texts.size, all.length);
    if (upTo(50) > 0) continue;
    const gone = upTo(50);
    for (const { text, share } of all) if (share === gone) take(text, share);
    room.leave(shares[gone]!);
    shares[gone] = room.join(`tenant ${50 + i}`);
  }
  assert.ok(dropped.ofLarge > 1000 && dropped.ofAll > 1000, JSON.stringify(dropped));
});
