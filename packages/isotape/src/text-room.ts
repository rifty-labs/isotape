import * as v8 from "node:v8";
import type { Text } from "./process.ts";

/** The process that keeps a text. */
interface Keeper {
  /** It forgets the text, and calls `take`. */
  drop(text: Text): void;
}

/** What all processes together keep of one tenant. */
export interface Share {
  readonly tenant: string;
  /** The longest unused first. */
  readonly texts: Map<Text, Keeper>;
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
  /** Of all tenants, the longest unused first. */
  readonly #texts = new Map<Text, Keeper>();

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

  keep(share: Share, text: Text, keeper: Keeper): void {
    share.texts.set(text, keeper);
    this.#texts.set(text, keeper);
    this.#count(share, text.size);
  }

  take(share: Share, text: Text): void {
    if (!share.texts.delete(text)) return;
    this.#texts.delete(text);
    this.#count(share, -text.size);
  }

  #count(share: Share, bytes: number): void {
    this.#bytes += bytes;
    share.bytes += bytes;
    if (share.bytes > this.part) this.#large.add(share);
    else this.#large.delete(share);
  }

  /**
   * A tenant with ever new texts takes no more than its part from the others, and then pushes out its own. If nobody has more,
   * the text unused for longest leaves: else one customer could fill the room once, under many names with little each, and an
   * active neighbour with more than those would lose its text after every run.
   */
  makeRoom(): void {
    while (this.#bytes > this.most) {
      let largest: Share | undefined;
      for (const share of this.#large) if (largest === undefined || share.bytes > largest.bytes) largest = share;
      const [text, keeper] = (largest?.texts ?? this.#texts).entries().next().value!;
      keeper.drop(text);
    }
  }
}

/**
 * One for all of `Isotape` in this thread, since they share its heap. An eighth leaves the most of it to the service's own
 * data and to what runs hold.
 */
export const textRoom = new TextRoom(v8.getHeapStatistics().heap_size_limit / 8);
