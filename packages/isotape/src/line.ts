interface Place<T> {
  readonly item: T;
  order: number;
  /** Where it is in the heap. */
  at: number;
}

/**
 * Things in the order of a number. The first is at hand; to come, move or leave takes a few steps, however
 * many there are. A binary heap that knows where each thing is.
 */
export class Line<T> {
  readonly #heap: Place<T>[] = [];
  readonly #places = new Map<T, Place<T>>();

  get first(): T | undefined {
    return this.#heap[0]?.item;
  }

  get size(): number {
    return this.#heap.length;
  }

  /** In order, at the cost of a few steps for each that is taken. Nothing may change meanwhile. */
  *[Symbol.iterator](): Generator<T, undefined> {
    const next = new Line<Place<T>>();
    let place: Place<T> | undefined = this.#heap[0];
    while (place !== undefined) {
      for (const at of [2 * place.at + 1, 2 * place.at + 2]) {
        const below: Place<T> | undefined = this.#heap[at];
        if (below !== undefined) next.set(below, below.order);
      }
      yield place.item;
      place = next.first;
      if (place !== undefined) next.delete(place);
    }
  }

  /** Adds it, or moves it to this order. */
  set(item: T, order: number): void {
    let place = this.#places.get(item);
    if (place?.order === order) return;
    if (place === undefined) {
      place = { item, order, at: this.#heap.length };
      this.#places.set(item, place);
    }
    place.order = order;
    this.#settle(place);
  }

  delete(item: T): void {
    const place = this.#places.get(item);
    if (place === undefined) return;
    this.#places.delete(item);
    const last = this.#heap.pop()!;
    if (last === place) return;
    last.at = place.at;
    this.#settle(last);
  }

  /** Puts it where it belongs, from `at` up or down. */
  #settle(place: Place<T>): void {
    const heap = this.#heap;
    let { at } = place;
    for (let up = (at - 1) >> 1; at > 0 && heap[up]!.order > place.order; up = (at - 1) >> 1) {
      this.#put(heap[up]!, at);
      at = up;
    }
    for (;;) {
      let down = 2 * at + 1;
      if (down + 1 < heap.length && heap[down + 1]!.order < heap[down]!.order) down++;
      if (down >= heap.length || heap[down]!.order >= place.order) break;
      this.#put(heap[down]!, at);
      at = down;
    }
    this.#put(place, at);
  }

  #put(place: Place<T>, at: number): void {
    this.#heap[at] = place;
    place.at = at;
  }
}
