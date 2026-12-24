import { AsyncLocalStorage } from "node:async_hooks";
import { type ChildProcess, spawn, type StdioOptions } from "node:child_process";
import type { Socket } from "node:net";
import type { Asked, Asker, PipeName, Whom } from "./starter.ts";

/**
 * For what outlives the call that started it: it must not keep that caller's `AsyncLocalStorage`. Node before 18.16 and
 * 19.8 has no `snapshot`: with `?.` it still loads this file, and then `checkNode` refuses it.
 */
export const inNoContext = AsyncLocalStorage.snapshot?.();

/** Starts a process of isotape's. It may throw. */
export function launch(program: string, args: readonly string[], stdio: StdioOptions): ChildProcess {
  return inNoContext(() =>
    spawn(program, args, {
      stdio,
      env: { TZ: "UTC", LC_ALL: "en_US.UTF-8" },
      cwd: "/",
      // A process group of its own: Ctrl+C in a terminal goes to the service, which may want to finish.
      detached: true,
    }),
  );
}

const OPTIONS = { one: [], later: ["--ahead"], all: ["--shared-process"] } as const satisfies Record<Whom, readonly string[]>;

/** Starts a worker without a starter, where there is none. It may throw. */
export function launchWorker(program: string, whom: Whom, asker: Asker): Asked {
  const child = launch(program, ["serve", ...OPTIONS[whom]], ["pipe", "pipe", "pipe"]);
  // With no id it could not be started. An error of one that runs is that it could not be killed.
  child.on("error", (error) => {
    if (child.pid === undefined) asker.failed(error.message, undefined);
  });
  if (child.pid !== undefined) {
    const { stdin, stdout, stderr } = child;
    child.on("exit", (code, signal) => asker.ended(code, signal));
    const hand = () => {
      for (const [name, pipe] of Object.entries({ stdin, stdout, stderr })) asker.piped(name as PipeName, pipe as Socket);
    };
    // Not within this call. Nothing is read from them before.
    inNoContext(() => process.nextTick(hand));
  }
  return {
    get pid() {
      return child.pid;
    },
    kill: () => void child.kill("SIGKILL"),
    keepsService: (keeps) => (keeps ? child.ref() : child.unref()),
  };
}
