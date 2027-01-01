import * as v8 from "node:v8";
import type { Text } from "./process.ts";

/** The process that has a text. */
export interface Keeper {
  /** It forgets the text, and calls `take`. */
  drop(text: Text): void;
}

/** What all processes together keep of one tenant. */
export interface Share {
  readonly tenant: string;
  /** By their turns, the longest unused first. */
  readonly texts: Map<number, Text>;
  bytes: number;
  /** Processes that know the tenant. */
  processes: number;
}

/**
 * The room for source texts in the service itself. Each process has bounds of its own, but nothing bounds how many processes
 * and tenants there are, and at the heap limit of Node the service ends, with the runs of all. A text that has to leave
 * costs only time: it is sent again.
 */
export class TextRoom {
  readonly most: number;
  /** Who has more gives way first. */
  readonly part: number;
  #bytes = 0;
  readonly #shares = new Map<string, Share>();
  /** Those with more than `part`: only a few have room. */
  readonly #large = new Set<Share>();
  /** Of all tenants, by their turns, the longest unused first. */
  readonly #texts = new Map<number, Text>();
  /**
   * New each time a text is kept. A map of V8 has a deleted key in the way until it is made anew: with the text for a key, one that
   * is used again and again would search among all of its own old places, and the more there are the more texts others have.
   */
  #turn = 0;
  /** Starts of runs that are in the middle, of all pools. */
  #starting = 0;

  constructor(most: number) {
    this.most = most;
    this.part = most / 8;
  }

  /** For the tests. */
  get state() {
    return { bytes: this.#bytes, shares: this.#shares, large: this.#large, texts: this.#texts };
  }

  /** For a process that did not know the tenant until now. */
  join(tenant: string): Share {
    let share = this.#shares.get(tenant);
    if (share === undefined) {
      share = { tenant, texts: new Map(), bytes: 0, processes: 0 };
      this.#shares.set(tenant, share);
    }
    share.processes++;
    return share;
  }

  /** The process has none of its texts any more. */
  leave(share: Share): void {
    if (--share.processes === 0) this.#shares.delete(share.tenant);
  }

  keep(share: Share, text: Text): void {
    text.turn = ++this.#turn;
    share.texts.set(text.turn, text);
    this.#texts.set(text.turn, text);
    this.#count(share, text.size);
  }

  take(share: Share, text: Text): void {
    if (!share.texts.delete(text.turn)) return;
    this.#texts.delete(text.turn);
    this.#count(share, -text.size);
  }

  #count(share: Share, bytes: number): void {
    this.#bytes += bytes;
    share.bytes += bytes;
    if (share.bytes > this.part) this.#large.add(share);
    else this.#large.delete(share);
  }

  /**
   * A tenant with ever new texts takes from the others until it has as much as the one with the most, up to half of the room,
   * or only its part if nobody has more; then it pushes out its own. Texts leave whole, so it can take up to one text more.
   * docs/memory.md promises its part in all cases: #538. If nobody has more, the text unused for longest leaves: else one
   * customer could fill the room once, under many names with little each, and an active neighbour with more than those would
   * lose its text after every run.
   */
  makeRoom(): void {
    while (this.#starting === 0 && this.#bytes > this.most) {
      const from = this.#giving;
      // In one pass: each new one would go again over the gaps that the texts before have left in the map.
      for (const text of from.values()) {
        text.keeper.drop(text);
        if (this.#bytes <= this.most || this.#giving !== from) break;
      }
    }
  }

  /**
   * No text leaves in the middle of it. The run has chosen its texts and does not name them yet, and Node calls hooks of the
   * service at each write: one that cancels a run of another `Isotape` would have the texts of this one dropped.
   */
  start(change: () => void): void {
    this.#starting++;
    try {
      change();
    } finally {
      this.#starting--;
      this.makeRoom();
    }
  }

  /** Those of whom has to give way. */
  get #giving(): Map<number, Text> {
    let largest: Share | undefined;
    for (const share of this.#large) if (largest === undefined || share.bytes > largest.bytes) largest = share;
    return largest?.texts ?? this.#texts;
  }
}

/**
 * One for all of `Isotape` in this thread, since they share its heap. An eighth leaves the most of it to the service's own
 * data and to what runs hold.
 */
export const textRoom = new TextRoom(v8.getHeapStatistics().heap_size_limit / 8);
