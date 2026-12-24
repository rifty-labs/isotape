import type { Writable } from "node:stream";
import type { Frame } from "./protocol/index.ts";

/** A message on its way to a worker. */
export interface Outgoing {
  /** Whether the pipe has been given all of it. */
  readonly sent: boolean;
}

interface Entry extends Outgoing {
  frames: readonly Frame[];
  onSent: (() => void) | undefined;
  sent: boolean;
  next: number;
  /** Messages that have to be sent before this one. */
  waitsFor: number;
  followers: Entry[] | undefined;
}

/**
 * Writes messages to one pipe. Their frames take turns, so a large message holds up no other. Little is
 * given to the pipe ahead of time: what waits here can still be overtaken, what the pipe has cannot.
 */
export class Outbox {
  #pipe: Writable | undefined;
  /** Messages that may go now, each with a frame to write. */
  readonly #turns: Entry[] = [];
  #scheduled = false;
  #closed = false;
  #writing = false;
  /** Since when the pipe has taken nothing, in the time of `performance.now()`. */
  fullSince: number | undefined;

  /** Before this, everything waits. */
  open(pipe: Writable): void {
    this.#pipe = pipe;
    pipe.on("drain", () => {
      this.fullSince = undefined;
      this.#write();
    });
    this.#writeSoon();
  }

  /**
   * `after` are the messages it must not overtake. `onSent` is called when the pipe is given the last of
   * it, before the worker can have read that.
   */
  send(frames: readonly Frame[], after: readonly (Outgoing | undefined)[], onSent?: () => void): Outgoing {
    const entry: Entry = { frames, onSent, sent: false, next: 0, waitsFor: 0, followers: undefined };
    if (this.#closed) return entry;
    for (const other of after as readonly (Entry | undefined)[]) {
      if (other === undefined || other.sent) continue;
      entry.waitsFor++;
      (other.followers ??= []).push(entry);
    }
    if (entry.waitsFor === 0) this.#turns.push(entry);
    this.#writeSoon();
    return entry;
  }

  /**
   * Whether the pipe may have a part of a message and not the rest. Also in the middle of a write, when a hook of the
   * service may run: only after it is it known whether the pipe is full.
   */
  get isBusy(): boolean {
    return this.#writing || this.fullSince !== undefined;
  }

  /** Takes a message back. False if the pipe has been given some of it. */
  withdraw(message: Outgoing): boolean {
    const entry = message as Entry;
    if (entry.sent || entry.next > 0) return false;
    const place = this.#turns.indexOf(entry);
    if (place >= 0) this.#turns.splice(place, 1);
    entry.frames = [];
    entry.onSent = undefined;
    return true;
  }

  /** For the tests: each message the pipe has not been given whole. */
  get waiting(): { readonly frames: readonly Frame[]; readonly next: number }[] {
    const all = new Set(this.#turns);
    // A set goes on to what is added on the way.
    for (const { followers = [] } of all) for (const follower of followers) all.add(follower);
    return [...all].filter(({ frames }) => frames.length > 0);
  }

  #writeSoon(): void {
    if (this.#scheduled) return;
    // Everything that is sent in one go shares a system call.
    this.#scheduled = true;
    process.nextTick(this.#write);
  }

  /** Nothing is written any more. */
  close(): void {
    this.#closed = true;
    this.#turns.length = 0;
  }

  readonly #write = (): void => {
    this.#scheduled = false;
    const pipe = this.#pipe;
    if (this.#closed || pipe === undefined) return;
    this.#writing = true;
    pipe.cork();
    while (this.#turns.length > 0 && !pipe.writableNeedDrain) {
      const entry = this.#turns.shift()!;
      for (const piece of entry.frames[entry.next++]!) pipe.write(piece);
      if (entry.next < entry.frames.length) this.#turns.push(entry);
      else this.#done(entry);
    }
    pipe.uncork();
    if (pipe.writableNeedDrain) this.fullSince ??= performance.now();
    this.#writing = false;
  };

  #done(entry: Entry): void {
    const { onSent, followers = [] } = entry;
    entry.sent = true;
    // A text's entry is kept as long as the text. It must not keep the runs that waited for it, and their inputs.
    entry.frames = [];
    entry.onSent = entry.followers = undefined;
    onSent?.();
    for (const follower of followers) {
      // One without frames was taken back.
      if (--follower.waitsFor === 0 && follower.frames.length > 0) this.#turns.push(follower);
    }
  }
}
