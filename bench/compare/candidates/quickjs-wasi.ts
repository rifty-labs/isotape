import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { type JSValueHandle, QuickJS, type Snapshot } from "quickjs-wasi";
import type { Candidate } from "../candidate.ts";
import { HEAP_MIB } from "../work.ts";

/**
 * As its README shows: the engine compiled once, a fresh instance for each program, in the service's own thread. Its
 * types describe `compile` and `evalBytecode`, which spare the parsing of a text seen before.
 */
export async function open(): Promise<Candidate> {
  const wasm = await WebAssembly.compile(await readFile(fileURLToPath(import.meta.resolve("quickjs-wasi/quickjs.wasm"))));
  /** `null`: seen once. Making the bytecode takes time, too, and a text that never comes again has nothing of it. */
  const compiled = new Map<string, Uint8Array | null>();
  return {
    async run({ program, input, host, prepared, timeMs }) {
      // The program's time starts with the program, as everywhere here, and not while it waits for its instance.
      let deadline = Infinity;
      const options = { wasm, memoryLimit: HEAP_MIB * 1024 * 1024, interruptHandler: () => Date.now() > deadline };
      const vm = await (prepared === undefined
        ? QuickJS.create(options)
        : QuickJS.restore(prepared as Snapshot, options));
      const after = () => vm.dispose();
      try {
        const functions = vm.newObject();
        for (const [name, call] of Object.entries(host)) {
          const made = vm.newFunction(name, (value: JSValueHandle) => vm.hostToHandle(call(vm.dump(value))));
          vm.setProp(functions, name, made);
        }
        // `hostToHandle` takes any value, but makes a call for each part of an object. A text goes in with one.
        const parts = typeof input === "object" && input !== null && !(input instanceof Uint8Array);
        const given = parts
          ? vm.callFunction(vm.global.getProp("JSON").getProp("parse"), vm.undefined, vm.newString(JSON.stringify(input)))
          : vm.hostToHandle(input);
        deadline = Date.now() + timeMs;
        const text = `(${program})`;
        const known = compiled.get(program);
        const code = known === null ? vm.compile(text) : known;
        compiled.set(program, code ?? null);
        const returned = vm.callFunction(code ? vm.evalBytecode(code) : vm.evalCode(text), vm.undefined, given, functions);
        vm.executePendingJobs();
        const settled = await vm.resolvePromise(returned);
        if ("error" in settled) throw vm.dump(settled.error);
        return { value: vm.dump(settled.value), after };
      } catch (error) {
        after();
        throw error;
      }
    },
    async prepare(text, used = "") {
      using vm = await QuickJS.create({ wasm });
      vm.evalCode(text + used).dispose();
      return vm.snapshot();
    },
    close: async () => {},
  };
}
