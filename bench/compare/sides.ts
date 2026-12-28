import { readFileSync } from "node:fs";
import { GRAALVM, NODE } from "./setup.ts";
import { BUFFERS_MIB, HEAP_MIB } from "./work.ts";

/** One row of the tables. A file in `candidates/` says how it runs a program. */
export interface Side {
  readonly name: string;
  /** The file in `candidates/`. Bare V8 has none: it is the baseline of `bench/`, a program without a service. */
  readonly candidate?: string;
  /** Flags of the service's Node. */
  readonly flags: readonly string[];
  readonly version: string;
  /** Where programs run. The harness looks whether that is so. */
  readonly process: "the service's process" | "one process for all tenants" | "a process for each tenant" | "a process for each program";
  /** What sets its limits, as this harness calls it. */
  readonly call: string;
  /** Links to what it was used by, of this very version where there is one. */
  readonly docs: string;
  /** What stands for a prepared environment: its state, or the code that runs again for each program. */
  readonly environment: string;
  /** What it puts away of an environment has the functions that were called before, already compiled. */
  readonly keepsUse?: true;
  /** How bytes that the service has ready come to a program. */
  readonly readyBytes: string;
  /** It keeps getting faster for longer than the others, so its service runs for so long before the clock counts. */
  readonly warmUpMs?: number;
  /** Stands next to each of its figures. */
  readonly warning?: string;
}

const lock = JSON.parse(readFileSync(new URL("package-lock.json", import.meta.url), "utf8")) as {
  packages: Record<string, { version: string }>;
};
/** The README that was published with the version. */
const readme = (name: string) => `[README](https://www.npmjs.com/package/${name}/v/${version(name)})`;
const NODE_DOCS = `https://nodejs.org/download/release/v${NODE.version}/docs/api`;
const BYTES = HEAP_MIB * 1024 * 1024;
const version = (name: string) => lock.packages[`node_modules/${name}`]!.version;
/** Its first three digits are V8's version: 158 is V8 15.8. */
const v8Crate = () =>
  /^name = "v8"\nversion = "(.+)"$/m.exec(readFileSync(new URL("../../Cargo.lock", import.meta.url), "utf8"))![1]!;

/** What the hostile programs do when nothing stops them. Not a candidate. */
export const NOTHING: Side = {
  name: "no protection",
  candidate: "nothing",
  flags: [],
  version: "",
  process: "the service's process",
  call: "",
  docs: "",
  environment: "",
  readyBytes: "",
};

/** `commit` is that of this repository. */
export const sides = (commit: string): readonly Side[] => {
  const isotape = {
    flags: [],
    version: commit,
    process: "a process for each tenant",
    call: `\`run({ limits: { heapMiB: ${HEAP_MIB}, buffersMiB: ${BUFFERS_MIB}, cpuMs, wallMs } })\``,
    docs: "[docs/api.md](../../../docs/api.md)",
    environment: "`prepare`: the code has run once, and each program starts from the state it left",
    keepsUse: true,
    readyBytes: "`shareBytes`: the same memory for all, a page is copied when a program writes to it, and no other program sees that",
  } as const;
  const isolatedVm = {
    version: version("isolated-vm"),
    call: `\`new Isolate({ memoryLimit: ${HEAP_MIB} })\`, \`script.run(context, { timeout })\``,
    docs: readme("isolated-vm"),
    environment: "the code runs for each program, compiled once (`cachedData`)",
    readyBytes: "an `ExternalCopy` of a `SharedArrayBuffer`: the same memory for all, and programs see what others write there",
  };
  return [
    {
      name: "bare V8",
      flags: [],
      version: `crate ${v8Crate()}`,
      process: "a process for each program",
      call: `a heap of ${HEAP_MIB} MiB`,
      docs: "[bench/README.md](../../README.md)",
      environment: "V8's startup snapshot: the code has run once",
      keepsUse: true,
      readyBytes: "–",
    },
    { name: "isotape", candidate: "isotape", ...isotape },
    { name: "isotape, `shared-process`", candidate: "isotape-shared", ...isotape, process: "one process for all tenants" },
    {
      name: "isolated-vm, in the service",
      candidate: "isolated-vm",
      // Its README: "you must pass `--no-node-snapshot`".
      flags: ["--no-node-snapshot"],
      process: "the service's process",
      ...isolatedVm,
    },
    { name: "isolated-vm, in a Node of its own", candidate: "isolated-vm-apart", flags: [], process: "one process for all tenants", ...isolatedVm },
    {
      name: "quickjs-wasi",
      candidate: "quickjs-wasi",
      flags: [],
      version: version("quickjs-wasi"),
      process: "the service's process",
      call: `\`QuickJS.create({ memoryLimit: ${BYTES}, interruptHandler })\``,
      docs: readme("quickjs-wasi"),
      environment: "`snapshot` and `restore`: the code has run once, and each program starts from the state it left",
      keepsUse: true,
      readyBytes: "copied for each program",
    },
    {
      name: "quickjs-emscripten",
      candidate: "quickjs-emscripten",
      flags: [],
      version: version("quickjs-emscripten"),
      process: "the service's process",
      call: `\`runtime.setMemoryLimit(${BYTES})\`, \`setMaxStackSize(163840)\`, \`setInterruptHandler\``,
      docs: readme("quickjs-emscripten"),
      environment: "the code is compiled and runs for each program",
      readyBytes: "copied for each program",
    },
    {
      name: "`run`",
      candidate: "run",
      flags: [],
      version: version("run"),
      process: "a process for each program",
      call: `\`run({ limits: { memoryLimitBytes: ${BYTES}, timeoutMs, cpuTimeoutMs } })\``,
      docs: readme("run"),
      environment: "the code is compiled and runs for each program, as a module (`moduleLoader`)",
      readyBytes: "copied for each program from a host function, in parts of 2 MiB that are cut once",
    },
    {
      name: "secure-exec",
      candidate: "secure-exec",
      flags: [],
      version: version("secure-exec"),
      process: "one process for all tenants",
      call: `\`createVm({ limits: { jsRuntime: { v8HeapLimitMb: ${HEAP_MIB}, cpuTimeLimitMs } } })\`, \`evaluate(…, { timeoutMs })\``,
      docs: `${readme("secure-exec")}, [limits](https://github.com/rivet-dev/agentos/blob/v${version("secure-exec")}/docs/content/docs/resource-limits.mdx)`,
      environment: "the code is compiled and runs for each program, from a file (`hostDirMount`)",
      readyBytes: "read from a file by each program (`hostDirMount`)",
    },
    {
      // From Java, so with a service of its own: `graalvm/Service.java`.
      name: "GraalVM, community build",
      candidate: "graalvm",
      flags: [],
      version: GRAALVM,
      process: "the service's process",
      call: `\`sandbox.MaxHeapMemory=${HEAP_MIB}MB\`, \`sandbox.MaxCPUTime\`, for a tenant \`engine.MaxIsolateMemory=1024MB\``,
      docs: "[guide to sandboxing](https://github.com/oracle/graal/blob/vm-25.6.5.1/docs/security/polyglot-sandbox.md)",
      environment: "the code runs for each program; what is compiled of it is kept for each tenant (`Source` and engine kept)",
      readyBytes: "copied for each program, as texts of 4 MiB",
      warmUpMs: 20_000,
    },
    {
      name: "Deno",
      candidate: "deno",
      flags: [],
      version: version("@deno/linux-x64-glibc"),
      process: "a process for each program",
      call: `\`--v8-flags=--max-old-space-size=${HEAP_MIB}\`; for the time a timer of the harness`,
      docs: "[security](https://docs.deno.com/runtime/fundamentals/security/)",
      environment: "the code runs for each program, from a file (`--preload`) of which Deno keeps what V8 compiled",
      readyBytes: "read from a file by each program, with the permission to read that one (`--allow-read`)",
    },
    {
      name: "`worker_threads`",
      candidate: "worker-threads",
      flags: [],
      version: `Node ${NODE.version}`,
      process: "the service's process",
      call: `\`resourceLimits: { maxOldGenerationSizeMb: ${HEAP_MIB} }\`; for the time a timer and \`terminate()\``,
      docs: `[worker_threads](${NODE_DOCS}/worker_threads.html)`,
      environment: "the code runs for each program, compiled once (`cachedData` of `vm.Script`)",
      keepsUse: true,
      readyBytes: "a `SharedArrayBuffer`: the same memory for all, and programs see what others write there",
      warning: "no security boundary",
    },
    {
      name: "`vm`",
      candidate: "vm",
      flags: [],
      version: `Node ${NODE.version}`,
      process: "the service's process",
      call: "`timeout`; it has none for memory",
      docs: `[vm](${NODE_DOCS}/vm.html)`,
      environment: "the code runs for each program, compiled once (`vm.Script`)",
      readyBytes: "the service's own array, and programs see what others write there",
      warning: "no security boundary",
    },
  ];
};
