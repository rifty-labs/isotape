/**
 * What must hold in a pool after every step, whatever came before. Each line is a rule that a change of the pool can
 * break without any run showing it at once: more processes than allowed, a place given out twice, a run that is lost.
 */
import type { TestContext } from "node:test";
import { bytesTaken, type Place } from "../src/bytes-file.ts";
import type { Child } from "../src/child.ts";
import type { Held } from "../src/held.ts";
import type { PoolOptions } from "../src/options.ts";
import { Pool } from "../src/pool.ts";
import { WorkerProcess } from "../src/process.ts";
import { Session } from "../src/protocol/index.ts";
import { ANSWER_WINDOW, CALL_ROOM, ENDED_ROOM, Kind, TAKEN_ROOM, WORN_OUT_ROOM } from "../src/protocol/messages.ts";
import type { Run } from "../src/run.ts";
import { numberOf } from "../src/tenant-number.ts";
import type { TextRoom } from "../src/text-room.ts";

const HEAP_MIB = 3584;
const HEAP_MARGIN_MIB = 48;
const TENANT_TEXT_BYTES = 8 * 1024 * 1024;
const TEXT_BYTES = 64 * 1024 * 1024;
const FILE_BYTES = 256 * 1024 * 1024;
const ANSWERS_IN_FILE = 64 * 1024 * 1024;
const LATE_MS = 10_000;
const SEND_MS = 30_000;

/** The rules that do not hold now. */
export function broken(pool: Pool): string[] {
  const wrong: string[] = [];
  const must = (holds: boolean, rule: string) => void (holds || wrong.push(rule));
  const { state } = pool;
  const { turns } = state;
  const { maxRuns, maxRunsPerTenant, maxProcesses } = state.options;
  const processes = [...state.processes];

  // Places. Each has one process, and at most one that waits for it.
  const first = processes.filter(({ predecessor }) => predecessor === undefined);
  const { spare } = state;
  const spares = spare === undefined ? 0 : 1;
  const taking = processes.filter(({ isLeaving }) => !isLeaving).length;
  must(taking <= maxProcesses, `${taking} processes take runs, of ${maxProcesses}`);
  // docs/api.md, "Processes and `keepReady`": also with all that take no more runs.
  const most = mostWithSpare(state.options, Math.max(maxProcesses, maxRuns + 1));
  must(first.length + spares <= most, `${first.length + spares} places are taken, of ${most}`);
  const live = processes.filter(({ isLaunched }) => isLaunched).length;
  must(live + spares <= most, "more processes live than may");
  // Until one that was started ahead is up, or gone, there is no other.
  must(spares + processes.filter(({ isSpareStart }) => isSpareStart).length <= 1, "two processes are started ahead");
  if (spare !== undefined) {
    const { child, wasGiven, has } = spare.state;
    must(!wasGiven, "a process that was given to a tenant is the spare one");
    must(processes.every((process) => process.state.child !== child), "the spare process is also a tenant's");
    must(child.isLaunched, "a spare process is kept that was not started");
    must(child.session.state.runs.length === 0, "the spare process has a run");
    // The greeting may still wait for the pipe.
    // And one environment, and the order to load it.
    must(child.outbox.waiting.length <= 3, "the spare process is sent something");
    must(has === undefined || has.state.isForNewTenants, "the spare process has an environment that is not for new tenants");
    must(!state.options.shared && state.options.idleProcessMs > 0 && state.options.keepReady !== "nothing", "there is a spare process where there may be none");
    must(!state.isClosing || !spare.isFree, "the pool closes and keeps a spare process");
  }
  const keptIn = new Map<unknown, number>();
  for (const room of new Set(processes.map((process) => process.state.room))) {
    must(isInOrder(room, keptIn), "the service counts its texts wrong, or has more than its room");
  }
  for (const process of processes) {
    const { predecessor, successor, isLaunched, isLeaving, idle, taken } = process;
    must(!process.isBeside || successor === undefined, "a process waits for a spare one that never was up");
    must(isLaunched === (predecessor === undefined), "a process waits to be launched and for nothing, or the reverse");
    if (predecessor !== undefined) {
      must(state.processes.has(predecessor), "a process waits for one that is gone");
      must(predecessor.successor === process, "a process waits for one that another waits for");
      must(predecessor.isLaunched && predecessor.state.wasEnded, "a process waits for one that does not end");
      must(successor === undefined, "a process waits for one that waits itself");
      must(!idle, "a process waits to be launched and has no run");
      must(!isLeaving || taken === 1, "a process that waits to be launched takes no runs, and is not for one alone");
    }
    if (successor !== undefined) must(successor.predecessor === process, "a process is replaced by one that does not wait");
    const isOpen = turns.open.get(process.domain)?.includes(process) === true;
    must(isLeaving !== isOpen, "a process takes runs and is not found for them, or the reverse");
  }

  // docs/neighbours.md, "Can a tenant wear out processes?": who has worn out a process of all has no part in the next one until that is gone.
  const marked = state.options.shared ? processes.flatMap(({ wornBy }) => wornBy ?? []) : [];
  must([...turns.marked].sort().join() === [...new Set(marked)].sort().join(), "others are marked than those that have worn out a process");
  for (const process of processes) must(process.wornBy === undefined || process.isLeaving, "a process is worn out and takes runs");

  // Runs. Each is in one place, and all counts agree with that.
  const placed = new Map<Run, WorkerProcess>();
  for (const process of processes) {
    for (const [id, run] of process.state.runs) {
      must(!placed.has(run), "a run is in two processes");
      must(run.process === process && run.id === id, "a run does not know its process");
      placed.set(run, process);
    }
  }
  const waiting = new Set<Run>();
  for (const [domain, open] of turns.open) {
    must(open.length > 0 && open.every((process) => state.processes.has(process) && process.domain === domain), "a process that is gone or another's takes runs");
    must(state.options.shared || open.length === 1, "a tenant has several processes that take its runs");
    must(processes.filter((process) => open.includes(process)).every((process, i) => process === open[i]), "the processes of all are not in the order they came");
  }
  if (turns.kept !== undefined) {
    const { tenant, process } = turns.kept;
    must(state.options.shared && process?.isLeaving !== true, "a process is kept for a run and takes none");
    must(turns.tenants.get(tenant.name) === tenant && tenant.next !== undefined, "a process is kept for a run that is not there");
    must(tenant.running === 0, "a process is kept for a tenant that has a run at work");
  }
  let inLine = 0;
  for (const [name, { waiting: own, next, running, turn }] of turns.tenants) {
    for (const run of own) {
      waiting.add(run);
      must(run.request.tenant === name && run.process === undefined, "a run waits in the wrong place");
      must(next === run || next!.order < run.order, "a later run of a tenant is its next");
    }
    const placedOwn = [...placed.keys()].filter(({ request }) => request.tenant === name).length;
    // One whose thread goes on, and that still has its place, counts once.
    const goOn = processes.flatMap(({ state: { runs, staying } }) => [...staying].filter(([id]) => !runs.has(id)));
    const left = goOn.filter(([, { tenant }]) => tenant === name).length;
    must(running === placedOwn + left, `a tenant has ${placedOwn} runs in processes and ${left} programs that go on, and ${running} are counted`);
    must(running <= maxRunsPerTenant, "a tenant is over its maximum");
    must(running > 0 || next !== undefined, "a tenant is kept for nothing");
    if (next === undefined) continue;
    inLine++;
    must(turn > 0, "a tenant waits and has no turn");
  }
  const line = [...turns.line];
  must(line.length === inLine, "the line is not that of the tenants with a run that waits");
  const sentAway = line.filter(({ next }) => next!.foundNoRoom || next!.handed - next!.neverUp >= 2);
  must([...turns.sentAway].length === sentAway.length && [...turns.sentAway].every((tenant, i) => tenant === sentAway[i]), "those that wait behind nobody are others than those whose next run was sent away");
  must(line.every((tenant) => turns.tenants.get(tenant.name) === tenant), "a tenant that is forgotten stands in line");
  must(line.every(({ turn }, i) => i === 0 || line[i - 1]!.turn < turn), "the line has another order than the turns");
  for (const { request: { tenant } } of placed.keys()) must(turns.tenants.has(tenant), "a tenant with a run is forgotten");
  must(turns.running === placed.size, `${placed.size} runs are in processes, and ${turns.running} are counted`);
  must(placed.size <= maxRuns, "more runs than `maxRuns`");
  for (const run of state.runs) {
    must(placed.has(run) !== waiting.has(run), "a run is nowhere, or waits and has a process");
    must(!run.settled || placed.has(run), "a run waits and is settled");
    if (placed.has(run)) continue;
    // Also one that a process handed back, or that was moved from a spare one: nothing it had there goes along.
    must(run.start === undefined && run.texts.length === 0 && run.lastAnswer === undefined, "a run that waits keeps messages of a process");
    must(run.openCalls + run.unstarted.length === 0, "a run that waits has host calls");
    must(run.untaken + run.takeable === 0, "a run that waits has been sent answers");
  }
  must(state.runs.size === placed.size + waiting.size, "a run is kept that the pool does not know");

  // Setups. Each started one has a process of its own.
  [...state.setups].forEach(({ isStarted }, place) => {
    must(isStarted === place < maxProcesses, "a setup has a process before its turn, or none though it is its turn");
  });

  // States and shared bytes. One is kept for as long as it is not released or a run needs it, and then nowhere.
  const users = new Map<Held, number>();
  for (const run of state.runs) for (const held of neededBy(run)) users.set(held, (users.get(held) ?? 0) + 1);
  const ofSpare = spare?.state.has?.state;
  const inProcesses = processes.flatMap((process) => [...process.state.held.keys()]);
  for (const held of new Set([...users.keys(), ...inProcesses, ...(ofSpare === undefined ? [] : [ofSpare])])) {
    const own = users.get(held) ?? 0;
    must(held.state.users === own, `${own} runs use a state or shared bytes, and ${held.state.users} are counted`);
    must(held.state.isHeld, "a run or a process has a state or shared bytes that are let go");
    must(!isLeftOver(held), "a state or shared bytes are kept that are released and that no run needs");
    must(held.holders.has(spare!) === (held === ofSpare), "a state is counted for the spare process that does not have it, or not counted");
    for (const holder of held.holders) {
      if (holder === spare) continue;
      const process = holder as WorkerProcess;
      must(state.processes.has(process), "a state or shared bytes are counted for a process that is gone");
      must(process.state.held.has(held), "a state or shared bytes are counted for a process that does not have them");
    }
  }

  // The files. A place is of one run, in the file of the process that has the run or its thread, and no process has the
  // file of another.
  const files = new Set<number>();
  let inFiles = 0;
  const none = { runs: new Map<number, Run>(), staying: new Map<number, { readonly places: readonly Place[] }>() };
  for (const { runs, staying, file } of [...processes.map(({ state }) => state), ...(spare === undefined ? [] : [{ ...none, file: spare.state.child.file }])]) {
    const owned = [...runs.values(), ...staying.values()].flatMap(({ places }) => places);
    if (file === undefined) {
      must(owned.length === 0, "a run has places in a file that is not there");
      continue;
    }
    must(!files.has(file.descriptor), "two processes have one file");
    files.add(file.descriptor);
    const { places, length, isClosed } = file.state;
    must(!isClosed, "a process has a file that is closed");
    must(places.length === owned.length && owned.every((place) => places.includes(place)), "the places of a file are not those of the runs");
    must(places.every(({ at }, i) => at % 4096 === 0 && at >= (i === 0 ? 0 : places[i - 1]!.at + places[i - 1]!.length)), "two places share bytes");
    must(places.every((place) => place.at + place.length <= length), "a place is behind the end of its file");
    inFiles += length;
  }
  // Also those of other pools and setups.
  must(inFiles <= bytesTaken() && bytesTaken() <= FILE_BYTES, "the files take more than is counted, or than they may");
  for (const run of state.runs) {
    const { places, answersInFile, process } = run;
    must(process !== undefined || places.length === 0, "a run without a process has places in a file");
    const answers = places.reduce((sum, { length }) => sum + length, 0) - (run.request.input.long.some(({ bytes }) => bytes === undefined) ? run.request.input.long.reduce((sum, { length }) => sum + length, 0) : 0);
    must(answers === answersInFile && answers <= ANSWERS_IN_FILE, "the answers for a run have more of the file than is counted, or than they may");
  }

  // What each process holds.
  const now = performance.now();
  for (const process of processes) {
    const { heapMiB, isReady } = process;
    const { runs, staying, tenants, texts, textBytes, held, wasEnded, session, outbox } = process.state;
    const own = [...runs.values()];
    const heap = own.reduce((sum, run) => sum + shareOf(run), 0);
    must(heap === heapMiB && heap <= HEAP_MIB, `the runs of a process have ${heap} MiB, and ${heapMiB} are counted`);
    must(!process.isFull || own.length > 0, "a process without runs has no room");
    const until = own.reduce((max, run) => {
      const { settled, cancelled, startedAt, stoppedAt, request } = run;
      must(settled || cancelled ? stoppedAt <= now : stoppedAt === Infinity, "when a run stopped is wrong");
      return Math.max(max, Math.min(startedAt + request.limits.wallMs, stoppedAt));
    }, 0);
    must(process.busyUntil === until, "`busyUntil` is not that of its runs");
    for (const one of held.keys()) must(one.holders.has(process), "a process has a state or shared bytes nobody knows of");
    if (wasEnded) continue;
    // From here on for those that go on.
    for (const run of own) {
      // One that is settled and stays has an answer that the worker has not taken.
      must(!run.settled || run.unsent > 0, "a settled run keeps its place for nothing");
      must(neededBy(run).every((one) => held.has(one)), "a run is in a process that does not have what it needs");
      const answers = run.heldAnswers.length;
      must(answers === 0 || !(run.settled || run.cancelled), "answers are kept for a run that takes none any more");
      must(answers === 0 || run.untaken >= ANSWER_WINDOW, "an answer waits, and the worker may have it");
      must(run.takeable <= run.untaken, "a program may take more than it was sent");
      if (!isReady) continue;
      const left = run.settled || run.cancelled ? 0 : run.request.limits.wallMs + (run.start?.sent === true ? 0 : SEND_MS);
      must(run.deadline <= now + left + LATE_MS, "nothing ends the process in time if a run does not end");
    }
    const owed = own.filter(({ settled }) => !settled).map(({ id }) => id);
    must(session.runs.length === owed.length, "the session has other runs");
    must(session.staying.join() === [...staying.keys()].join(), "the session knows of other programs that go on");
    // What a worker can make the service hold: no more than the limits of the runs it still has.
    for (const { id, calls, callsSize } of session.runs) {
      const run = runs.get(id);
      if (run === undefined || run.settled) {
        must(false, "the session has other runs");
        continue;
      }
      const { hostCalls, valueBytes } = run.request.limits;
      must(calls + run.unsent + run.heldAnswers.length <= hostCalls, "more calls are open than `hostCalls`");
      must(callsSize <= valueBytes, "the arguments of open calls are larger than `valueBytes`");
    }
    for (const { kind, id, bytes } of session.partial) {
      if (kind !== Kind.call && kind !== Kind.ended && kind !== Kind.taken) {
        // Once it is ready only `worn-out` can come in pieces of those that are about no run.
        const room = isReady ? (kind === Kind.wornOut && session.takesMore ? WORN_OUT_ROOM : 0) : ENDED_ROOM;
        must(id === 0 && bytes <= room, "a message about no run has too much room");
        continue;
      }
      must(owed.includes(id), `pieces of kind ${kind} are kept of a run that has ended`);
      const isAlone = session.partial.every((other) => other.id !== id || other.kind === kind);
      must(kind !== Kind.ended || isAlone, "the end of a run arrives in pieces, and so does something else about it");
      if (kind === Kind.taken) {
        must(bytes <= TAKEN_ROOM, "a `taken` has too much room");
        continue;
      }
      const limits = runs.get(id)?.request.limits;
      if (limits === undefined) continue;
      const most = limits.valueBytes + (kind === Kind.call ? CALL_ROOM : limits.outputBytes + ENDED_ROOM);
      must(bytes <= most, "a message that arrives in pieces has more room than the limits of its run");
    }
    const named = new Map(own.flatMap(({ texts }) => texts).map((text) => [text, 0]));
    for (const { texts, request } of own) {
      for (const text of texts) {
        named.set(text, named.get(text)! + 1);
        must(tenants.get(request.tenant) === text.tenant, "a run has a text that was sent for another tenant");
      }
    }
    let bytes = 0;
    let kept = 0;
    const ids = new Set<number>();
    must(process.state.numbers.size === tenants.size, "a process has other numbers than tenants");
    const { everSent, mostTenants } = process.state;
    must(everSent.size < mostTenants || process.isLeaving, "a process has had as many tenants as it may and takes runs");
    // Those that had a run on its way when the bound was reached.
    must(everSent.size < mostTenants + maxRuns, "a process has had more tenants than it may");
    for (const [name, tenant] of tenants) {
      must(process.state.numbers.has(tenant.number), "a tenant has a number that is free, or that of another one");
      const wasSent = own.some(({ request, start }) => request.tenant === name && start?.sent === true);
      must(!wasSent || everSent.get(tenant.number) === numberOf(name), "a process does not know whom it was sent");
      must(tenant.name === name, "a tenant is known by another name");
      const running = own.filter(({ request }) => request.tenant === name).length;
      must(tenant.runs === running, "a tenant has other runs than are counted");
      must(tenant.texts.size + running > 0, "a tenant is known and has no text and no run");
      let bytesOf = 0;
      let keptOf = 0;
      for (const [key, text] of tenant.texts) {
        ids.add(text.id);
        bytesOf += text.size;
        must(text.key === key && text.tenant === tenant, "a tenant has a text of another, or by another name");
        must(text.unsent === (named.get(text) ?? 0), "a text is kept for a run that is not there, or not for one that is");
        const isKept = texts.get(text.turn) === text;
        must(isKept === (text.unsent === 0), "a text is in the store and on its way, or neither");
        must((tenant.kept.get(text.turn) === text) === isKept, "a tenant has other texts to give up than the store");
        named.delete(text);
        if (text.unsent === 0) [keptOf, kept] = [keptOf + text.size, kept + 1];
      }
      bytes += keptOf;
      must([...tenant.kept.values()].every((text) => tenant.texts.get(text.key) === text), "a tenant is to give up a text it does not have");
      must(bytesOf === tenant.textBytes, "the texts of a tenant have another size than is counted");
      must(keptOf <= TENANT_TEXT_BYTES, "a tenant has more than its part of the store");
    }
    must(named.size === 0, "a run waits to be sent, and its text is not there");
    must(kept === texts.size, "a text is in the store, and its tenant does not have it");
    must((keptIn.get(process) ?? 0) === kept, "the service counts other texts of a process than that keeps");
    must(bytes === textBytes, "the texts have another size than is counted");
    must(bytes <= TEXT_BYTES, "texts stay beyond the store");
    const heldIds = new Set([...held.keys()].map(({ id }) => id));
    let left = 0;
    const answers = new Map<number, number>();
    for (const { frames, next } of outbox) {
      const header = frames[0]![0] as Buffer;
      const [kind, id] = [header.readUInt16LE(0), header.readUInt32LE(4)];
      if (kind === Kind.text && !ids.has(id)) {
        must(next > 0, "a text waits to be sent that is not in the store, and the pipe has none of it");
        left += header.readUInt32LE(8);
      }
      if (kind === Kind.environment || kind === Kind.bytes) {
        must(next > 0 || heldIds.has(id), "a state or shared bytes wait to be sent that no run needs");
      }
      // A `cancel` may cross the end of its run on the way. It is 12 bytes, and the worker drops it.
      if (kind === Kind.start || kind === Kind.answer) {
        must(runs.has(id), "a message of a run waits to be sent, and the run has no place");
      }
      if (kind === Kind.answer) answers.set(id, (answers.get(id) ?? 0) + 1);
      if (kind === Kind.start) must(runs.get(id)?.settled !== true, "a settled run waits to be sent");
    }
    must(own.every(({ id, unsent }) => unsent === (answers.get(id) ?? 0)), "a run has other answers on their way");
    // The store let go of them when the pipe had a part. Only runs that were cancelled while the pipe had no message in
    // part leave such texts: later a cancelled run keeps its place, and its texts. All of them were in the store at that
    // moment, so they are no more than fits there. Before the next such moment, the pipe has been given all of them.
    const store = state.options.shared ? TEXT_BYTES : TENANT_TEXT_BYTES;
    must(left <= store, "texts that nothing names wait for the pipe, and more and more of them");
  }

  // The pool as a whole.
  if (state.isUpdatingSoon) return wrong;
  must(state.asked === 0, "something that was asked for is not done");
  must(state.next() === undefined, "a run could start, and nothing starts it");
  const isAsked = [...turns.tenants.values()].some(({ next, running }) => next !== undefined && running < maxRunsPerTenant);
  must(taking > 0 || placed.size >= maxRuns || !isAsked, "all processes take no more runs, and one waits for them");
  must(processes.length + state.setups.size + spares === 0 || state.isLooking, "nothing looks for processes that are late");
  return wrong;
}

/** Whether its sums are right, and it knows who has more than a part. Notes in `keptIn` how many texts each process has. */
function isInOrder({ most, part, state: { bytes, shares, large, texts } }: TextRoom, keptIn: Map<unknown, number>): boolean {
  let [sum, count] = [0, 0];
  for (const share of shares.values()) {
    let own = 0;
    for (const [turn, text] of share.texts) {
      if (text.turn !== turn || texts.get(turn) !== text) return false;
      own += text.size;
      count++;
      keptIn.set(text.keeper, (keptIn.get(text.keeper) ?? 0) + 1);
    }
    if (own !== share.bytes || large.has(share) !== own > part) return false;
    sum += own;
  }
  return sum === bytes && bytes <= most && count === texts.size && [...large].every((share) => shares.get(share.tenant) === share);
}

/** So many processes, and one more where one may stand ready: that one, or the one that ends because it was given away. */
export function mostWithSpare({ shared, keepReady, idleProcessMs }: PoolOptions, processes: number): number {
  return processes + (keepReady !== "nothing" && !shared && idleProcessMs > 0 ? 1 : 0);
}

/** docs/protocol.md, "Heap". */
function shareOf({ request: { limits, environment } }: Run): number {
  return limits.heapMiB + HEAP_MARGIN_MIB + (environment?.wastedMiB ?? 0);
}

function neededBy({ request: { environment }, sharedBytes = new Set() }: Run): Held[] {
  return environment === undefined ? [...sharedBytes] : [environment, ...sharedBytes];
}

function isLeftOver({ state: { users, isReleased, isHeld }, holders }: Held): boolean {
  return isReleased && users === 0 && (isHeld || holders.size > 0);
}

/** The runs of a process that waited behind a full pipe, and since when it was full. */
interface Stuck {
  readonly fullSince: number | undefined;
  readonly runs: readonly Pick<Run, "id" | "start">[];
}

interface Seen {
  readonly wrong: string[];
  steps: number;
  /** Looks at places of a program that goes on, once its run has left the process. */
  kept: number;
  /** Looks now, between two steps: something may have changed, and the pool did not notice. */
  look(): void;
}

/** Looks at every pool after each of its steps, for as long as the test goes on. What is wrong is in the list. */
export function watchSteps(t: TestContext): Seen {
  const pools = new Set<Pool>();
  const released = new Map<Held, Pool>();
  const stuck = new WeakMap<WorkerProcess, Stuck>();
  /** The texts of each process when it was last seen, by their ids. */
  const textIds = new Map<WorkerProcess, { readonly pool: Pool; readonly ids: readonly number[] }>();
  /** Whose each process of the system is, from when it was given to a tenant. */
  const owners = new WeakMap<Child, WorkerProcess>();
  /** The environments that each process was sent, whoever had it then, by the ids of these. */
  const environments = new WeakMap<Session, Set<number>>();
  /** The environments of the runs that a tenant's process was given, also of those that were never sent. */
  const named = new WeakMap<WorkerProcess, Set<number>>();
  /** What the pool went by in its last step. */
  const busyUntil = new WeakMap<WorkerProcess, number>();
  const leavingSince = new WeakMap<WorkerProcess, number>();
  /** Those that had runs when they took no more. */
  const wereBusy = new WeakSet<WorkerProcess>();
  /** Those that took runs of anybody. */
  const wereOpen = new WeakSet<WorkerProcess>();
  /** Those with more processes than `maxProcesses`, and one with a spare one. */
  const haveMore = new WeakSet<Pool>();
  /** Of each run, in the process it is in. */
  const deadlines = new WeakMap<Run, { readonly handed: number; readonly deadline: number }>();
  /** What each run had of the file, by its id, until no thread of it can read there: seen from outside, whatever the process says. */
  const had = new WeakMap<WorkerProcess, Map<number, readonly Place[]>>();
  const seen: Seen = {
    wrong: [],
    steps: 0,
    kept: 0,
    look: () => {
      for (const pool of pools) {
        note(pool);
        if (pool.state.isUpdating || pool.state.isUpdatingSoon) continue;
        for (const process of pool.state.processes) {
          if (busyUntil.get(process) !== process.busyUntil) tell("the pool is not told that a process is idle at another time");
        }
      }
    },
  };
  const tell = (rule: string) => void (seen.wrong.length < 5 && !seen.wrong.includes(rule) && seen.wrong.push(rule));
  const note = (pool: Pool) => {
    if (pool.state.isUpdating) return;
    const { isClosing, options, processes, setups, spare } = pool.state;
    for (const process of processes) {
      const { child } = process.state;
      if ((owners.get(child) ?? process) !== process) tell("a process of one tenant is given to another");
      owners.set(child, process);
      // GOAL.md: whoever breaks V8 there must find nothing of others, also not what is only left in the memory.
      const own = named.get(process);
      for (const id of environments.get(child.session) ?? []) {
        if (own?.has(id) !== true) tell("a tenant has a process that was sent an environment that no run of this tenant there was called with");
      }
    }
    if (spare !== undefined && owners.has(spare.state.child)) tell("a process of a tenant is the spare one again");
    if (isClosing && processes.size + setups.size === 0 && spare === undefined) pools.delete(pool);
    else pools.add(pool);
    seen.steps++;
    broken(pool).forEach(tell);
    for (const [held, owner] of released) {
      if (owner !== pool || pool.state.isUpdatingSoon) continue;
      if (isLeftOver(held)) tell("a released state or shared bytes are kept that no run needs");
      if (held.state.isHeld) continue;
      released.delete(held);
      if (pool.ids.isUsed(held.id)) tell("a state or shared bytes are let go, and their id is not free");
    }
    for (const [process, { pool: owner, ids }] of textIds) {
      if (owner !== pool || processes.has(process)) continue;
      textIds.delete(process);
      // Another has none of them so soon: each id taken is the next higher one.
      if (ids.some((id) => pool.ids.isUsed(id))) tell("a process is gone, and the ids of its texts are not free");
    }
    for (const process of processes) {
      const ids = [...process.state.tenants.values()].flatMap(({ texts }) => [...texts.values()].map(({ id }) => id));
      textIds.set(process, { pool, ids });
    }
    for (const process of processes) {
      const { runs, staying, session, file } = process.state;
      const places = had.get(process) ?? new Map<number, readonly Place[]>();
      had.set(process, places);
      for (const [id, run] of runs) if (run.places.length > 0) places.set(id, [...run.places]);
      for (const id of places.keys()) if (!runs.has(id) && !session.staying.includes(id)) places.delete(id);
      for (const id of session.staying) {
        // The thread of such a one reads nothing there any more.
        if (staying.get(id)?.goesOn === false) continue;
        const own = places.get(id) ?? [];
        if (own.length > 0 && !runs.has(id)) seen.kept++;
        if (own.some((place) => !file!.state.places.includes(place))) tell("a place is free that a thread may still read");
      }
    }
    for (const process of processes) {
      const { fullSince, runs, wasEnded, leavingSince: now } = process.state;
      const since = leavingSince.get(process) ?? Infinity;
      if (since < Infinity && now !== since) tell("the 10 seconds of a process have begun, and their end moves");
      leavingSince.set(process, now);
      if (process.isLeaving && !process.idle) wereBusy.add(process);
      if (!process.isLeaving) wereOpen.add(process);
      if (process.wornBy !== undefined && !wereOpen.has(process)) tell("a tenant is marked for a process it had alone");
      const before = stuck.get(process);
      // Without its run, nothing would end a worker that reads a little now and then, and never enough.
      if (!wasEnded && fullSince !== undefined && before?.fullSince === fullSince) {
        // One that was sent has ended. Where a test lets the clock stand still, the pipe can have had room meanwhile.
        if (before.runs.some(({ id, start }) => !runs.has(id) && !start?.sent)) tell("a run is taken back though the pipe is full");
      }
      const unsent = fullSince === undefined ? [] : [...runs.values()].filter(({ start }) => start?.sent !== true).map(({ id, start }) => ({ id, start }));
      stuck.set(process, { fullSince, runs: unsent });
      for (const run of runs.values()) {
        const { handed, deadline } = run;
        const last = deadlines.get(run);
        if (last?.handed === handed && deadline > last.deadline) tell("the end of a run is put off");
        deadlines.set(run, { handed, deadline });
      }
    }
    const live = [...processes].filter(({ isLaunched }) => isLaunched);
    if (live.length + (spare === undefined ? 0 : 1) <= mostWithSpare(options, options.maxProcesses)) haveMore.delete(pool);
    else if (!haveMore.has(pool)) {
      // It may take a moment longer than these: of two that end at once, a new one takes the place of either.
      if (!live.some((process) => wereBusy.has(process))) tell("more than `maxProcesses`, and not because of those that take no more");
      haveMore.add(pool);
    }
  };
  const { update, run, close, released: release } = Pool.prototype;
  const { receive, loadEnvironment } = Session.prototype;
  const { start } = WorkerProcess.prototype;
  // Not `t.mock`, which keeps the arguments of every call.
  t.after(() => {
    Object.assign(Pool.prototype, { update, run, close, released: release });
    Object.assign(Session.prototype, { receive, loadEnvironment });
    WorkerProcess.prototype.start = start;
  });
  Session.prototype.loadEnvironment = function (id, state) {
    environments.set(this, (environments.get(this) ?? new Set()).add(id));
    return loadEnvironment.call(this, id, state);
  };
  WorkerProcess.prototype.start = function (run) {
    const { environment } = run.request;
    if (!named.has(this)) {
      // Its first one. A later one of the same step may name what this one does not.
      for (const id of environments.get(this.state.child.session) ?? []) {
        if (id !== environment?.id) tell("a process that was sent an environment goes to a tenant whose first run was called with another, or with none");
      }
      named.set(this, new Set());
    }
    if (environment !== undefined) named.get(this)!.add(environment.id);
    start.call(this, run);
  };
  Session.prototype.receive = function (...args) {
    const rest = receive.apply(this, args);
    // What a worker says may change what the pool would do, and the pool must have noticed.
    seen.look();
    return rest;
  };
  Pool.prototype.update = function (changed) {
    update.call(this, changed);
    note(this);
    if (!this.state.isUpdating) for (const process of this.state.processes) busyUntil.set(process, process.busyUntil);
  };
  Pool.prototype.released = function (held) {
    released.set(held, this);
    release.call(this, held);
  };
  Pool.prototype.close = async function (cancelRuns) {
    await close.call(this, cancelRuns);
    const { runs, setups, processes, spare } = this.state;
    if (runs.size + setups.size + processes.size > 0 || spare !== undefined) tell("the pool says it is closed, and something of it goes on");
  };
  Pool.prototype.run = function (request) {
    const result = (() => {
      try {
        return run.call(this, request);
      } catch (error) {
        if ([...this.state.runs].some((one) => one.request === request)) tell("a refused run is in the pool");
        throw error;
      }
    })();
    result.catch(() => {
      if ([...this.state.runs].some((one) => one.request === request && one.process === undefined)) {
        tell("a rejected run waits");
      }
    });
    return result;
  };
  return seen;
}
