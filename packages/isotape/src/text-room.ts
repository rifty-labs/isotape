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
  /** Its place in the heap goes by this: never less than `bytes`, and made equal only when it matters who has the most. */
  rank: number;
  place: number;
}

/**
 * The room for source texts in the service itself. Each process has bounds of its own, but nothing bounds how many processes
 * and tenants there are, and at the heap limit of Node the service ends, with the runs of all. A text that has to leave
 * costs only time: it is sent again.
 */
export class TextRoom {
  readonly most: number;
  #bytes = 0;
  readonly #shares = new Map<string, Share>();
  /** A binary heap by `rank`. A run that takes its texts and brings them back moves nothing in it. */
  readonly #heap: Share[] = [];

  constructor(most: number) {
    this.most = most;
  }

  /** For the tests. */
  get state() {
    return { bytes: this.#bytes, shares: this.#shares, heap: this.#heap };
  }

  /** For a process that did not know the tenant until now. */
  join(tenant: string): Share {
    let share = this.#shares.get(tenant);
    if (share === undefined) {
      share = { tenant, texts: new Map(), bytes: 0, processes: 0, rank: 0, place: this.#heap.length };
      this.#shares.set(tenant, share);
      this.#heap.push(share);
    }
    share.processes++;
    return share;
  }

  /** The process has none of its texts any more. */
  leave(share: Share): void {
    if (--share.processes > 0) return;
    this.#shares.delete(share.tenant);
    const last = this.#heap.pop()!;
    if (last === share) return;
    this.#put(last, share.place);
    this.#up(last);
    this.#down(last);
  }

  keep(share: Share, text: Text, keeper: Keeper): void {
    share.texts.set(text, keeper);
    share.bytes += text.size;
    this.#bytes += text.size;
    if (share.bytes <= share.rank) return;
    share.rank = share.bytes;
    this.#up(share);
  }

  take(share: Share, text: Text): void {
    if (!share.texts.delete(text)) return;
    share.bytes -= text.size;
    this.#bytes -= text.size;
  }

  /** Whoever has the most gives way first: so a tenant with ever new texts pushes out its own, and not those of others. */
  makeRoom(): void {
    while (this.#bytes > this.most) {
      const [text, keeper] = this.#largest().texts.entries().next().value!;
      keeper.drop(text);
    }
  }

  #largest(): Share {
    for (;;) {
      const first = this.#heap[0]!;
      if (first.rank === first.bytes) return first;
      first.rank = first.bytes;
      this.#down(first);
    }
  }

  #put(share: Share, place: number): void {
    this.#heap[place] = share;
    share.place = place;
  }

  #up(share: Share): void {
    let { place } = share;
    while (place > 0) {
      const above = this.#heap[(place - 1) >> 1]!;
      if (above.rank >= share.rank) break;
      this.#put(above, place);
      place = (place - 1) >> 1;
    }
    this.#put(share, place);
  }

  #down(share: Share): void {
    const heap = this.#heap;
    let { place } = share;
    for (;;) {
      let next = 2 * place + 1;
      if (next + 1 < heap.length && heap[next + 1]!.rank > heap[next]!.rank) next++;
      if (next >= heap.length || heap[next]!.rank <= share.rank) break;
      this.#put(heap[next]!, place);
      place = next;
    }
    this.#put(share, place);
  }
}

/**
 * One for all of `Isotape` in this thread, since they share its heap. An eighth leaves the most of it to the service's own
 * data and to what runs hold.
 */
export const textRoom = new TextRoom(v8.getHeapStatistics().heap_size_limit / 8);
