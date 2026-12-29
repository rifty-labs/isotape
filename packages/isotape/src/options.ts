import { Buffer } from "node:buffer";
import { totalmem } from "node:os";
import { resolve } from "node:path";
import { types } from "node:util";
import { type State, stateOf } from "./environment.ts";
import { badOption, IsotapeError } from "./errors.ts";
import { encodeInput, type KeepReady, keepReadyNames, type Loose, type Prepare, type RunLimits, type SetupLimits, ValueError } from "./protocol/index.ts";
import { MAX_VALUE_BYTES } from "./protocol/names.ts";
import { isGone, isPlain } from "./protocol/value.ts";
import { byteLength, MAX_BODY, MAX_BODY_MIB, MAX_STRING_UNITS } from "./protocol/wire.ts";
import { type Shared, sharedOf } from "./shared-bytes.ts";
import type { TextRoom } from "./text-room.ts";
import type { CloseOptions, HostFunction, IsotapeOptions, Limits, PrepareOptions, RunOptions } from "./types.ts";

/** The longest a timer of Node can wait. */
const MAX_MS = 2 ** 31 - 1;

const LEAST_PLACES = 64;
const MOST_PLACES = 256;
/** Far more than an idle process takes. The rest is for the programs that are at work, and for your service. */
const BYTES_FOR_A_PLACE = 256 * 1024 * 1024;

/**
 * The standard value of `maxProcesses`, by the memory of the machine and the limit of the service's container. Node gives 0
 * if it cannot tell, and for a container without a limit a number beyond all memory.
 */
export function placesFor(machineBytes: number, containerBytes: number | undefined): number {
  const bytes = containerBytes ? Math.min(machineBytes, containerBytes) : machineBytes;
  return Math.min(MOST_PLACES, Math.max(LEAST_PLACES, Math.floor(bytes / BYTES_FOR_A_PLACE) || 0));
}

/**
 * How long the names of tenants, modules and host functions may be. V8 hashes one of more than 16,383 characters by its
 * length alone, so many of one length would be compared with each other at each look, in a map or in an object. No honest
 * name comes near this.
 */
export const MOST_NAME = 1000;

/** The least that a program may ask for as `heapMiB`. */
export const LEAST_HEAP_MIB = 8;

/** Standard value, least, most. */
type Range = readonly number[];

const poolRanges = {
  maxRuns: [32, 1, MAX_MS],
  maxRunsPerTenant: [8, 1, MAX_MS],
  maxProcesses: [LEAST_PLACES, 1, MAX_MS],
  idleProcessMs: [30_000, 0, MAX_MS],
} satisfies { readonly [name in keyof IsotapeOptions]?: readonly number[] };

const setupLimitRanges = {
  heapMiB: [128, LEAST_HEAP_MIB, 2048],
  buffersMiB: [128, 0, 65_536],
  cpuMs: [1000, 1, MAX_MS],
  wallMs: [10_000, 1, MAX_MS],
} satisfies { readonly [name in keyof SetupLimits]: readonly number[] };

const limitRanges = {
  ...setupLimitRanges,
  outputBytes: [1024 * 1024, 0, MAX_STRING_UNITS],
  valueBytes: [8 * 1024 * 1024, 1024, MAX_VALUE_BYTES],
  hostCalls: [64, 1, 1024],
} satisfies { readonly [name in keyof Limits]-?: readonly number[] };

const poolNames = [...Object.keys(poolRanges), "placement", "keepReady", "cacheDirectory", "memoryGroups"];
const runNames = ["tenant", "code", "modules", "input", "host", "limits", "environment", "signal"];
const prepareNames = ["trustedCode", "modules", "limits", "keepReady"];
const limitNames = Object.keys(limitRanges);
const setupLimitNames = Object.keys(setupLimitRanges);

/** `mostTenants` and `textRoom` are for tests: see process.ts. */
export type PoolOptions = { readonly shared: boolean; readonly keepReady: KeepReady; readonly cacheDirectory: string | undefined; readonly keepForServiceMiB: number | undefined; readonly mostTenants?: number; readonly textRoom?: TextRoom } & { readonly [name in keyof typeof poolRanges]: number };

/** All that `run` was given, read, checked and copied. */
export interface RunRequest {
  readonly tenant: string;
  readonly code: string;
  readonly modules: readonly (readonly [name: string, source: string])[];
  readonly environment: State | undefined;
  readonly hostNames: readonly string[];
  readonly hostFunctions: readonly HostFunction[];
  readonly limits: RunLimits;
  /** Its long bytes are still the caller's until the pool has it. */
  readonly input: Loose;
  /** Those the input names. */
  readonly sharedBytes: Set<Shared> | undefined;
  readonly signal: AbortSignal | undefined;
}

export function readPoolOptions(options: IsotapeOptions): PoolOptions {
  checkNames(options, "The options of `new Isotape`", "", poolNames);
  const { placement = "process-per-tenant", keepReady = "auto", cacheDirectory, memoryGroups = false } = options;
  if (placement !== "process-per-tenant" && placement !== "shared-process") {
    throw wrong("placement", placement, "'process-per-tenant' or 'shared-process'");
  }
  checkKeepReady(keepReady);
  if (cacheDirectory !== undefined && (typeof cacheDirectory !== "string" || cacheDirectory === "" || cacheDirectory.includes("\0"))) {
    throw wrong("cacheDirectory", cacheDirectory, "a string, the path of a directory");
  }
  let keepForServiceMiB: number | undefined;
  if (memoryGroups !== false) {
    if (typeof memoryGroups !== "object" || memoryGroups === null || !isPlain(Object.getPrototypeOf(memoryGroups))) {
      throw wrong("memoryGroups", memoryGroups, "false or `{ keepForServiceMiB: 512 }`");
    }
    for (const key of Reflect.ownKeys(memoryGroups)) {
      if (key !== "keepForServiceMiB") {
        throw badOption(`\`memoryGroups.${cut(String(key))}\` is not an option. Allowed: keepForServiceMiB.`);
      }
    }
    keepForServiceMiB = Object.hasOwn(memoryGroups, "keepForServiceMiB") ? memoryGroups.keepForServiceMiB : undefined;
    if (keepForServiceMiB === undefined || !Number.isInteger(keepForServiceMiB) || keepForServiceMiB < 1 || keepForServiceMiB > 2 ** 32 - 1) {
      throw wrong("memoryGroups.keepForServiceMiB", keepForServiceMiB, "a whole number from 1 to 4294967295");
    }
  }
  return {
    shared: placement === "shared-process",
    keepReady,
    // Now: the service may change its working directory later.
    cacheDirectory: cacheDirectory === undefined ? undefined : resolve(cacheDirectory),
    keepForServiceMiB,
    ...readNumbers(options, "", { ...poolRanges, maxProcesses: [placesFor(totalmem(), process.constrainedMemory()), 1, MAX_MS] }),
  };
}

export function readCloseOptions(options: CloseOptions): boolean {
  checkNames(options, "The options of `close`", "", ["cancelRuns"]);
  const { cancelRuns = false } = options;
  if (typeof cancelRuns !== "boolean") throw wrong("cancelRuns", cancelRuns, "true or false");
  return cancelRuns;
}

export function readRunOptions(options: RunOptions): RunRequest {
  checkNames(options, "The options of `run`", "", runNames);
  const { tenant, code, modules, input, host, limits, environment, signal } = options;
  if (typeof tenant !== "string" || tenant === "") throw wrong("tenant", tenant, "a string that is not empty");
  if (tenant.length > MOST_NAME) throw tooLong("`tenant`", tenant, "Pass an id, or a hash of the name");
  if (typeof code !== "string") throw wrong("code", code, "a string, the source text of an ES module");
  const state = stateOf(environment);
  if (environment !== undefined && state === undefined) throw wrong("environment", environment, "what `prepare` resolved with");
  if (signal !== undefined && !isSignal(signal)) throw wrong("signal", signal, "an AbortSignal");
  const functions = readTable(host, "host", "function", "an object with your functions by name");
  return {
    // Kept for as long as the tenant's process, or a function that holds its `context`.
    tenant: copyOf(tenant),
    code,
    modules: readModules(modules),
    environment: state,
    hostNames: functions.map(([name]) => name),
    hostFunctions: functions.map(([, fn]) => fn),
    limits: limits === undefined ? standardLimits : readLimits(limits),
    // Last: it can be large, and a wrong option should cost nothing.
    ...copyInput(input),
    signal,
  };
}

const { get: isAborted } = Object.getOwnPropertyDescriptor(AbortSignal.prototype, "aborted")!;

/** Not `instanceof`: that is also true for an object that only has the prototype, and nothing can listen to it. */
function isSignal(value: unknown): boolean {
  try {
    isAborted!.call(value);
    return true;
  } catch {
    return false;
  }
}

function checkKeepReady(value: unknown): asserts value is KeepReady {
  if (!keepReadyNames.includes(value as KeepReady)) throw wrong("keepReady", value, "'nothing', 'auto' or 'everything'");
}

/** With what `keepReady` says for this environment, if it does. That changes nothing in what is prepared. */
export interface PrepareRequest extends Prepare {
  readonly keepReady: KeepReady | undefined;
}

export function readPrepareOptions(options: PrepareOptions): PrepareRequest {
  checkNames(options, "The options of `prepare`", "", prepareNames);
  const { trustedCode, modules, limits = {}, keepReady } = options;
  if (typeof trustedCode !== "string") {
    throw wrong("trustedCode", trustedCode, "a string, the source text of an ES module");
  }
  if (keepReady !== undefined) checkKeepReady(keepReady);
  checkNames(limits, "`limits`", "limits.", setupLimitNames);
  const numbers = readNumbers(limits, "limits.", setupLimitRanges);
  const { heapMiB, buffersMiB } = numbers;
  // The state is no larger than the two, and has to fit into one message to a worker.
  if (heapMiB + buffersMiB > MAX_BODY_MIB) {
    throw badOption(
      `\`limits.heapMiB\` and \`limits.buffersMiB\` are ${heapMiB + buffersMiB} together. ` +
        `Allowed for a setup: at most ${MAX_BODY_MIB} together.`,
    );
  }
  return { trustedCode, modules: readModules(modules), limits: numbers, keepReady };
}

function readModules(modules: RunOptions["modules"]): (readonly [name: string, source: string])[] {
  return readTable(modules, "modules", "string", "an object with source texts by module name");
}

function readLimits(limits: Limits): RunLimits {
  checkNames(limits, "`limits`", "limits.", limitNames);
  return readNumbers(limits, "limits.", limitRanges);
}

const standardLimits = readLimits({});

function copyInput(value: unknown): Pick<RunRequest, "input" | "sharedBytes"> {
  let sharedBytes: Set<Shared> | undefined;
  try {
    const input = encodeInput(value, (value) => {
      const shared = sharedOf(value);
      if (shared !== undefined) (sharedBytes ??= new Set()).add(shared);
      return shared?.id;
    });
    return { input, sharedBytes };
  } catch (error) {
    throw cannotCross("The input cannot be sent to the program.", error);
  }
}

/** What `shareBytes` keeps. */
export function copyBytes(bytes: Uint8Array): Uint8Array {
  if (!types.isUint8Array(bytes)) throw wrong("bytes", bytes, "a Uint8Array");
  const length = byteLength(bytes);
  if (length > MAX_BODY) {
    throw badOption(`\`bytes\` has ${length} bytes. Allowed: at most ${MAX_BODY}, which is ${MAX_BODY_MIB} MiB.`);
  }
  if (length === 0 && isGone(bytes)) throw badOption("`bytes` has no bytes any more: its buffer was transferred or made smaller.");
  // Not zeroed first: all of it is written.
  const copy = Buffer.allocUnsafeSlow(length);
  // Not `copy.set(bytes)`, which is the same: this takes nothing from the array but its bytes.
  Uint8Array.prototype.set.call(copy, bytes);
  return copy;
}

/** For what is kept longer than a run: a string cut out of a larger one keeps all of that in memory. */
export function copyOf(text: string): string {
  return structuredClone(text);
}

/** Not only of a `ValueError`: a getter of the service at an array index can throw what it likes. */
export function cannotCross(what: string, error: unknown): IsotapeError {
  const code = "ISOTAPE_VALUE_CANNOT_CROSS";
  try {
    if (error instanceof ValueError || error instanceof IsotapeError) return new IsotapeError(code, `${what} ${error.message}`);
  } catch {
    // Not even that can be read. Nobody waits for an error from here, so it would end the service.
  }
  return new IsotapeError(code, `${what} Reading it failed; \`cause\` has the error.`, { cause: error });
}

function checkNames(options: object, what: string, prefix: string, allowed: readonly string[]): void {
  if (typeof options !== "object" || options === null) throw badOption(`${what} must be an object, not ${show(options)}.`);
  // The names in a `Map` or an array would not be seen, and a limit in it ignored.
  if (!isPlain(Object.getPrototypeOf(options))) throw badOption(`${what} must be a plain object, like \`{}\`.`);
  for (const name of Object.keys(options)) {
    if (!allowed.includes(name)) {
      throw badOption(`\`${prefix}${cut(name)}\` is not an option. Allowed: ${allowed.join(", ")}.`);
    }
  }
}

function readNumbers<Name extends string>(
  options: object,
  prefix: string,
  ranges: { readonly [name in Name]: Range },
): { readonly [name in Name]: number } {
  const numbers = {} as { [name in Name]: number };
  for (const name in ranges) {
    const [standard, least, most] = ranges[name] as [number, number, number];
    const { [name]: value = standard } = options as { readonly [name: string]: unknown };
    if (!Number.isInteger(value) || (value as number) < least || (value as number) > most) {
      throw wrong(prefix + name, value, `a whole number from ${least} to ${most}`);
    }
    numbers[name] = value as number;
  }
  return numbers;
}

interface Kinds {
  readonly string: string;
  readonly function: HostFunction;
}

function readTable<Kind extends keyof Kinds>(
  table: Readonly<Record<string, Kinds[Kind]>> | undefined,
  option: string,
  kind: Kind,
  allowed: string,
): (readonly [name: string, value: Kinds[Kind]])[] {
  if (table === undefined) return [];
  // Of a class instance the methods would be missing, of a `Map` everything.
  if (typeof table !== "object" || table === null || !isPlain(Object.getPrototypeOf(table))) {
    throw wrong(option, table, `${allowed}, as a plain object`);
  }
  // Before `entries`, which looks up each name.
  for (const name of Object.keys(table)) {
    if (name.length > MOST_NAME) throw tooLong(`A name in \`${option}\``, name, "Give it a shorter one");
  }
  const entries = Object.entries(table);
  for (const [name, value] of entries) {
    if (typeof value !== kind) throw wrong(`${option}[${JSON.stringify(cut(name))}]`, value, `a ${kind}`);
  }
  return entries;
}

function wrong(option: string, got: unknown, allowed: string): IsotapeError {
  return badOption(`\`${option}\` is ${show(got)}. Allowed: ${allowed}.`);
}

function tooLong(what: string, name: string, advice: string): IsotapeError {
  return badOption(`${what} has ${name.length} characters: ${show(name)}. Allowed: at most ${MOST_NAME}. ${advice}.`);
}

/** What was given, short. Runs no code of the value. */
function show(value: unknown): string {
  switch (typeof value) {
    case "string":
      return JSON.stringify(cut(value));
    case "undefined":
      return "missing";
    case "number":
    case "boolean":
      return String(value);
    case "object":
      if (value === null) return "null";
      // First: `Array.isArray` throws for one that was revoked.
      if (types.isProxy(value)) return "a Proxy";
      return Array.isArray(value) ? "an array" : "an object";
    default:
      return `a ${typeof value}`;
  }
}

function cut(text: string): string {
  return text.length <= 50 ? text : `${text.slice(0, 50)}…`;
}
