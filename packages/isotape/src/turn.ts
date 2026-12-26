/** How long the service reads from its workers before everything else has its turn. */
const TURN_MS = 4;
/** What Node reads from a pipe at once. If it gets that much, it reads on, up to 32 times, before anything else has its turn. */
const FULL_PIECE = 64 * 1024;
/** Reading less than a full piece begins a turn only if it took this long. So ordinary messages ask for no `setImmediate`. */
const WORTH_MS = 0.25;
/** Or once all that began none took this long together: many small ones hold up others too. Each `setImmediate` more costs the service time. */
const WORTH_TOGETHER_MS = 1;

/**
 * When the turn began in which the service reads now. One for all workers: together they hold up everyone. Undefined
 * while there is nothing to count.
 */
let since: number | undefined;
/**
 * How long the pieces took that began no turn, since the last one began. Whether others had their turn between them is not
 * known here: to find out would cost more than one turn too many for each `WORTH_TOGETHER_MS`.
 */
let uncounted = 0;
/** When the piece began that is read now, or was read last. */
let begun = 0;
/** Those that have a piece to read, in this order. */
const waiting: InTurn[] = [];
let isAsked = false;

/** Whether everything else is to have its turn. */
const isOver = (): boolean => performance.now() - (since ?? begun) >= TURN_MS;

/** This also keeps the service alive: a pipe that waits does not. */
function askForTurn(): void {
  if (isAsked) return;
  isAsked = true;
  setImmediate(nextTurn);
}

function nextTurn(): void {
  isAsked = false;
  const wasOver = since !== undefined && isOver();
  since = undefined;
  if (waiting.length === 0) return;
  askForTurn();
  // Whoever has asked for a turn meanwhile stands behind this call.
  if (wasOver) return;
  since = performance.now();
  do waiting.shift()!.goOn();
  while (waiting.length > 0 && !isOver());
}

/** What is asked of a pipe. */
interface Pipe {
  pause(): unknown;
  resume(): unknown;
}

/** Reads a piece, and gives back what is left of it if `isOver` said so in between. */
type Read = (piece: Buffer, isOver: () => boolean) => Buffer | undefined;

/**
 * Reads what comes from one pipe, and no longer than `TURN_MS` at a time together with all others. A piece that comes
 * after that waits, and its pipe with it. The first that waits is read first. A pipe goes behind the others once it has
 * taken its share of `TURN_MS`: so one whose pieces take no time does not wait each time for all whose pieces take long,
 * and when it does wait, it is for about one turn and a piece of each other one. In the worst order each has up to half a
 * turn before that piece.
 */
export class InTurn {
  readonly #pipe: Pipe;
  readonly #read: Read;
  #piece: Buffer | undefined;
  /**
   * How long its pieces took since it last went behind the others. A new one goes there when it first waits: otherwise
   * one new process after another could keep a pipe waiting for ever.
   */
  #spent = TURN_MS;

  constructor(pipe: Pipe, read: Read) {
    this.#pipe = pipe;
    this.#read = read;
  }

  take(piece: Buffer): void {
    if (waiting.length > 0) return this.#wait(piece);
    const now = performance.now();
    if (since !== undefined && now - since >= TURN_MS) this.#wait(piece);
    else this.#take(piece, now);
  }

  goOn(): void {
    const piece = this.#piece!;
    this.#piece = undefined;
    this.#take(piece, performance.now());
    if (this.#piece === undefined) this.#pipe.resume();
  }

  /** Whether it has a piece to read. The pipe may be closed by then. */
  get waits(): boolean {
    return this.#piece !== undefined;
  }

  #take(piece: Buffer, now: number): void {
    begun = now;
    const rest = this.#read(piece, isOver);
    const took = performance.now() - begun;
    this.#spent += took;
    if (since === undefined) {
      uncounted += took;
      if (piece.length >= FULL_PIECE || took >= WORTH_MS || uncounted >= WORTH_TOGETHER_MS) {
        // What came before counts too. If others had their turn in between, this one is shorter by that.
        since = begun + took - uncounted;
        uncounted = 0;
        askForTurn();
      }
    }
    if (rest !== undefined) this.#wait(rest);
  }

  #wait(piece: Buffer): void {
    this.#piece = piece;
    this.#pipe.pause();
    if (this.#spent < TURN_MS / (waiting.length + 1)) waiting.unshift(this);
    else {
      this.#spent = 0;
      waiting.push(this);
    }
    askForTurn();
  }
}
