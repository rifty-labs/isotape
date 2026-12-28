/** A way to run a program, as its documentation recommends. One file in `candidates/` for each. */
export interface Candidate {
  /**
   * Resolves as soon as the service has the result. Rejects if the program did not give one, with the candidate's own
   * words for it.
   */
  run(job: Job): Promise<Result>;
  /**
   * Takes trusted code that has to have run in the global scope before each program, and gives what the candidate can keep
   * of it: the state that the code left, its compiled form, or only the text, which then runs before every program.
   *
   * `used` is more of such code. It calls what programs will call, so that the engine has compiled that before the
   * candidate puts anything away. Only for one that `keepsUse` in `sides.ts`: elsewhere it would run for each program.
   */
  prepare(text: string, used?: string): Promise<unknown>;
  /** Keeps bytes that many programs get. Missing: they go in with each program, like any input. */
  keep?(bytes: Uint8Array): Promise<unknown>;
  close(): Promise<void>;
}

export interface Job {
  readonly tenant: string;
  readonly program: string;
  readonly input: unknown;
  readonly host: Readonly<Record<string, HostFunction>>;
  /** What `prepare` gave. */
  readonly prepared?: unknown;
  /** What `keep` gave. The program's input is these bytes, and `input` is `undefined`. */
  readonly kept?: unknown;
  readonly timeMs: number;
}

export type HostFunction = (value: unknown) => Promise<unknown>;

export interface Result {
  readonly value: unknown;
  /** Puts away what the run leaves. The service calls it once the clock has stopped. */
  readonly after?: () => void;
}
