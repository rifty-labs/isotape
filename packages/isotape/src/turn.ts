/** How long the service reads from its workers before everything else has its turn. */
const TURN_MS = 4;
/** What Node reads from a pipe at once. If it gets that much, it reads on, up to 32 times, before anything else has its turn. */
const FULL_PIECE = 64 * 1024;
/** Reading less than a full piece begins a turn only if it took this long. So ordinary messages ask for no `setImmediate`. */
const WORTH_MS = 0.25;

/**
 * When the turn began in which the service reads now. One for all workers: together they hold up everyone. Undefined
 * while there is nothing to count.
 */
let since: number | undefined;
/** When the piece began that is read now, or was read last. */
let begun = 0;
/** Those that have a piece to read, in this order. */
let waiting: InTurn[] = [];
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
 * taken `TURN_MS`: so one whose pieces take no time does not wait each time for all whose pieces take long.
 */
export class InTurn {
  readonly #pipe: Pipe;
  readonly #read: Read;
  #piece: Buffer | undefined;
  /** How long its pieces took since it last went behind the others. */
  #spent = 0;
  #isLast = false;

  constructor(pipe: Pipe, read: Read) {
    this.#pipe = pipe;
    this.#read = read;
  }

  take(piece: Buffer): void {
    if (this.#isLast) this.#read(piece, () => false);
    else if (waiting.length > 0 || (since !== undefined && isOver())) this.#wait(piece);
    else this.#take(piece);
  }

  goOn(): void {
    const piece = this.#piece!;
    this.#piece = undefined;
    this.#take(piece);
    if (this.#piece === undefined) this.#pipe.resume();
  }

  /** Its worker has ended. The pipe holds little more, and there may be no time to wait for: so all of it is read at once. */
  finish(): void {
    this.#isLast = true;
    const piece = this.#piece;
    if (piece === undefined) return;
    this.#piece = undefined;
    waiting = waiting.filter((other) => other !== this);
    this.#read(piece, () => false);
    this.#pipe.resume();
  }

  #take(piece: Buffer): void {
    begun = performance.now();
    const rest = this.#read(piece, isOver);
    const took = performance.now() - begun;
    this.#spent += took;
    if (since === undefined && (piece.length >= FULL_PIECE || took >= WORTH_MS)) {
      since = begun;
      askForTurn();
    }
    if (rest === undefined) return;
    if (this.#isLast) this.#read(rest, () => false);
    else this.#wait(rest);
  }

  #wait(piece: Buffer): void {
    this.#piece = piece;
    this.#pipe.pause();
    if (this.#spent < TURN_MS) waiting.unshift(this);
    else {
      this.#spent = 0;
      waiting.push(this);
    }
    askForTurn();
  }
}
