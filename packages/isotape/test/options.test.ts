import assert from "node:assert/strict";
import { test } from "node:test";
import { ErrorForGuest, Isotape, type IsotapeOptions, type RunOptions } from "isotape";
import { workers } from "./processes.ts";

const bad = (message: string) => ({ name: "IsotapeError", code: "ISOTAPE_BAD_OPTION", message });
const anything = (value: unknown) => value as never;

test("the constructor names a wrong option, what it got and what is allowed", () => {
  const cases: [unknown, string][] = [
    [{ maxRuns: 0 }, "`maxRuns` is 0. Allowed: a whole number from 1 to 2147483647."],
    [{ maxRunsPerTenant: 1.5 }, "`maxRunsPerTenant` is 1.5. Allowed: a whole number from 1 to 2147483647."],
    [{ maxProcesses: "8" }, '`maxProcesses` is "8". Allowed: a whole number from 1 to 2147483647.'],
    [{ keepReady: "all" }, "`keepReady` is \"all\". Allowed: 'nothing', 'auto' or 'everything'."],
    [{ keepReady: null }, "`keepReady` is null. Allowed: 'nothing', 'auto' or 'everything'."],
    [{ idleProcessMs: Infinity }, "`idleProcessMs` is Infinity. Allowed: a whole number from 0 to 2147483647."],
    [{ idleProcessMs: null }, "`idleProcessMs` is null. Allowed: a whole number from 0 to 2147483647."],
    [{ placement: "shared" }, "`placement` is \"shared\". Allowed: 'process-per-tenant' or 'shared-process'."],
    [
      { maxruns: 1 },
      "`maxruns` is not an option. Allowed: maxRuns, maxRunsPerTenant, maxProcesses, idleProcessMs, placement, keepReady, cacheDirectory, memoryGroups.",
    ],
    [{ cacheDirectory: "" }, '`cacheDirectory` is "". Allowed: a string, the path of a directory.'],
    [{ cacheDirectory: "/x\0" }, '`cacheDirectory` is "/x\\u0000". Allowed: a string, the path of a directory.'],
    [{ cacheDirectory: new URL("file:///x") }, "`cacheDirectory` is an object. Allowed: a string, the path of a directory."],
    [{ memoryGroups: 1 }, "`memoryGroups` is 1. Allowed: false or `{ keepForServiceMiB: 512 }`."],
    [{ memoryGroups: null }, "`memoryGroups` is null. Allowed: false or `{ keepForServiceMiB: 512 }`."],
    [{ memoryGroups: true }, "`memoryGroups` is true. Allowed: false or `{ keepForServiceMiB: 512 }`."],
    [{ memoryGroups: [] }, "`memoryGroups` is an array. Allowed: false or `{ keepForServiceMiB: 512 }`."],
    [{ memoryGroups: {} }, "`memoryGroups.keepForServiceMiB` is missing. Allowed: a whole number from 1 to 4294967295."],
    [{ memoryGroups: { keepForServiceMiB: 12, extra: 1 } }, "`memoryGroups.extra` is not an option. Allowed: keepForServiceMiB."],
    [null, "The options of `new Isotape` must be an object, not null."],
  ];
  for (const [options, message] of cases) assert.throws(() => new Isotape(options as IsotapeOptions), bad(message));
  new Isotape({ maxRuns: undefined, placement: undefined } as unknown as IsotapeOptions);
});

test("memory groups reject every unknown own key before reading the reserve", () => {
  for (const key of ["extra", Symbol("extra")]) {
    const memoryGroups = Object.defineProperty({
      get keepForServiceMiB(): number {
        return assert.fail("the reserve was read before the names were checked");
      },
    }, key, { value: 1, enumerable: typeof key === "symbol" });
    assert.throws(() => new Isotape({ memoryGroups }), bad(`\`memoryGroups.${String(key)}\` is not an option. Allowed: keepForServiceMiB.`));
  }
  assert.deepEqual(workers(), []);
});

test("memory groups need an explicit whole number of MiB that the starter can read", async () => {
  for (const keepForServiceMiB of [undefined, 0, -1, 1.5, 2 ** 32, NaN, Infinity, "512", null, true]) {
    assert.throws(() => new Isotape({ memoryGroups: { keepForServiceMiB: anything(keepForServiceMiB) } }), {
      code: "ISOTAPE_BAD_OPTION",
      message: /`memoryGroups.keepForServiceMiB` .*a whole number from 1 to 4294967295/,
    });
  }
  for (const keepForServiceMiB of [1, 2 ** 32 - 1]) {
    await new Isotape({ memoryGroups: { keepForServiceMiB } }).close();
  }
  assert.deepEqual(workers(), []);
});

test("`run` rejects a wrong option, and starts no process for it", async () => {
  const unread = (): never => assert.fail("a value was read before the names were checked");
  const isotape = new Isotape();
  const cases: [object, string][] = [
    [{ tenant: "" }, '`tenant` is "". Allowed: a string that is not empty.'],
    [{ tenant: 42 }, "`tenant` is 42. Allowed: a string that is not empty."],
    [
      { tenant: "t".repeat(1001), modules: { get a() { return unread(); } }, host: { get b() { return unread(); } } },
      `\`tenant\` has 1001 characters: "${"t".repeat(50)}…". Allowed: at most 1000. Pass an id, or a hash of the name.`,
    ],
    [
      { host: { ["f".repeat(1001)]: () => 1 } },
      `A name in \`host\` has 1001 characters: "${"f".repeat(50)}…". Allowed: at most 1000. Give it a shorter one.`,
    ],
    [
      // No value is read before all names are known to be short: V8 looks up each, and compares long ones with each other.
      { modules: { get a() { return unread(); }, ["m".repeat(1001)]: "" } },
      `A name in \`modules\` has 1001 characters: "${"m".repeat(50)}…". Allowed: at most 1000. Give it a shorter one.`,
    ],
    [{ code: undefined }, "`code` is missing. Allowed: a string, the source text of an ES module."],
    [{ signal: {} }, "`signal` is an object. Allowed: an AbortSignal."],
    [{ signal: Object.create(AbortSignal.prototype) }, "`signal` is an object. Allowed: an AbortSignal."],
    [{ timeout: 5 }, "`timeout` is not an option. Allowed: tenant, code, modules, input, host, limits, environment, signal."],
    [{ environment: {} }, "`environment` is an object. Allowed: what `prepare` resolved with."],
    [{ modules: { a: 1 } }, '`modules["a"]` is 1. Allowed: a string.'],
    [
      { modules: new Map([["a", ""]]) },
      "`modules` is an object. Allowed: an object with source texts by module name, as a plain object.",
    ],
    [{ host: { ask: "me" } }, '`host["ask"]` is "me". Allowed: a function.'],
    [
      { host: new (class Api { ask() {} })() },
      "`host` is an object. Allowed: an object with your functions by name, as a plain object.",
    ],
    [{ limits: 5 }, "`limits` must be an object, not 5."],
    [{ limits: new Map([["cpuMs", 1]]) }, "`limits` must be a plain object, like `{}`."],
    [{ limits: [] }, "`limits` must be a plain object, like `{}`."],
    [
      { limits: { heapMb: 64 } },
      "`limits.heapMb` is not an option. Allowed: heapMiB, buffersMiB, cpuMs, wallMs, outputBytes, valueBytes, hostCalls.",
    ],
  ];
  // The table of docs/api.md.
  const ranges: [string, number, number][] = [
    ["heapMiB", 8, 2048],
    ["buffersMiB", 0, 65_536],
    ["cpuMs", 1, 2 ** 31 - 1],
    ["wallMs", 1, 2 ** 31 - 1],
    ["outputBytes", 0, 2 ** 29 - 24],
    ["valueBytes", 1024, 2 ** 30],
    ["hostCalls", 1, 1024],
  ];
  for (const [name, least, most] of ranges) {
    for (const value of [least - 1, most + 1, least + 0.5, NaN]) {
      const message = `\`limits.${name}\` is ${value}. Allowed: a whole number from ${least} to ${most}.`;
      cases.push([{ limits: { [name]: value } }, message]);
    }
  }
  for (const [options, message] of cases) {
    const run = { tenant: "t", code: "", ...options } as RunOptions;
    await assert.rejects(isotape.run(run), bad(message));
  }
  await assert.rejects(isotape.run(anything(undefined)), bad("The options of `run` must be an object, not missing."));
  await assert.rejects(
    isotape.close(anything({ cancelRuns: 1 })),
    bad("`cancelRuns` is 1. Allowed: true or false."),
  );
  assert.deepEqual(workers(), []);
});

test("`prepare` rejects a wrong option, and starts no process for it", async () => {
  const isotape = new Isotape();
  const cases: [object | undefined, string][] = [
    [undefined, "The options of `prepare` must be an object, not missing."],
    [{ code: "" }, "`code` is not an option. Allowed: trustedCode, modules, limits, keepReady."],
    [{ trustedCode: "", keepReady: true }, "`keepReady` is true. Allowed: 'nothing', 'auto' or 'everything'."],
    [{}, "`trustedCode` is missing. Allowed: a string, the source text of an ES module."],
    [{ trustedCode: "", modules: { a: 1 } }, '`modules["a"]` is 1. Allowed: a string.'],
    [{ trustedCode: "", limits: { hostCalls: 1 } }, "`limits.hostCalls` is not an option. Allowed: heapMiB, buffersMiB, cpuMs, wallMs."],
    [{ trustedCode: "", limits: { heapMiB: 4 } }, "`limits.heapMiB` is 4. Allowed: a whole number from 8 to 2048."],
    [
      { trustedCode: "", limits: { heapMiB: 2048, buffersMiB: 0 } },
      "`limits.heapMiB` and `limits.buffersMiB` are 2048 together. Allowed for a setup: at most 2032 together.",
    ],
  ];
  for (const [options, message] of cases) await assert.rejects(isotape.prepare(anything(options)), bad(message));
  assert.deepEqual(workers(), []);
});

test("an input that cannot cross is refused with its place", async () => {
  const isotape = new Isotape();
  const run = (input: unknown) => isotape.run({ tenant: "t", code: "", input });
  await assert.rejects(run({ orders: [{ total: new Map() }] }), {
    code: "ISOTAPE_VALUE_CANNOT_CROSS",
    message:
      "The input cannot be sent to the program. `orders[0].total` is a Map. Only plain values cross; convert it first.",
  });
  const thrown = new Error("mine");
  const list = Object.defineProperty([0], 0, {
    get() {
      throw thrown;
    },
  });
  await assert.rejects(run(list), { code: "ISOTAPE_VALUE_CANNOT_CROSS", cause: thrown });
  assert.deepEqual(workers(), []);
});

test("an ErrorForGuest has a code only if it was given one", () => {
  assert.equal("code" in new ErrorForGuest("no"), false);
  assert.equal(new ErrorForGuest("no", { code: 7 }).code, 7);
  assert.throws(() => new ErrorForGuest("no", { code: anything({}) }), TypeError);
});
