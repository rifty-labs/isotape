import { readFileSync } from "node:fs";

/** One column of the tables. A file in `candidates/` says how it runs a program. */
export interface Side {
  readonly name: string;
  /** The file in `candidates/`. Bare V8 has none: it is the baseline of `bench/`, a program without a service. */
  readonly candidate?: string;
  /** Flags of the service's Node. */
  readonly flags: readonly string[];
  readonly version: string;
  /** Where programs run. The harness looks whether that is so. */
  readonly process: "the service's process" | "one process for all tenants" | "a process for each tenant";
}

const lock = JSON.parse(readFileSync(new URL("package-lock.json", import.meta.url), "utf8")) as {
  packages: Record<string, { version: string }>;
};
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
};

/** `commit` is that of this repository. */
export const sides = (commit: string): readonly Side[] => [
  { name: "bare V8", flags: [], version: `crate ${v8Crate()}`, process: "a process for each tenant" },
  { name: "isotape", candidate: "isotape", flags: [], version: commit, process: "a process for each tenant" },
  {
    name: "isotape, `shared-process`",
    candidate: "isotape-shared",
    flags: [],
    version: commit,
    process: "one process for all tenants",
  },
  {
    name: "isolated-vm, in the service",
    candidate: "isolated-vm",
    // Its README: "you must pass `--no-node-snapshot`".
    flags: ["--no-node-snapshot"],
    version: version("isolated-vm"),
    process: "the service's process",
  },
  {
    name: "isolated-vm, in a Node of its own",
    candidate: "isolated-vm-apart",
    flags: [],
    version: version("isolated-vm"),
    process: "one process for all tenants",
  },
  {
    name: "quickjs-wasi",
    candidate: "quickjs-wasi",
    flags: [],
    version: version("quickjs-wasi"),
    process: "the service's process",
  },
];
