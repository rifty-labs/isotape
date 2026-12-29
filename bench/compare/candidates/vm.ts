import { constants, createContext, Script } from "node:vm";
import type { Candidate } from "../candidate.ts";

/**
 * As in Node's docs: a script compiled once, a new context for each program, `timeout`. The docs: "The `node:vm` module
 * is not a security mechanism. Do not use it to run untrusted code." It has no limit of memory.
 * `DONT_CONTEXTIFY`: a context whose global object is an ordinary one, without what Node puts between it and the service.
 */
export function open(): Candidate {
  /** `null`: seen once. Of a text that never comes again only the text is kept. */
  const scripts = new Map<string, Script | null>();
  return {
    async run({ program, input, host, prepared, timeMs }) {
      const known = scripts.get(program);
      const script = known ?? new Script(`(${program})(input, host)`);
      if (!known) scripts.set(program, known === null ? script : null);
      const context = Object.assign(createContext(constants.DONT_CONTEXTIFY), { input, host });
      if (prepared !== undefined) (prepared as Script).runInContext(context);
      return { value: await script.runInContext(context, { timeout: timeMs }) };
    },
    prepare: async (text) => new Script(text),
    close: async () => {},
  };
}
