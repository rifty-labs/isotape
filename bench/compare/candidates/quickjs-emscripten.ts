import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { newQuickJSWASMModule, newVariant, RELEASE_SYNC, type QuickJSHandle, type QuickJSWASMModule } from "quickjs-emscripten";
import type { Candidate } from "../candidate.ts";
import { HEAP_MIB } from "../work.ts";

/**
 * A runtime of its own for each program, as its README shows. "If you need strictest possible isolation guarantees, you
 * may create a separate QuickJSWASMModule": each tenant has one. Its types describe `wasmModule`, which spares
 * compiling the same engine for each of them. It runs in the service's own thread.
 */
export async function open(): Promise<Candidate> {
  const file = fileURLToPath(import.meta.resolve("@jitl/quickjs-wasmfile-release-sync/wasm"));
  const engine = newVariant(RELEASE_SYNC, { wasmModule: await WebAssembly.compile(await readFile(file)) });
  const modules = new Map<string, Promise<QuickJSWASMModule>>();
  return {
    async run({ tenant, program, input, host, prepared, timeMs }) {
      let made = modules.get(tenant);
      if (!made) modules.set(tenant, (made = newQuickJSWASMModule(engine)));
      const runtime = (await made).newRuntime();
      runtime.setMemoryLimit(HEAP_MIB * 1024 * 1024);
      // Endless recursion has to come to this limit before it fills V8's own stack, or it leaves a runtime that cannot be
      // disposed. With the 320 KiB of its README's example that happens now and then. Its author's advice is to tune it:
      // https://github.com/justjake/quickjs-emscripten/issues/60
      runtime.setMaxStackSize(1024 * 160);
      const vm = runtime.newContext();
      const handles: QuickJSHandle[] = [];
      const keep = (handle: QuickJSHandle) => (handles.push(handle), handle);
      const after = () => {
        for (const handle of handles) handle.dispose();
        vm.dispose();
        runtime.dispose();
      };
      // Numbers as in its README. There is no call that takes any value of the service, so what has no call of its own
      // crosses as JSON.
      // `parse` is taken before the program runs, which could put another in its place.
      const direct = typeof input === "number" || input === null || input instanceof Uint8Array;
      const parse =
        !direct || Object.keys(host).length > 0
          ? keep(vm.getProp(vm.global, "JSON").consume((json) => vm.getProp(json, "parse")))
          : vm.undefined;
      const into = (value: unknown) =>
        typeof value === "number"
          ? vm.newNumber(value)
          : value === null
            ? vm.null
            : vm.newString(JSON.stringify(value)).consume((text) => vm.unwrapResult(vm.callFunction(parse, vm.undefined, text)));
      try {
        if (prepared !== undefined) vm.unwrapResult(vm.evalCode(prepared as string)).dispose();
        const functions = keep(vm.newObject());
        for (const [name, call] of Object.entries(host)) {
          const made = vm.newFunction(name, (value) => {
            const promise = vm.newPromise();
            call(vm.dump(value)).then((answer) => {
              if (!vm.alive) return;
              into(answer).consume((handle) => promise.resolve(handle));
            });
            promise.settled.then(() => runtime.alive && runtime.executePendingJobs());
            return promise.handle;
          });
          made.consume((handle) => vm.setProp(functions, name, handle));
        }
        let given: QuickJSHandle;
        if (input instanceof Uint8Array) {
          const buffer = keep(vm.newArrayBuffer(input.buffer as ArrayBuffer));
          const view = keep(vm.unwrapResult(vm.evalCode("(buffer) => new Uint8Array(buffer)")));
          given = keep(vm.unwrapResult(vm.callFunction(view, vm.undefined, buffer)));
        } else {
          given = keep(into(input));
        }
        const deadline = Date.now() + timeMs;
        runtime.setInterruptHandler(() => Date.now() > deadline);
        const main = keep(vm.unwrapResult(vm.evalCode(`(${program})`)));
        const returned = keep(vm.unwrapResult(vm.callFunction(main, vm.undefined, given, functions)));
        runtime.executePendingJobs();
        // Its README has two ways to a promise's result. This one takes no turn of the event loop, but only once it is there.
        const state = vm.getPromiseState(returned);
        let value = returned;
        if (state.type === "pending") {
          const settling = vm.resolvePromise(returned);
          runtime.executePendingJobs();
          value = keep(vm.unwrapResult(await settling));
        } else if (state.type === "rejected" || !state.notAPromise) value = keep(vm.unwrapResult(state));
        return { value: vm.dump(value), after };
      } catch (error) {
        after();
        throw error;
      }
    },
    // Its types have `compileOnly`, and no call that runs what that gives.
    prepare: async (text) => text,
    close: async () => {},
  };
}
