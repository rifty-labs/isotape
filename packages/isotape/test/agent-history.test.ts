import assert from "node:assert/strict";
import { test } from "node:test";
import { agentTurn, twentyTurns } from "../examples/agent-history.ts";
import { open } from "./open.ts";

const chunk = 64 * 1024;

test("twenty programs read one growing history and each sends back just its addition", async (t) => {
  const { isotape } = open(t);
  // Observe the real runs and writes, including which storage they use.
  const runs = t.mock.method(isotape, "run");
  const writes = t.mock.method(Object.getPrototypeOf(Uint8Array.prototype) as Uint8Array, "set");
  assert.deepEqual(await twentyTurns(isotape), { inputBytes: 190 * chunk, appendedBytes: 20 * chunk });

  const calls = runs.mock.calls;
  assert.equal(calls.length, 20);
  assert.equal(new Set(calls.map(({ arguments: [options] }) => options.code)).size, 20);
  const inputs = calls.map(({ arguments: [options] }) => options.input as { history: Uint8Array });
  const storage = inputs[0]!.history.buffer;
  assert.equal(storage.byteLength, 20 * chunk);
  const appends = writes.mock.calls.filter((call) => (call.this as Uint8Array).buffer === storage);
  assert.equal(appends.length, 20);
  for (const [i, { history }] of inputs.entries()) {
    assert.equal(history.buffer, storage);
    assert.equal(history.byteOffset, 0);
    assert.equal(history.length, i * chunk);
    const result = await calls[i]!.result!;
    assert.equal(result.status, "ok");
    const [bytes, offset] = appends[i]!.arguments;
    assert.equal(bytes, (result.value as { append: Uint8Array }).append);
    assert.equal(bytes.length, chunk);
    assert.equal(offset, i * chunk);
    assert.ok(new Uint8Array(storage, offset, chunk).every((byte) => byte === i + 1));
  }
});

const first = "export default ({ version }) => ({ version, append: new Uint8Array([7, 8]) })";
const next = `
  export default ({ version, history }) => {
    if (version !== 2 || history.length !== 2 || history[0] !== 7 || history[1] !== 8) throw Error("changed");
    return { version, append: new Uint8Array([9]) };
  }
`;

test("only a valid addition for the current version changes the next turn", async (t) => {
  const turn = agentTurn(open(t).isotape, "a");
  assert.deepEqual(await turn(first), { status: "appended", version: 2 });
  for (const value of [
    "null",
    "history",
    "{ append: history }",
    "{ version }",
    "{ version: 0, append: history }",
    "{ version: '2', append: history }",
    "{ version, append: [1] }",
    "{ version, append: history, extra: 0 }",
    "{ version, append: new Uint8Array() }",
    "{ version, append: new Uint8Array(65537) }",
  ]) {
    const code = `export default ({ version, history }) => { history.fill(0); return ${value} }`;
    assert.equal((await turn(code)).status, "invalid", value);
  }
  const large = await turn("export default new Uint8Array(128 * 1024)");
  assert.equal(large.status, "limit");
  assert.equal(large.limit, "value");
  assert.equal((await turn("export default ({ history }) => { history.fill(0); throw Error() }")).status, "error");
  await assert.rejects(turn(null as never), { code: "ISOTAPE_BAD_OPTION" });
  assert.deepEqual(await turn(next), { status: "appended", version: 3 });
});

test("an overlapping turn and a cancelled turn leave the last accepted bytes alone", async (t) => {
  const { isotape } = open(t);
  const turn = agentTurn(isotape, "a");
  const pending = turn(first);
  assert.equal((await turn(first)).status, "busy");
  assert.equal((await pending).status, "appended");
  assert.equal(isotape.counts().runs, 1);
  const runs = t.mock.method(isotape, "run");
  const controller = new AbortController();
  const cancelled = turn(next, controller.signal);
  controller.abort();
  assert.equal((await cancelled).status, "cancelled");
  assert.equal(runs.mock.calls[0]!.arguments[0].signal, controller.signal);
  assert.deepEqual(await turn(next), { status: "appended", version: 3 });
});

test("an addition must fit in full, right up to the last byte", async (t) => {
  const turn = agentTurn(open(t).isotape, "a");
  const add = (n: number) => turn(`export default ({ version }) => ({ version, append: new Uint8Array(${n}) })`);
  for (let i = 0; i < 19; i++) assert.equal((await add(chunk)).status, "appended");
  assert.equal((await add(chunk - 1)).status, "appended");
  assert.equal((await add(2)).status, "full");
  assert.deepEqual(await add(1), { status: "appended", version: 20 * chunk });
  assert.equal((await add(1)).status, "full");
});
