import type { Candidate } from "../candidate.ts";

/** No protection at all: the program runs in the service like its own code. Shows what each hostile program can do. */
export const open = (): Candidate => ({
  async run({ program, input, host }) {
    return { value: await (0, eval)(`(${program})`)(input, host) };
  },
  prepare: () => Promise.reject(new Error("no hostile program has a prepared environment")),
  close: async () => {},
});
