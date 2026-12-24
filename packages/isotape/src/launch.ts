import { AsyncLocalStorage } from "node:async_hooks";
import { type ChildProcess, spawn, type StdioOptions } from "node:child_process";

/** For what outlives the call that started it: it must not keep that caller's `AsyncLocalStorage`. */
export const inNoContext = AsyncLocalStorage.snapshot();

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
