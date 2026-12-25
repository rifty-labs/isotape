/** Whoever has run alone in a process without coming near its bound shares processes again after so long. */
export const SOONEST_MS = 60_000;
/** Whoever has not, or has passed the bound alone, or was there again when a process of all did within that time, after so long. */
export const LATEST_MS = 600_000;

interface Entry {
  since: number;
  /** One of its runs had a process to itself since then, and that did not come near its bound. */
  ranWell: boolean;
  /** It has passed the bound alone, or come near it: it is known, and not one of several. */
  isKnown: boolean;
  /** It was in more than one process of all that did. Under one name nobody can do it every minute. */
  isAgain: boolean;
}

/**
 * The tenants whose runs get processes of their own for a while: a process of all in which they have ever had a run came past the
 * bound on its memory, and nobody can say whose doing that was, nor when. If it is one of them, it harms only itself from now on.
 * By what `numberOf` gives for them. If two share one, both are separated.
 *
 * Such a process never has a place in `maxProcesses`, see `mostProcesses`, so no run of anybody waits because of this. It costs
 * the start of a process for each run, so whoever proves to be harmless is free sooner.
 */
export class Separated {
  /** The oldest `since` first. */
  readonly #tenants = new Map<number, Entry>();

  get size(): number {
    return this.#tenants.size;
  }

  has(tenant: number, now = performance.now()): boolean {
    const entry = this.#tenants.get(tenant);
    if (entry === undefined) return false;
    const { since, ranWell, isKnown, isAgain } = entry;
    // Whoever is free sooner stays in the table as long as the others: it may be there again.
    if (now - since >= LATEST_MS) this.#tenants.delete(tenant);
    return now - since < (ranWell && !isKnown && !isAgain ? SOONEST_MS : LATEST_MS);
  }

  /** These had a run in a process of all that came past the bound. There can be 50,000 of them. */
  add(tenants: Iterable<number>, now = performance.now()): void {
    this.forget(now);
    for (const tenant of tenants) {
      const before = this.#tenants.get(tenant);
      this.#put(tenant, { since: now, ranWell: false, isKnown: before?.isKnown ?? false, isAgain: before !== undefined });
    }
  }

  /** A run of it that was the only one in its process is over. `isWell`: the process did not come near its bound. */
  ranAlone(tenant: number, isWell: boolean, now = performance.now()): void {
    this.forget(now);
    if (!isWell) return this.#put(tenant, { since: now, ranWell: false, isKnown: true, isAgain: false });
    const entry = this.#tenants.get(tenant);
    if (entry !== undefined) entry.ranWell = true;
  }

  /** Those whose time is over. Also called from time to time: there may never be another one. */
  forget(now: number): void {
    for (const [tenant, { since }] of this.#tenants) {
      if (now - since < LATEST_MS) break;
      this.#tenants.delete(tenant);
    }
  }

  /** As the last one. */
  #put(tenant: number, entry: Entry): void {
    this.#tenants.delete(tenant);
    this.#tenants.set(tenant, entry);
  }
}
