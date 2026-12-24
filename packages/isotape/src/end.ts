/** What the service says about the end of a process, and when it takes one to be late. */

/** Most a process may ever write to descriptor 2, and what is kept of it. */
const NOTE_BYTES = 64 * 1024;
export const NOTE_KEPT = 1024;
export const NOTE_SHOWN = 300;

/** How long a process may take for what it does in moments. Then it is ended. */
export const STALL_MS = 30_000;
/** It is late only if it still is this long after that was seen: what it sent may wait to be read. */
const SEEN_MS = 500;

export class Patience {
  #lateSince: number | undefined;

  /** Whether it is over. Called from time to time. */
  isOver(now: number, isLate: boolean): boolean {
    if (!isLate) this.#lateSince = undefined;
    else this.#lateSince ??= now;
    return this.#lateSince !== undefined && now - this.#lateSince >= SEEN_MS;
  }
}

/** The end of what a process wrote to descriptor 2. */
export class Note {
  #text = Buffer.alloc(0);
  #bytes = 0;

  /** False if it was too much. */
  add(chunk: Buffer): boolean {
    this.#bytes += chunk.length;
    if (this.#bytes > NOTE_BYTES) return false;
    this.#text = Buffer.concat([this.#text, chunk]).subarray(-NOTE_KEPT);
    return true;
  }

  /** Its last line, to be put behind the reason. */
  lastLine(shown: number): string {
    const line = this.#text.toString("latin1").trimEnd().split("\n").at(-1)!;
    return line === "" ? "" : ` Its last line: ${printable(line, shown)}`;
  }
}

/** `why` is for one that isotape has ended. */
export function reasonOf(name: string, code: number | null, signal: NodeJS.Signals | null, why?: string): string {
  // If it was killed for a reason of ours, the signal says nothing.
  if (why !== undefined && signal === "SIGKILL") return `isotape ended the ${name}. ${why}`;
  return `The ${name} ended with ${signal === null ? `exit code ${code}` : `signal ${signal}`}.`;
}

/** Text of a worker, which a program that broke V8 may have written: nothing that a terminal or log acts on. */
export function printable(text: string, length = NOTE_SHOWN): string {
  return text.slice(0, length).replace(/[^\x20-\x7e]/g, "?");
}
