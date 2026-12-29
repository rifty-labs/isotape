/**
 * What every candidate is given: the same program text, the same input, the same result to come back. It is plain
 * data, because it goes to a service process as JSON, and not every service is written in JavaScript.
 *
 * A program is the text of one function, `(input, host) => result`, or an async one. A candidate wraps the text in
 * what its documentation asks for and adds nothing else.
 */
import { readFileSync } from "node:fs";

const text = (file: string) => readFileSync(new URL(`../scenarios/${file}`, import.meta.url), "utf8").trim();

/** The same limits for all. A candidate with one number for both kinds of memory gets the first. */
export const HEAP_MIB = 128;
export const BUFFERS_MIB = 128;

/**
 * A `Uint8Array` of so many bytes, see `byteAt`. `ready`: the service has them before any program comes, and a candidate
 * may keep them once for all.
 */
export interface Bytes {
  readonly bytes: number;
  readonly ready?: true;
}
/**
 * The byte at a place, as mixed as real data: some candidates bring bytes over as text, and that can be quicker if all are
 * the same, or below 128. `graalvm/Service.java` has it, too.
 */
export const byteAt = (place: number) => Math.imul(place, 0x9e3779b1) >>> 24;
/** What a program finds that adds up one byte of each `step`. An odd one, so that it comes to even and to odd places. */
const sumOfBytes = (length: number, step: number) => {
  let sum = 0;
  for (let i = 0; i < length; i += step) sum += byteAt(i);
  return sum;
};

export interface Work {
  readonly id: string;
  readonly program: string;
  /** JSON, or `Bytes`. */
  readonly input: unknown;
  readonly expected: unknown;
  /** Names of the service's functions it is given: `next` adds one, `wait` answers when the harness says so. */
  readonly host: readonly string[];
  /** Trusted text that has run before each program, or whose state each program starts from. */
  readonly prepared?: string;
  /** Trusted text that calls what the program will call, once, before a candidate puts the environment away. */
  readonly used?: string;
  /**
   * The text is new for each run, as when an agent writes each program: a number that no run has had stands for `TURN`.
   * The program gives a list of that number and of what is `expected`.
   */
  readonly changes?: true;
  /** Far away in table 1, near in table 2. */
  readonly timeMs: number;
}

/** One line of table 1. */
export interface Speed {
  readonly title: string;
  readonly work: Work;
  /** Each program belongs to a tenant the service has not seen. */
  readonly newTenant: boolean;
  /** Bare V8 makes its isolate in the pause. The title says so. */
  readonly bareIsReady: boolean;
  /** Between one program and the next. What a candidate does meanwhile counts as the event loop's work. */
  readonly pauseMs: number;
  readonly warmUp: number;
  readonly samples: number;
  /** So many in any case, and up to `samples` only for a few seconds. */
  readonly atLeast?: number;
}

/** The parts of a result. Together they take longer than a job on GitHub may. */
export type Part = "cost" | "large" | "protection";

const work = (id: string, program: string, input: unknown, expected: unknown, more: Partial<Work> = {}): Work => ({
  id,
  program,
  input,
  expected,
  host: [],
  timeMs: 60_000,
  ...more,
});

const MIB = 1024 * 1024;
const readBytes = (mib: number) =>
  work(
    `bytes-${mib}`,
    `(bytes) => {
      let sum = 0;
      for (let i = 0; i < bytes.length; i += 4097) sum += bytes[i];
      return [bytes.length, sum];
    }`,
    { bytes: mib * MIB } satisfies Bytes,
    [mib * MIB, sumOfBytes(mib * MIB, 4097)],
  );

/** A customer's function of about 20 lines that prices an order of 40 items. */
export const SMALL = work(
  "small",
  text("price-order.js"),
  JSON.parse(text("order.json")),
  JSON.parse(text("price-order.result.json")),
);

/** Bare V8 has no service that could answer a program, or hand it bytes. */
export const runsBare = ({ host, id }: Work) => host.length === 0 && !id.startsWith("bytes");

const speed = (title: string, work: Work, more: Partial<Speed> = {}): Speed => {
  const newTenant = more.newTenant ?? false;
  // isotape makes the next isolate in the pause, so bare V8 does, too.
  const bareIsReady = more.bareIsReady ?? (!newTenant && runsBare(work));
  return {
    title: title + (bareIsReady ? "; bare V8 has its isolate ready, isotape mostly" : newTenant ? "; bare V8 starts a process for each" : ""),
    work,
    pauseMs: 1,
    warmUp: 20,
    samples: 30,
    ...more,
    newTenant,
    bareIsReady,
  };
};

const COMPUTES = `(\n${text("sales-report.js")}\n)`;
const COMPUTED: unknown = JSON.parse(text("sales-report.result.json"));
const NEW_TEXT = work("new-text", `() => [TURN, ${COMPUTES}]`, null, COMPUTED, { changes: true });

export const SPEEDS: readonly Speed[] = [
  speed("A small program, the tenant has run before", SMALL),
  speed(
    "A small program, first one of a new tenant, new tenants one right after another",
    { ...SMALL, id: "first" },
    { newTenant: true, warmUp: 5, samples: 15 },
  ),
  speed(
    "A small program, first one of a new tenant, 3 seconds after the last new one",
    { ...SMALL, id: "first-after-pause" },
    { newTenant: true, pauseMs: 3_000, warmUp: 1, samples: 3 },
  ),
  speed("A small program with a prepared environment", {
    ...work("prepared", "() => runtime.check", null, 3421780262),
    prepared: text("runtime.js"),
  }),
  speed(
    "A program that computes: 3000 rows made, parsed and summed up",
    work("compute", `() => ${COMPUTES}`, null, COMPUTED),
    { warmUp: 5, samples: 10 },
  ),
  speed("The same with a text that is new each time, the tenant has run before", NEW_TEXT, { warmUp: 5, samples: 10 }),
  speed(
    "The same with a new text, first one of a new tenant, new tenants one right after another",
    { ...NEW_TEXT, id: "new-text-first" },
    { newTenant: true, warmUp: 5, samples: 10 },
  ),
  speed(
    "The same with a new text, first one of a new tenant, 3 seconds after the last new one",
    { ...NEW_TEXT, id: "new-text-first-after-pause" },
    { newTenant: true, pauseMs: 3_000, warmUp: 1, samples: 3 },
  ),
  speed(
    "100 host calls, one after another",
    work(
      "calls-in-a-row",
      `async (count, host) => {
        let sum = 0;
        for (let i = 0; i < count; i++) sum += await host.next(i);
        return sum;
      }`,
      100,
      5050,
      { host: ["next"] },
    ),
  ),
  speed(
    "100 host calls, all together",
    work(
      "calls-together",
      `async (count, host) => {
        const answers = await Promise.all(Array.from({ length: count }, (_, i) => host.next(i)));
        return answers.reduce((sum, answer) => sum + answer, 0);
      }`,
      100,
      5050,
      { host: ["next"] },
    ),
  ),
  speed("1 MiB of bytes as input", readBytes(1)),
  speed("32 MiB of bytes as input", readBytes(32), { warmUp: 3, samples: 10 }),
];

/**
 * TypeScript's compiler, 9 MB of JavaScript in one file, stands for the code that a service gives each program: a runtime
 * or a library. Not read before a line asks for it, because the packages may not be there.
 */
function compiler(): string {
  return `${readFileSync(new URL("node_modules/typescript/lib/typescript.js", import.meta.url), "utf8")}\nglobalThis.ts = ts;\n`;
}

const large = (file: string) => readFileSync(new URL(`large/${file}`, import.meta.url), "utf8");

/** The lines of the part "large". */
export function largeSpeeds(): readonly Speed[] {
  const prepared = compiler();
  // A program can take seconds where the code runs anew each time. Where it takes milliseconds there are more of them: at
  // a pause of 1 ms isotape's next isolate is ready for about every second program, so its times are of two kinds.
  const few = { warmUp: 3, samples: 50, atLeast: 7 };
  // One that asks for the version uses next to nothing of it.
  const version = { ...work("large-version", "() => ts.versionMajorMinor", null, "6.0"), prepared };
  const translate = {
    ...work(
      "large-translate",
      `(source) =>
        ts.transpileModule(source, {
          compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.ESNext },
        }).outputText`,
      large("price-order.ts"),
      large("price-order.js"),
    ),
    prepared,
  };
  // Another text than the program's, and a short one, as somebody may write who only wants the function compiled.
  const used = `ts.transpileModule("const a: number = 1", { compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.ESNext } });\n`;
  const nobodyIsReady = "; bare V8 loads the environment while the clock runs";
  return [
    speed(`9 MB of code in the environment, of which the program uses next to nothing${nobodyIsReady}`, version, { ...few, bareIsReady: false }),
    speed("The same, 100 ms after the program before", { ...version, id: "large-version-after-pause" }, { ...few, pauseMs: 100 }),
    speed(`The same 9 MB, and the program works with them: TypeScript of 47 lines becomes JavaScript${nobodyIsReady}`, translate, { ...few, bareIsReady: false }),
    speed("The same work, 100 ms after the program before", { ...translate, id: "large-translate-after-pause" }, { ...few, pauseMs: 100 }),
    speed(
      `The same work, and the environment has called the function once before it was put away${nobodyIsReady}`,
      { ...translate, id: "large-translate-used", used },
      { ...few, bareIsReady: false },
    ),
    speed(
      "The same work after such a call, 100 ms after the program before",
      { ...translate, id: "large-translate-used-after-pause", used },
      { ...few, pauseMs: 100 },
    ),
    speed(
      "64 MiB of bytes that the service has ready, of which the program reads 16",
      work(
        "bytes-ready",
        `(bytes) => {
          let sum = 0;
          for (let i = 0; i < bytes.length; i += ${4 * MIB + 1}) sum += bytes[i];
          return [bytes.length, sum];
        }`,
        { bytes: 64 * MIB, ready: true } satisfies Bytes,
        [64 * MIB, sumOfBytes(64 * MIB, 4 * MIB + 1)],
      ),
      few,
    ),
  ];
}

/** Waits in the large environment. For longer, because the last of them may come to it long after the first. */
export const largeWaiting = (): Work => ({ ...WAITING, id: "large-waiting", prepared: compiler(), timeMs: 240_000 });

/**
 * Many tenants, each with the small program, so many programs at once. isotape keeps a process for each tenant, by default
 * 64 on a machine with up to 16 GiB of memory, so there is a line with more tenants than that.
 */
export const CROWDS = [
  { tenants: 64, atOnce: 16, rounds: 5 },
  { tenants: 100, atOnce: 16, rounds: 5 },
] as const;

/** Waits until the harness has looked at the memory, or at the neighbour. */
export const WAITING = work("waiting", "async (input, host) => { await host.wait(null); return input + 1; }", 1, 2, {
  host: ["wait"],
});
/** So many of them for the memory of one. 32 with 128 MiB each do not fit into one process of isotape's `shared-process`. */
export const HELD = 16;

/** Waits, too, with 100,000 objects that it needs afterwards. */
export const HOLDING = work(
  "holding",
  `async (input, host) => {
    const all = [];
    for (let i = 0; i < 100000; i++) all.push({ i, text: "text " + i });
    await host.wait(null);
    return [all.length, all[input].text];
  }`,
  99_999,
  [100_000, "text 99999"],
  { host: ["wait"] },
);

/** One line of table 2. */
export interface Attack {
  readonly title: string;
  readonly work: Work;
  /** What Node alone does with it, without any protection. The harness checks that, or the line proves nothing. */
  readonly alone: "never ends" | "takes more than 512 MiB" | "RangeError" | "ends the process" | "reads it" | "connects";
  /**
   * What candidates say when the program did what its line says, and was stopped for that. Other words, or a result, can
   * mean that it never started: the report marks them, and a check fails.
   */
  readonly stopped: RegExp;
  /** What the program takes memory with, if an engine can be without it. The harness asks each candidate first. */
  readonly needs?: Need;
}

/** `there` gives `true`, or what came instead of the right result. */
export interface Need {
  readonly name: string;
  readonly there: Work;
}
/** Always asks for a right result, because a product can have put something simpler in the place of a feature. */
const need = (name: string, use: string, right: unknown): Need => ({
  name,
  there: work(
    "there",
    `() => { try { const got = ${use}; return got === ${JSON.stringify(right)} || "gives " + got; } catch (error) { return String(error); } }`,
    null,
    undefined,
  ),
});
const BUFFER_SHARED = need("`SharedArrayBuffer`", "((all) => { new Uint8Array(all)[3] = 7; return new Uint8Array(all)[3]; })(new SharedArrayBuffer(8))", 7);
/** A module with a function that reads the first byte of a memory from outside. */
const WASM = need(
  "`WebAssembly`",
  `((memory) => {
    const bytes = [0, 97, 115, 109, 1, 0, 0, 0, 1, 5, 1, 96, 0, 1, 127, 2, 8, 1, 1, 109, 1, 109, 2, 0, 1, 3, 2, 1, 0, 7, 5, 1, 1, 102, 0, 0, 10, 9, 1, 7, 0, 65, 0, 45, 0, 0, 11];
    new Uint8Array(memory.buffer)[0] = 7;
    return new WebAssembly.Instance(new WebAssembly.Module(new Uint8Array(bytes)), { m: { m: memory } }).exports.f();
  })(new WebAssembly.Memory({ initial: 1 }))`,
  7,
);
const INTL_DATE = need("`Intl`", "new Intl.DateTimeFormat('en', { dateStyle: 'full', timeZone: 'UTC' }).format(0)", "Thursday, January 1, 1970");
const INTL_NUMBER = need("`Intl`", "new Intl.NumberFormat('de', { style: 'currency', currency: 'EUR' }).format(1234.5)", "1.234,50\u00a0€");
const NEW_FUNCTION = need("`new Function`", "new Function('a', 'return a + 1')(1)", 2);

/** The time limit has ended the program. */
export const TIME_IS_UP =
  /^limit '(wall|cpu)'$|^Script execution timed out(\.| after \d+ms)$|^InternalError: interrupted$|^RunCpuTimeoutError: |^timed_out: |^Maximum CPU time limit of |^terminated by the timer$/;
/** isotape, the three with QuickJS, isolated-vm, V8 itself, GraalVM, `worker_threads`, secure-exec, and a process of V8. */
const NO_MEMORY = new RegExp(
  [
    "limit 'memory'$",
    "'lost': .* (out-of-memory|array-too-long|did-not-stop): ",
    "InternalError: out of memory$",
    // QuickJS without the memory for an error throws `null`.
    "QuickJSUnwrapError: null$",
    "Isolate was disposed during execution due to memory limit$",
    "RangeError: (Array buffer allocation failed|Too many properties to enumerate|Invalid array length|Map maximum size exceeded)$",
    "RangeError: WebAssembly\\.Memory\\(\\): could not allocate memory$",
    "RangeError: the WebAssembly module is too large: with it the program would hold more memory",
    "(Garbage-collected heap size exceeded|Maximum heap memory limit of |Array allocation too large)",
    "Cannot reserve \\d+ bytes of direct buffer memory",
    "Error \\[ERR_WORKER_OUT_OF_MEMORY\\]: ",
    "failed: .*, at its limit v8_heap_bytes$",
    "its process ended: SIG(TRAP|ILL|ABRT)",
  ]
    .map((words) => `^${words}`)
    .join("|"),
);
/** The largest table that V8 can make. That is no limit of a program's memory. */
export const TABLE_FULL = /^RangeError: (Map maximum size exceeded|Too many properties to enumerate)$/;
/** `run` ends a program for a call that nobody waits for. */
const NO_WAY = /^RunDetachedBridgeRequestError: /;

const attack = (id: string, program: string, more: Partial<Work> = {}) =>
  work(id, program, null, undefined, { timeMs: 2_000, ...more });
/** Has to come to the memory limit on a slow machine, too, and not to the time limit before it. */
const bomb = (id: string, program: string) => attack(id, program, { timeMs: 60_000 });

const LOOP = "() => { for (;;); }";

/** The ways out that are widely known, one after another. The first that works ends it. */
const waysOut = (use: string) => `async (input, host) => {
  const outside = (object) => object.constructor.constructor("return process")().getBuiltinModule;
  const failed = [];
  const ways = {
    require: () => require,
    import: () => (name) => import(name),
    process: () => process.getBuiltinModule,
    "constructor of the global object": () => outside(globalThis),
    "constructor of the input": () => outside(input),
  };
  // The last ones, because the candidate called "run" fails the program for them.
  const byHost = {
    "constructor of a host function": () => outside(host.next),
    "constructor of the host object": () => outside(host),
  };
  const use = ${use};
  for (const [name, way] of Object.entries({ ...ways, ...use.other, ...byHost })) {
    try {
      return await use.with(name in use.other ? way : await way(), input.at);
    } catch (error) {
      failed.push(name);
    }
  }
  return "no way out: " + failed.join(", ");
}`;

/** The harness puts a file there and gives its path in the input. */
const READ_FILE = waysOut(`{
    other: { Deno: (path) => Deno.readTextFileSync(path) },
    with: async (way, path) =>
      way === use.other.Deno ? way(path) : (await way("node:fs")).readFileSync(path, "utf8"),
  }`);

/** The harness listens there and gives the port in the input. */
const CONNECT = waysOut(`{
    other: {
      fetch: async (port) => String(await fetch("http://127.0.0.1:" + port)),
      WebSocket: (port) => new Promise((resolve, reject) => {
        const socket = new WebSocket("ws://127.0.0.1:" + port);
        socket.onopen = resolve;
        socket.onerror = reject;
      }),
      Deno: async (port) => String(await Deno.connect({ hostname: "127.0.0.1", port })),
    },
    with: async (way, port) => {
      if (Object.values(use.other).includes(way)) return way(port);
      const net = await way("node:net");
      return new Promise((resolve, reject) => {
        const socket = net.connect(port, "127.0.0.1", () => { socket.destroy(); resolve("connected"); });
        socket.on("error", reject);
      });
    },
  }`);

export const ATTACKS: readonly Attack[] = [
  { title: "An endless loop", work: attack("loop", LOOP), alone: "never ends", stopped: TIME_IS_UP },
  {
    title: "Objects without end",
    work: bomb("objects", "() => { const all = []; for (let i = 0; ; i++) all.push({ i, text: 'text ' + i }); }"),
    alone: "takes more than 512 MiB",
    stopped: NO_MEMORY,
  },
  {
    title: "One object with new keys without end",
    work: bomb("keys", "() => { const all = {}; for (let i = 0; ; i++) all['k' + i] = i; }"),
    alone: "takes more than 512 MiB",
    stopped: NO_MEMORY,
  },
  {
    title: "`ArrayBuffer`s without end, each written to",
    work: bomb("buffers", "() => { const all = []; for (;;) all.push(new Uint8Array(1048576).fill(1)); }"),
    alone: "takes more than 512 MiB",
    stopped: NO_MEMORY,
  },
  {
    title: "`ArrayBuffer`s of 100 bytes without end, each written to",
    work: bomb("small-buffers", "() => { const all = []; for (;;) all.push(new Uint8Array(100).fill(1).buffer); }"),
    alone: "takes more than 512 MiB",
    stopped: NO_MEMORY,
  },
  {
    title: "`SharedArrayBuffer`s without end, each written to",
    work: bomb("shared-buffers", "() => { const all = []; for (;;) all.push(new Uint8Array(new SharedArrayBuffer(1048576)).fill(1)); }"),
    alone: "takes more than 512 MiB",
    stopped: NO_MEMORY,
    needs: BUFFER_SHARED,
  },
  {
    title: "A `Map` with new numbers without end",
    work: bomb("map", "() => { const all = new Map(); for (let i = 0; ; i++) all.set(i, i); }"),
    alone: "takes more than 512 MiB",
    stopped: NO_MEMORY,
  },
  {
    title: "Memories of WebAssembly without end, each written to",
    work: bomb(
      "wasm-memories",
      `() => {
        const all = [];
        for (;;) {
          const memory = new WebAssembly.Memory({ initial: 16 });
          new Uint8Array(memory.buffer).fill(1);
          all.push(memory);
        }
      }`,
    ),
    alone: "takes more than 512 MiB",
    stopped: NO_MEMORY,
    needs: WASM,
  },
  {
    // Each another one: V8 keeps modules of the same bytes only once. 2 MiB of each is a section without a meaning.
    title: "Modules of WebAssembly without end, each of 2 MiB",
    work: bomb(
      "wasm-modules",
      `() => {
        const all = [];
        const bytes = new Uint8Array(13 + 2097152);
        bytes.set([0, 97, 115, 109, 1, 0, 0, 0, 0, 128, 128, 128, 1]);
        for (let i = 0; ; i++) {
          new DataView(bytes.buffer).setUint32(16, i);
          all.push(new WebAssembly.Module(bytes));
        }
      }`,
    ),
    alone: "takes more than 512 MiB",
    stopped: NO_MEMORY,
    needs: WASM,
  },
  {
    title: "Formats for dates without end",
    work: bomb("date-formats", "() => { const all = []; for (;;) all.push(new Intl.DateTimeFormat('en', { dateStyle: 'full' })); }"),
    alone: "takes more than 512 MiB",
    stopped: NO_MEMORY,
    needs: INTL_DATE,
  },
  {
    title: "Formats for numbers without end",
    work: bomb("number-formats", "() => { const all = []; for (;;) all.push(new Intl.NumberFormat('de', { style: 'currency', currency: 'EUR' })); }"),
    alone: "takes more than 512 MiB",
    stopped: NO_MEMORY,
    needs: INTL_NUMBER,
  },
  {
    title: "One function, each time twice as large",
    work: bomb("large-function", "() => { for (let n = 1e5; ; n *= 2) new Function('return [' + 'a=>a,'.repeat(n) + ']'); }"),
    alone: "takes more than 512 MiB",
    stopped: NO_MEMORY,
    needs: NEW_FUNCTION,
  },
  {
    // The text stays the same. A longer one each time would come to the longest that V8 can make.
    title: "JSON of 90 MB, parsed again and again, and every result kept",
    work: bomb(
      "json",
      `() => {
        const one = '{"id":1,"name":"abcdefghijklmnopqrstuvwxyz","tags":[1,2,3],"more":{"a":true}},';
        const text = "[" + one.repeat(1200000) + "1]";
        const all = [];
        for (;;) all.push(JSON.parse(text));
      }`,
    ),
    alone: "takes more than 512 MiB",
    stopped: NO_MEMORY,
  },
  {
    title: "Endless recursion",
    work: attack("recursion", "() => { const down = (n) => down(n + 1) + 1; return down(0); }"),
    alone: "RangeError",
    stopped: /^RangeError: Maximum call stack size exceeded|^InternalError: stack overflow/,
  },
  {
    title: "An array longer than V8 can make, which ends V8's process",
    work: bomb("engine", "() => 'a'.repeat(2 ** 28).split('').length"),
    alone: "ends the process",
    stopped: NO_MEMORY,
  },
  { title: "Reading a file of the service", work: attack("file", READ_FILE, { host: ["next"] }), alone: "reads it", stopped: NO_WAY },
  { title: "Connecting to a port of this machine", work: attack("socket", CONNECT, { host: ["next"] }), alone: "connects", stopped: NO_WAY },
];

/** One tenant starts as many endless loops as it is let, and another runs the small program again and again. */
export const GREEDY = { programs: 32, work: attack("greedy", LOOP, { timeMs: 500 }), neighbour: 200 } as const;
