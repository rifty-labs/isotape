/** Whoever has run alone in a process without coming near its bound shares processes again after so long. */
export const SOONEST_MS = 60_000;
/** Whoever has not, or has passed the bound alone, after so long. */
export const LATEST_MS = 600_000;

interface Entry {
  since: number;
  /** One of its runs had a process to itself since then, and that did not come near its bound. */
  ranWell: boolean;
  /** It has passed the bound alone, or come near it: it is known, and not one of several. */
  isKnown: boolean;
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
    if (now - entry.since < (entry.ranWell && !entry.isKnown ? SOONEST_MS : LATEST_MS)) return true;
    this.#tenants.delete(tenant);
    return false;
  }

  /** It had a run in a process of all that came past the bound. */
  add(tenant: number, now = performance.now()): void {
    this.#put(tenant, this.has(tenant, now) && this.#tenants.get(tenant)!.isKnown, now);
  }

  /** A run of it that was the only one in its process is over. `isWell`: the process did not come near its bound. */
  ranAlone(tenant: number, isWell: boolean, now = performance.now()): void {
    if (!isWell) return this.#put(tenant, true, now);
    if (this.has(tenant, now)) this.#tenants.get(tenant)!.ranWell = true;
  }

  #put(tenant: number, isKnown: boolean, now: number): void {
    // Who never comes again is not asked for.
    for (const [old, { since }] of this.#tenants) {
      if (now - since < LATEST_MS) break;
      this.#tenants.delete(old);
    }
    this.#tenants.delete(tenant);
    this.#tenants.set(tenant, { since: now, ranWell: false, isKnown });
  }
}
