import { Buffer } from "node:buffer";
import * as fs from "node:fs"; // Not `{ statfsSync }`: Node before 18.15 has none, as in process.ts.
import { bytesOf, type Long } from "./protocol/index.ts";

/** Where Linux has a file system in memory. */
const DIRECTORY = "/dev/shm";
/** What `statfs` calls such a one. Any other would write the bytes of a run to a disk. */
const TMPFS = 0x01021994;
/** In the C library's headers, and not among Node's constants. It has `O_DIRECTORY` in it. */
const O_TMPFILE = 0o20000000 | fs.constants.O_DIRECTORY;

const MIB = 1024 * 1024;
/** The most all files of this service take together. A worker sees as much of its own. */
const MOST_BYTES = 256 * MIB;
/** They take at most one part of so many of the memory there is. */
const MEMORY_PART = 8;
const PAGE_BYTES = 4096;

const pagesOf = (bytes: number) => Math.ceil(bytes / PAGE_BYTES) * PAGE_BYTES;

/** The lengths of all files together. They never become shorter, so nothing takes more than this. */
let taken = 0;

/** What they may take. Nothing before it is known how much memory there is: their pages count toward the limit of a container. */
let most = 0;

/** `bytes` is what the machine has, or the smallest limit that holds for this service. The starter finds it. */
export function goByMemory(bytes: number): void {
  most = Math.min(MOST_BYTES, bytes / MEMORY_PART);
}

/** For the tests. */
export function bytesTaken(): number {
  return taken;
}

/** A part of a file that belongs to one run. */
export interface Place {
  readonly at: number;
  readonly length: number;
}

/**
 * A file in memory by which long bytes go to one worker, and never to another: the worker has it before its eyes for as
 * long as it lives, and may have been taken over. docs/protocol.md, "The file".
 */
export class BytesFile {
  /** Open for reading and writing. The worker gets one of its own that only reads. */
  readonly descriptor: number;
  #length = 0;
  /** Those in use, by where they are. */
  readonly #places: Place[] = [];
  #closed = false;

  private constructor(descriptor: number) {
    this.descriptor = descriptor;
  }

  /** Undefined where there is no such file system, or no more descriptors. */
  static make(): BytesFile | undefined {
    if (process.platform !== "linux") return undefined;
    try {
      if (fs.statfsSync(DIRECTORY).type !== TMPFS) return undefined;
      // Without a name from the start: nobody can open it by one, and it is gone when the last who has it ends.
      return new BytesFile(fs.openSync(DIRECTORY, O_TMPFILE | fs.constants.O_RDWR | fs.constants.O_EXCL, 0o600));
    } catch {
      return undefined;
    }
  }

  /** Copies them into the file, each to a place of its own. Undefined if there is no room for all of them. */
  put(long: readonly Long[]): Place[] | undefined {
    // First of all: this may throw.
    const contents = long.map(bytesOf);
    const places: Place[] = [];
    let end = 0;
    let before = 0;
    let at = 0;
    for (const { length } of contents) {
      const size = pagesOf(length);
      // First fit. Only a packed prefix can be passed over for good: the next part may fit a gap this one skipped.
      let skipped = false;
      while (before < this.#places.length) {
        const place = this.#places[before]!;
        if (place.at - at >= size) break;
        if (place.at !== at) skipped = true;
        at = pagesOf(place.at + place.length);
        before++;
      }
      if (at + size > MOST_BYTES) break;
      const place = { at, length };
      if (before === this.#places.length) this.#places.push(place);
      else this.#places.splice(before, 0, place);
      places.push(place);
      at += size;
      before++;
      end = Math.max(end, at);
      if (skipped) {
        before = 0;
        at = 0;
      }
    }
    // Nothing is written, and the file does not grow, before there is room for all: what it has once it keeps.
    const hasRoom = places.length === contents.length && this.#reach(end);
    if (hasRoom && contents.every((bytes, i) => this.#write(bytes, places[i]!))) return places;
    this.free(places);
    return undefined;
  }

  /** What was put there. */
  read({ at, length }: Place): Buffer {
    const bytes = Buffer.allocUnsafeSlow(length);
    for (let done = 0; done < length; ) {
      const read = fs.readSync(this.descriptor, bytes, done, length - done, at + done);
      if (read === 0) throw new Error("The file of a worker ends before a place in it does");
      done += read;
    }
    return bytes;
  }

  /**
   * Others may be written there from now on. So no thread of the worker may read there any more: the worker has said that
   * the run is over and its thread does not go on, or that it is back, or has never heard of the run, or is gone.
   */
  free(places: readonly Place[]): void {
    for (const place of places) this.#places.splice(this.#places.indexOf(place), 1);
  }

  /** The memory goes back when the worker is gone, too. */
  close(): void {
    if (this.#closed) return;
    this.#closed = true;
    fs.closeSync(this.descriptor);
    taken -= this.#length;
  }

  get isUsed(): boolean {
    return this.#places.length > 0;
  }

  /** For the tests: test/holds.ts has what must be true of it after every step. */
  get state() {
    return { length: this.#length, places: this.#places as readonly Place[], isClosed: this.#closed };
  }

  /** Whether the file is so long, or can be made so. Leaves others at least half of what memory there is for such files. */
  #reach(length: number): boolean {
    const more = length - this.#length;
    if (more <= 0) return true;
    if (taken + more > most) return false;
    try {
      const { bsize, blocks, bavail } = fs.statfsSync(DIRECTORY);
      if (taken + more > (blocks * bsize) / 2 || more > (bavail * bsize) / 2) return false;
      fs.ftruncateSync(this.descriptor, length);
    } catch {
      return false;
    }
    this.#length = length;
    taken += more;
    return true;
  }

  /** False if the system has no memory left for it. */
  #write(bytes: Uint8Array, { at, length }: Place): boolean {
    try {
      for (let done = 0; done < length; ) {
        const written = fs.writeSync(this.descriptor, bytes, done, length - done, at + done);
        if (written === 0) return false;
        done += written;
      }
      return true;
    } catch {
      return false;
    }
  }
}
