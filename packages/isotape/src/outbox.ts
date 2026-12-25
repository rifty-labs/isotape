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
  /** Whether it may go now. Then these are its neighbours in the queue. */
  isInTurn: boolean;
  before: Entry | undefined;
  after: Entry | undefined;
}

const SHARED_BYTES = 64 * 1024;
/**
 * So much memory the pipe may keep for small messages. What it was given keeps the whole buffer it lies in, and the small
 * messages to all processes share buffers of 64 KiB: a few bytes in each would keep thousands of them, if a process stops
 * reading. An answer the pipe is not given waits here, and is still a call in flight.
 */
const MOST_KEPT = 16 * SHARED_BYTES;

/**
 * Writes messages to one pipe. Their frames take turns, so a large message holds up no other. Little is
 * given to the pipe ahead of time: what waits here can still be overtaken, what the pipe has cannot.
 */
export class Outbox {
  #pipe: Writable | undefined;
  /**
   * The queue of messages that may go now, each with a frame to write. Linked, so that to take the first or any other one
   * costs the same however many wait: one run can bring tens of thousands. An array or a `Set` is searched or moved for each.
   */
  #first: Entry | undefined;
  #last: Entry | undefined;
  #scheduled = false;
  #closed = false;
  #writing = false;
  /** Bytes of the buffers the pipe may still keep. One counts again if two others came between, or in a later write. */
  #kept = 0;
  /** Since when the pipe has taken nothing, in the time of `performance.now()`. */
  fullSince: number | undefined;

  /** Before this, everything waits. */
  open(pipe: Writable): void {
    this.#pipe = pipe;
    pipe.on("drain", this.#hasTaken);
    this.#writeSoon();
  }

  /** The pipe has let go of all it was given. */
  readonly #hasTaken = (error?: Error | null): void => {
    if (error) return;
    this.fullSince = undefined;
    this.#write();
  };

  /**
   * `after` are the messages it must not overtake. `onSent` is called when the pipe is given the last of
   * it, before the worker can have read that.
   */
  send(frames: readonly Frame[], after: readonly (Outgoing | undefined)[], onSent?: () => void): Outgoing {
    const entry: Entry = { frames, onSent, sent: false, next: 0, waitsFor: 0, followers: undefined, isInTurn: false, before: undefined, after: undefined };
    if (this.#closed) return entry;
    for (const other of after as readonly (Entry | undefined)[]) {
      if (other === undefined || other.sent) continue;
      entry.waitsFor++;
      (other.followers ??= []).push(entry);
    }
    if (entry.waitsFor === 0) this.#toTheBack(entry);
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
    this.#leave(entry);
    entry.frames = [];
    entry.onSent = undefined;
    return true;
  }

  /** For the tests: each message the pipe has not been given whole. */
  get waiting(): { readonly frames: readonly Frame[]; readonly next: number }[] {
    const all = new Set<Entry>();
    for (let entry = this.#first; entry !== undefined; entry = entry.after) all.add(entry);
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
    // One by one: a text keeps its entry, and that would keep all that waited beside it.
    while (this.#first !== undefined) this.#leave(this.#first);
  }

  #toTheBack(entry: Entry): void {
    // `onSent`, or a hook of the service, can close it in the middle of a write.
    if (this.#closed) return;
    entry.isInTurn = true;
    entry.before = this.#last;
    if (this.#last === undefined) this.#first = entry;
    else this.#last.after = entry;
    this.#last = entry;
  }

  #leave(entry: Entry): void {
    if (!entry.isInTurn) return;
    const { before, after } = entry;
    if (before === undefined) this.#first = after;
    else before.after = after;
    if (after === undefined) this.#last = before;
    else after.before = before;
    entry.isInTurn = false;
    entry.before = entry.after = undefined;
  }

  readonly #write = (): void => {
    this.#scheduled = false;
    const pipe = this.#pipe;
    if (this.#closed || pipe === undefined) return;
    this.#writing = true;
    if (pipe.writableLength === 0) this.#kept = 0;
    // Two, because an input can lie in another buffer than what goes in front of it, and many such take turns.
    let last: ArrayBufferLike | undefined;
    let before: ArrayBufferLike | undefined;
    pipe.cork();
    while (this.#first !== undefined && !pipe.writableNeedDrain && this.#kept < MOST_KEPT) {
      const entry = this.#first;
      this.#leave(entry);
      const frame = entry.frames[entry.next++]!;
      for (let i = 0; i < frame.length; i++) {
        const piece = frame[i]!;
        const { buffer } = piece;
        if (buffer !== last) {
          // A larger one is of one message, and was kept for that while it waited here.
          if (buffer !== before) this.#kept += Math.min(buffer.byteLength, SHARED_BYTES);
          before = last;
          last = buffer;
        }
        // "drain" does not come if the pipe has room by its own count.
        if (this.#kept >= MOST_KEPT && i === frame.length - 1) pipe.write(piece, this.#hasTaken);
        else pipe.write(piece);
      }
      if (entry.next < entry.frames.length) this.#toTheBack(entry);
      else this.#done(entry);
    }
    pipe.uncork();
    if (pipe.writableNeedDrain || this.#kept >= MOST_KEPT) this.fullSince ??= performance.now();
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
      if (--follower.waitsFor === 0 && follower.frames.length > 0) this.#toTheBack(follower);
    }
  }
}
