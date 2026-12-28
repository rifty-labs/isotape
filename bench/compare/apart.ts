/**
 * Puts a candidate that has no process of its own into one: a second Node, which the service talks to over Node's own
 * channel. When that process ends, its programs have failed, and the next one starts another process.
 *
 * Started by `fork` it is that second Node.
 */
import { type ChildProcess, fork } from "node:child_process";
import { fileURLToPath } from "node:url";
import type { Candidate, Job, Result } from "./candidate.ts";

type ToChild =
  | { readonly make: number; readonly prepare: string }
  | { readonly make: number; readonly keep: Uint8Array }
  | { readonly run: number; readonly job: Omit<Job, "host">; readonly host: readonly string[] }
  | { readonly answer: number; readonly value: unknown };
type FromChild =
  | { readonly made: number }
  | { readonly ended: number; readonly value: unknown }
  | { readonly failed: number; readonly why: string }
  | { readonly call: number; readonly run: number; readonly name: string; readonly value: unknown };

interface Waiting {
  readonly host: Job["host"];
  readonly resolve: (result: Result) => void;
  readonly reject: (error: Error) => void;
}

const FILE = fileURLToPath(import.meta.url);

export function apart(candidate: string, flags: readonly string[]): Candidate {
  let child: ChildProcess | undefined;
  let last = 0;
  const waiting = new Map<number, Waiting>();
  /** What the second process has made of trusted code and of bytes stays there. Here it is a number. */
  const make = (what: { readonly prepare: string } | { readonly keep: Uint8Array }) => {
    child ??= start();
    const number = ++last;
    return new Promise<unknown>((resolve, reject) => {
      waiting.set(number, { host: {}, resolve: ({ value }) => resolve(value), reject });
      child!.send({ make: number, ...what } satisfies ToChild);
    });
  };

  const start = () => {
    // "advanced" is what copies bytes as bytes.
    const execArgv = [...flags, ...(globalThis.gc ? ["--expose-gc"] : [])];
    const started = fork(FILE, [candidate], { execArgv, serialization: "advanced" });
    started.on("message", async (message: FromChild) => {
      if ("call" in message) {
        const value = await waiting.get(message.run)!.host[message.name]!(message.value);
        if (started.connected) started.send({ answer: message.call, value } satisfies ToChild);
        return;
      }
      const run = "made" in message ? message.made : "ended" in message ? message.ended : message.failed;
      const { resolve, reject } = waiting.get(run)!;
      waiting.delete(run);
      if ("made" in message) resolve({ value: run });
      else if ("ended" in message) resolve({ value: message.value });
      else reject(new Error(message.why));
    });
    started.on("exit", (code, signal) => {
      if (child === started) child = undefined;
      for (const { reject } of waiting.values()) reject(new Error(`its process ended: ${signal ?? code}`));
      waiting.clear();
    });
    return started;
  };

  return {
    run({ host, ...job }) {
      child ??= start();
      const run = ++last;
      return new Promise((resolve, reject) => {
        waiting.set(run, { host, resolve, reject });
        child!.send({ run, job, host: Object.keys(host) } satisfies ToChild);
      });
    },
    prepare: (text) => make({ prepare: text }),
    keep: (bytes) => make({ keep: bytes }),
    close: async () => void child?.kill(),
  };
}

if (process.argv[1] === FILE) {
  const { open } = (await import(`./candidates/${process.argv[2]}.ts`)) as { open(): Candidate | Promise<Candidate> };
  const candidate = await open();
  // Where the memory is read, the service collects its garbage before that. So does this process.
  if (globalThis.gc) setInterval(globalThis.gc, 500);
  // The service has ended. An ordinary exit would wait for the programs that still run.
  process.on("disconnect", () => process.kill(process.pid, "SIGKILL"));
  const send = (message: FromChild) => process.send!(message);
  let last = 0;
  const answers = new Map<number, (value: unknown) => void>();
  const made = new Map<unknown, unknown>();
  const known = (number: unknown) => {
    if (!made.has(number)) throw new Error("the process that had made this has ended");
    return made.get(number);
  };
  process.on("message", async (message: ToChild) => {
    if ("answer" in message) {
      answers.get(message.answer)!(message.value);
      answers.delete(message.answer);
      return;
    }
    if ("make" in message) {
      try {
        made.set(message.make, await ("prepare" in message ? candidate.prepare(message.prepare) : candidate.keep!(message.keep)));
        send({ made: message.make });
      } catch (error) {
        send({ failed: message.make, why: String(error) });
      }
      return;
    }
    const { run, job } = message;
    const call = (name: string) => (value: unknown) =>
      new Promise((resolve) => {
        answers.set(++last, resolve);
        send({ call: last, run, name, value });
      });
    const host = Object.fromEntries(message.host.map((name) => [name, call(name)]));
    try {
      const { value, after } = await candidate.run({
        ...job,
        ...(job.prepared !== undefined && { prepared: known(job.prepared) }),
        ...(job.kept !== undefined && { kept: known(job.kept) }),
        host,
      });
      send({ ended: run, value });
      after?.();
    } catch (error) {
      send({ failed: run, why: String(error) });
    }
  });
}
