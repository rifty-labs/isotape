import { constants, createContext, Script } from "node:vm";
import type { Candidate } from "../candidate.ts";

/**
 * As in Node's docs: a script compiled once, a new context for each program, `timeout`. The docs: "The `node:vm` module
 * is not a security mechanism. Do not use it to run untrusted code." It has no limit of memory.
 * `DONT_CONTEXTIFY`: a context whose global object is an ordinary one, without what Node puts between it and the service.
 */
export function open(): Candidate {
  const scripts = new Map<string, Script>();
  return {
    async run({ program, input, host, timeMs }) {
      let script = scripts.get(program);
      if (!script) scripts.set(program, (script = new Script(`(${program})(input, host)`)));
      const context = Object.assign(createContext(constants.DONT_CONTEXTIFY), { input, host });
      return { value: await script.runInContext(context, { timeout: timeMs }) };
    },
    close: async () => {},
  };
}
