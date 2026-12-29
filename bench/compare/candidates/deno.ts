import { spawn } from "node:child_process";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import type { Candidate } from "../candidate.ts";
import { HEAP_MIB } from "../work.ts";

const DENO = fileURLToPath(import.meta.resolve("@deno/linux-x64-glibc/deno"));
const INSIDE = fileURLToPath(new URL("../inside/deno.js", import.meta.url));
const FLAGS = ["run", "--no-prompt", "--no-remote", "--no-npm", "--no-config", "--no-lock", `--v8-flags=--max-old-space-size=${HEAP_MIB}`];

/** A file of its own for what every program gets. */
function file(name: string, content: string | Uint8Array): string {
  const path = join(mkdtempSync(join(tmpdir(), "deno-")), name);
  writeFileSync(path, content);
  return path;
}

/**
 * A process for each program, without any permission. Deno has no limit of time: a timer ends the process, and counts
 * from when the program starts, not from when Deno does. It has no way to call the service either: the harness brings
 * calls and values over the process's pipes. Trusted code goes in by `--preload`, "a list of files that will be executed
 * before the main module": Deno keeps what V8 compiled of a file. Ready bytes are a file, too, and the one permission a
 * program gets is to read it.
 */
export const open = (): Candidate => ({
  run: ({ program, input, host, prepared, kept, timeMs }) =>
    new Promise((resolve, reject) => {
      const more = [...(prepared !== undefined ? [`--preload=${prepared}`] : []), ...(kept !== undefined ? [`--allow-read=${kept}`] : [])];
      // Linux ends it with the service, or nobody would end an endless loop whose timer has gone.
      const child = spawn("setpriv", ["--pdeathsig", "KILL", DENO, ...FLAGS, ...more, INSIDE], {
        env: { PATH: process.env.PATH, DENO_DIR: join(process.env.XDG_CACHE_HOME!, "deno"), DENO_NO_UPDATE_CHECK: "1", NO_COLOR: "1" },
        stdio: ["pipe", "pipe", "pipe"],
      });
      let timer: NodeJS.Timeout | undefined;
      let late = false;
      let notes = "";
      child.stderr.on("data", (chunk) => (notes = (notes + chunk).slice(0, 4000)));
      child.stdin.on("error", () => {});
      const bytes = input instanceof Uint8Array;
      child.stdin.write(`${JSON.stringify({ program, host: Object.keys(host), ...(bytes ? { bytes: input.length } : { input }), file: kept })}\n`);
      if (bytes) child.stdin.write(input);
      createInterface({ input: child.stdout }).on("line", async (line) => {
        const message = JSON.parse(line) as { started: true } | { value: unknown } | { failed: string } | { call: number; name: string; with: unknown };
        if ("started" in message) {
          timer ??= setTimeout(() => (late = child.kill("SIGKILL")), timeMs);
        } else if ("call" in message) {
          child.stdin.write(`${JSON.stringify({ answer: message.call, value: await host[message.name]!(message.with) })}\n`);
        } else if ("failed" in message) reject(new Error(message.failed));
        else resolve({ value: message.value });
      });
      child.on("error", reject);
      child.on("close", (code, signal) => {
        clearTimeout(timer);
        if (late) return reject(new Error("terminated by the timer"));
        const lines = notes.split("\n").map((line) => line.replace(/^[\s#]+/, ""));
        const why = lines.find((line) => line.startsWith("Fatal JavaScript")) ?? lines.find((line) => /fatal|error/i.test(line));
        reject(new Error(`its process ended: ${signal ?? code}${why ? `, ${why}` : ""}`));
      });
    }),
  prepare: async (text) => file("environment.js", text),
  keep: async (bytes) => file("bytes", bytes),
  close: async () => {},
});
