import type { Asker } from "../src/starter.ts";

/**
 * Asked for a worker and does nothing with what it hears. An asker in a script starts from this one: the script is a
 * string, so the type check does not see what is missing there, but it does here.
 */
export const deaf: Asker = { started() {}, piped() {}, ended() {}, failed() {} };
