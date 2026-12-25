import type { Socket } from "node:net";

/** What Node reads from a pipe at once. When it gets less, it goes on to other things by itself. */
const FULL_PIECE = 64 * 1024;

/** How long the service reads from its workers before everything else has its turn. */
const TURN_MS = 4;

/** When it began to read in this turn of the event loop. One for all workers: together they hold up everyone. */
let since: number | undefined;
/** Those it reads on from in the next turn. */
let waiting: Socket[] = [];

function nextTurn(): void {
  since = undefined;
  const pipes = waiting;
  waiting = [];
  for (const pipe of pipes) pipe.resume();
}

/**
 * Has `read` read this piece of a pipe. Node reads up to 32 full pieces of one pipe before anything else has its turn,
 * and a program can fill them with values that take long. So after `TURN_MS` a pipe waits for the next turn. Every pipe
 * has at least one piece read in each turn, however long the others took. A piece that is not full costs nothing here.
 */
export function readInTurn(pipe: Socket, piece: Buffer, read: (piece: Buffer) => void): void {
  if (piece.length < FULL_PIECE) return read(piece);
  if (since === undefined) {
    since = performance.now();
    // It keeps the service alive, because a pipe that waits does not.
    setImmediate(nextTurn);
  }
  read(piece);
  if (performance.now() - since < TURN_MS) return;
  waiting.push(pipe);
  pipe.pause();
}
