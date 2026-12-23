/** What stands in line knows its neighbours, so that it can leave from anywhere at no cost. */
export interface Waiter {
  readonly order: number;
}

interface Place<T> {
  readonly waiter: T;
  before: Place<T> | undefined;
  after: Place<T> | undefined;
}

/** Waits in the order of `order`. */
export class Line<T extends Waiter> {
  readonly #places = new Map<T, Place<T>>();
  #first: Place<T> | undefined;
  #last: Place<T> | undefined;

  get first(): T | undefined {
    return this.#first?.waiter;
  }

  get empty(): boolean {
    return this.#first === undefined;
  }

  /** At the end, unless it comes back and stood further ahead before. */
  add(waiter: T): void {
    let before = this.#last;
    while (before !== undefined && before.waiter.order > waiter.order) before = before.before;
    const after = before === undefined ? this.#first : before.after;
    const place = { waiter, before, after };
    this.#places.set(waiter, place);
    if (before === undefined) this.#first = place;
    else before.after = place;
    if (after === undefined) this.#last = place;
    else after.before = place;
  }

  delete(waiter: T): boolean {
    const place = this.#places.get(waiter);
    if (place === undefined) return false;
    this.#places.delete(waiter);
    if (place.before === undefined) this.#first = place.after;
    else place.before.after = place.after;
    if (place.after === undefined) this.#last = place.before;
    else place.after.before = place.before;
    return true;
  }
}
