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
  | { readonly run: number; readonly job: Omit<Job, "host">; readonly host: readonly string[] }
  | { readonly answer: number; readonly value: unknown };
type FromChild =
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
      const run = "ended" in message ? message.ended : message.failed;
      const { resolve, reject } = waiting.get(run)!;
      waiting.delete(run);
      if ("ended" in message) resolve({ value: message.value });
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
  process.on("message", async (message: ToChild) => {
    if ("answer" in message) {
      answers.get(message.answer)!(message.value);
      answers.delete(message.answer);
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
      const { value, after } = await candidate.run({ ...job, host });
      send({ ended: run, value });
      after?.();
    } catch (error) {
      send({ failed: run, why: String(error) });
    }
  });
}
