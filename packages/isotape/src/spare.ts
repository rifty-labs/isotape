import { Child, type ChildOwner } from "./child.ts";
import type { State } from "./environment.ts";
import type { Holder } from "./held.ts";
import type { Outgoing } from "./outbox.ts";
import type { HeapLimits } from "./protocol/index.ts";
import type { Starter } from "./starter.ts";

/** An environment that is loaded before there is a run for it, and the limits of the runs that find it loaded. */
export interface Ahead {
  readonly state: State;
  readonly limits: HeapLimits;
}

/**
 * A worker process that stands ready and belongs to nobody. No code of any guest has run in it, and it has been sent
 * nothing but the greeting and one environment of the service. It is given away once, and nothing brings it back: who has it is its
 * owner from then on.
 *
 * What a process was sent can be read in its memory by whoever breaks V8 there, also after it was forgotten. So one that was sent
 * an environment is for a tenant whose first run was called with the same one, or for nobody. That run may be cancelled before it is
 * sent, or a later one be faster. The tenant could have read the environment all the same.
 */
export class Spare implements ChildOwner, Holder {
  readonly #child: Child;
  readonly #onGone: (broke: boolean, had: State | undefined) => void;
  readonly #ahead: () => Ahead | undefined;
  /** What it was sent, and the message that has it loaded. */
  #has: { readonly state: State; readonly brings: Outgoing; readonly loads: Outgoing } | undefined;
  #given = false;
  #wasPassedOver = false;
  #ending = false;
  #retired = false;

  /**
   * `onGone` is called when it has ended, unless it was given away. `broke` if nobody asked for that, `had` is the environment that it
   * was sent. `ahead` is asked once, when it is up, what to load: it is not loaded again if that changes.
   */
  constructor(starter: Starter, onGone: (broke: boolean, had: State | undefined) => void, ahead: () => Ahead | undefined) {
    this.#onGone = onGone;
    this.#ahead = ahead;
    this.#child = new Child(starter, "later", this);
  }

  launch(): void {
    this.#child.launch();
    // Nobody waits for it, so the service may end.
    this.#child.keepsService(false);
  }

  /** Whether it can be given away at all. */
  get isFree(): boolean {
    return !this.#given && !this.#ending;
  }

  /**
   * Whether it can be given to the tenant whose first run starts from this environment, or from none. It need not be up yet: its
   * start has a lead over one that begins now. If it never is up, the runs it was given get another process.
   */
  isFor(environment: State | undefined): boolean {
    return this.isFree && (this.#has === undefined || this.#has.state === environment);
  }

  get isLaunched(): boolean {
    return this.#child.isLaunched;
  }

  /** Whether it is up. */
  get isReady(): boolean {
    return this.#child.isReady;
  }

  /** From now on it is this owner's alone, and so is the environment it has, with the message that brings it. */
  giveTo(owner: ChildOwner & Holder): { readonly child: Child; readonly has: readonly [State, Outgoing] | undefined } {
    if (!this.isFree) throw new Error("The spare process is not there to be given away");
    this.#given = true;
    this.#child.handTo(owner);
    this.#child.keepsService(true);
    if (this.#has === undefined) return { child: this.#child, has: undefined };
    const { state, brings, loads } = this.#has;
    this.#has = undefined;
    state.holders.delete(this);
    state.holders.add(owner);
    // Its first run comes now, so it is too late for that.
    this.#child.outbox.withdraw(loads);
    return { child: this.#child, has: [state, brings] };
  }

  /**
   * Another process was started for a tenant, because this one has an environment that the tenant's run is not from. The first
   * time it stays: the next one may fit. After two in a row it ends, so that there is one again that serves those who come.
   */
  passOver(): void {
    if (this.#has === undefined) return;
    if (this.#wasPassedOver) this.retire();
    this.#wasPassedOver = true;
  }

  /** The service has released the environment. So no tenant can come for this process any more. */
  release(): void {
    this.#has = undefined;
    this.retire();
  }

  /** Ends it, because nobody needs it. */
  retire(): void {
    if (!this.isFree) return;
    this.#retired = true;
    this.#child.end();
  }

  /** Ends it if it is late. Called from time to time. */
  check(now: number): void {
    this.#child.check(now, undefined);
  }

  /** For the tests: test/holds.ts has what must be true of it after every step. */
  get state() {
    return { child: this.#child, wasGiven: this.#given, has: this.#has };
  }

  ready(): void {
    const ahead = this.#ahead();
    if (ahead === undefined) return;
    const { state, limits } = ahead;
    const { session, outbox } = this.#child;
    const brings = outbox.send(state.bring(session), []);
    const loads = outbox.send(session.loadAhead(state.id, limits), [brings]);
    this.#has = { state, brings, loads };
    state.holders.add(this);
  }

  /** That can only be `leaving` or `worn-out`: the session refuses all that is about a run. */
  message(): void {
    this.#child.end();
  }

  /** It is given no values. */
  sharedBytesId(): undefined {}

  ending(): void {
    this.#ending = true;
  }

  gone(): void {
    this.#has?.state.holders.delete(this);
    this.#onGone(!this.#retired, this.#has?.state);
  }
}
