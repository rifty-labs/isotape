/**
 * What must hold in a pool after every step, whatever came before. Each line is a rule that a change of the pool can
 * break without any run showing it at once: more processes than allowed, a place given out twice, a run that is lost.
 */
import type { TestContext } from "node:test";
import type { State } from "../src/environment.ts";
import { Pool } from "../src/pool.ts";
import type { WorkerProcess } from "../src/process.ts";
import { Session } from "../src/protocol/index.ts";
import { CALL_ROOM, ENDED_ROOM, Kind } from "../src/protocol/messages.ts";
import type { Run } from "../src/run.ts";
import { type Place, type Rules, toMakeRoom, type Turns, type Work } from "../src/schedule.ts";

const HEAP_MIB = 3584;
const HEAP_MARGIN_MIB = 48;
const TEXT_BYTES = 8 * 1024 * 1024;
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
  must(first.length <= maxProcesses, `${first.length} places are taken, of ${maxProcesses}`);
  must(processes.filter(({ isLaunched }) => isLaunched).length <= maxProcesses, "more processes live than may");
  for (const process of processes) {
    const { predecessor, successor, isLaunched, isLeaving, idle } = process;
    must(isLaunched === (predecessor === undefined), "a process waits to be launched and for nothing, or the reverse");
    if (predecessor !== undefined) {
      must(state.processes.has(predecessor), "a process waits for one that is gone");
      must(predecessor.successor === process, "a process waits for one that another waits for");
      must(predecessor.isLaunched && predecessor.state.wasEnded, "a process waits for one that does not end");
      must(successor === undefined, "a process waits for one that waits itself");
      must(!idle, "a process waits to be launched and has no run");
      must(!isLeaving, "a process that waits to be launched takes no runs");
    }
    if (successor !== undefined) must(successor.predecessor === process, "a process is replaced by one that does not wait");
    const isOpen = turns.open.get(process.domain) === process;
    must(isLeaving !== isOpen, "a process takes runs and is not found for them, or the reverse");
  }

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
  for (const process of turns.open.values()) must(state.processes.has(process), "a process that is gone takes runs");
  let inLine = 0;
  for (const [name, { waiting: own, next, running, turn }] of turns.tenants) {
    for (const run of own) {
      waiting.add(run);
      must(run.request.tenant === name && run.process === undefined, "a run waits in the wrong place");
      must(next === run || next!.order < run.order, "a later run of a tenant is its next");
    }
    const placedOwn = [...placed.keys()].filter(({ request }) => request.tenant === name).length;
    must(running === placedOwn, `a tenant has ${placedOwn} runs in processes, and ${running} are counted`);
    must(running <= maxRunsPerTenant, "a tenant is over its maximum");
    must(running > 0 || next !== undefined, "a tenant is kept for nothing");
    if (next === undefined) continue;
    inLine++;
    must(turn > 0, "a tenant waits and has no turn");
  }
  const line = [...turns.line];
  must(line.length === inLine, "the line is not that of the tenants with a run that waits");
  must(line.every((tenant) => turns.tenants.get(tenant.name) === tenant), "a tenant that is forgotten stands in line");
  must(line.every(({ turn }, i) => i === 0 || line[i - 1]!.turn < turn), "the line has another order than the turns");
  for (const { request: { tenant } } of placed.keys()) must(turns.tenants.has(tenant), "a tenant with a run is forgotten");
  must(turns.running === placed.size, `${placed.size} runs are in processes, and ${turns.running} are counted`);
  must(placed.size <= maxRuns, "more runs than `maxRuns`");
  for (const run of state.runs) {
    must(placed.has(run) !== waiting.has(run), "a run is nowhere, or waits and has a process");
    must(!run.settled || placed.has(run), "a run waits and is settled");
  }
  must(state.runs.size === placed.size + waiting.size, "a run is kept that the pool does not know");

  // Setups. Each started one has a process of its own.
  [...state.setups].forEach(({ isStarted }, place) => {
    must(isStarted === place < maxProcesses, "a setup has a process before its turn, or none though it is its turn");
  });

  // States. One is kept for as long as it is not released or a run needs it, and then nowhere.
  const users = new Map<State, number>();
  for (const { request: { environment } } of state.runs) {
    if (environment !== undefined) users.set(environment, (users.get(environment) ?? 0) + 1);
  }
  for (const environment of new Set([...users.keys(), ...processes.flatMap((process) => [...process.state.states.keys()])])) {
    const own = users.get(environment) ?? 0;
    must(environment.state.users === own, `${own} runs use a state, and ${environment.state.users} are counted`);
    must(environment.state.isHeld, "a run or a process has a state that is let go");
    must(!isLeftOver(environment), "a state is kept that is released and that no run needs");
    for (const holder of environment.holders) {
      must(state.processes.has(holder), "a state is counted for a process that is gone");
      must(holder.state.states.has(environment), "a state is counted for a process that does not have it");
    }
  }

  // What each process holds.
  const now = performance.now();
  for (const process of processes) {
    const { heapMiB, isReady, leavingSince } = process;
    const { runs, texts, textBytes, states, wasEnded, session, outbox } = process.state;
    const own = [...runs.values()];
    const heap = own.reduce((sum, { request }) => sum + request.limits.heapMiB + HEAP_MARGIN_MIB, 0);
    must(heap === heapMiB && heap <= HEAP_MIB, `the runs of a process have ${heap} MiB, and ${heapMiB} are counted`);
    const until = own.reduce((max, run) => {
      const { settled, cancelled, startedAt, stoppedAt, request } = run;
      must(settled || cancelled ? stoppedAt <= now : stoppedAt === Infinity, "when a run stopped is wrong");
      return Math.max(max, Math.min(startedAt + request.limits.wallMs, stoppedAt));
    }, 0);
    must(process.busyUntil === Math.min(until, leavingSince + LATE_MS), "`busyUntil` is not that of its runs");
    for (const environment of states.keys()) must(environment.holders.has(process), "a process has a state nobody knows of");
    if (wasEnded) continue;
    // From here on for those that go on.
    for (const run of own) {
      // One that is settled and stays has an answer that the worker has not taken.
      must(!run.settled || run.unsent > 0, "a settled run keeps its place for nothing");
      const { environment } = run.request;
      must(environment === undefined || states.has(environment), "a run is in a process that does not have its state");
      if (!isReady) continue;
      const left = run.settled || run.cancelled ? 0 : run.request.limits.wallMs + (run.start?.sent === true ? 0 : SEND_MS);
      must(run.deadline <= now + left + LATE_MS, "nothing ends the process in time if a run does not end");
    }
    const owed = own.filter(({ settled }) => !settled).map(({ id }) => id);
    must(session.runs.length === owed.length, "the session has other runs");
    // What a worker can make the service hold: no more than the limits of the runs it still has.
    for (const { id, calls, callsSize } of session.runs) {
      const run = runs.get(id);
      if (run === undefined || run.settled) {
        must(false, "the session has other runs");
        continue;
      }
      const { hostCalls, valueBytes } = run.request.limits;
      must(calls + run.unsent <= hostCalls, "more calls are open than `hostCalls`");
      must(callsSize <= valueBytes, "the arguments of open calls are larger than `valueBytes`");
    }
    for (const { kind, id, bytes } of session.partial) {
      if (kind !== Kind.call && kind !== Kind.ended) {
        // `hello`, `unavailable` and `leaving` are about no run.
        must(id === 0 && bytes <= ENDED_ROOM, "a message about no run has too much room");
        continue;
      }
      must(owed.includes(id), `pieces of kind ${kind} are kept of a run that has ended`);
      must(session.partial.every((other) => other.id !== id || other.kind === kind), "a call and the end of a run arrive in pieces at once");
      const limits = runs.get(id)?.request.limits;
      if (limits === undefined) continue;
      const most = limits.valueBytes + (kind === Kind.call ? CALL_ROOM : limits.outputBytes + ENDED_ROOM);
      must(bytes <= most, "a message that arrives in pieces has more room than the limits of its run");
    }
    let bytes = 0;
    const named = new Map(own.flatMap(({ texts }) => texts).map((text) => [text, 0]));
    for (const { texts } of own) for (const text of texts) named.set(text, named.get(text)! + 1);
    for (const text of texts.values()) {
      bytes += text.size;
      must(text.unsent === (named.get(text) ?? 0), "a text is kept for a run that is not there, or not for one that is");
      named.delete(text);
    }
    must(named.size === 0, "a run waits to be sent, and its text is not there");
    must(bytes === textBytes, "the texts have another size than is counted");
    // A run that waits to be sent brings what it needs, and makes room when it goes out.
    must(bytes <= TEXT_BYTES || own.some(({ texts }) => texts.length > 0), "texts stay beyond the store");
    const ids = new Set([...texts.values()].map(({ id }) => id));
    const stateIds = new Set([...states.keys()].map(({ id }) => id));
    let left = 0;
    const answers = new Map<number, number>();
    for (const { frames, next } of outbox) {
      const header = frames[0]![0] as Buffer;
      const [kind, id] = [header.readUInt16LE(0), header.readUInt32LE(4)];
      if (kind === Kind.text && !ids.has(id)) {
        must(next > 0, "a text waits to be sent that is not in the store, and the pipe has none of it");
        left += header.readUInt32LE(8);
      }
      if (kind === Kind.environment) must(next > 0 || stateIds.has(id), "a state waits to be sent that no run needs");
      // A `cancel` may cross the end of its run on the way. It is 12 bytes, and the worker drops it.
      if (kind === Kind.start || kind === Kind.answer) {
        must(runs.has(id), "a message of a run waits to be sent, and the run has no place");
      }
      if (kind === Kind.answer) answers.set(id, (answers.get(id) ?? 0) + 1);
      if (kind === Kind.start) must(runs.get(id)?.settled !== true, "a settled run waits to be sent");
    }
    must(own.every(({ id, unsent }) => unsent === (answers.get(id) ?? 0)), "a run has other answers on their way");
    // The store let go of them when the pipe had a part. Few runs do that: a cancelled one, whose text began to go
    // out later, and one that is refused. Those keep no place, so many refused in a row could leave more than this for
    // a moment; it takes messages of 2 GiB, and the rounds do not refuse so many.
    must(left <= 2 * TEXT_BYTES, "texts that nothing names wait for the pipe, and more and more of them");
  }

  // The pool as a whole.
  if (state.isUpdatingSoon) return wrong;
  must(state.asked === 0, "something that was asked for is not done");
  must(state.next() === undefined, "a run could start, and nothing starts it");
  must(toMakeRoom(state.options, turns, state.processes).length === 0, "a worn-out process has to make room, and nothing tells it");
  must(hasRoomToCome(state.options, turns, processes), "a run waits for a place, and a worn-out process of another tenant need not make room");
  must(processes.length + state.setups.size === 0 || state.isLooking, "nothing looks for processes that are late");
  return wrong;
}

/**
 * Whether places come free for all that wait for one, as far as worn-out processes can give them. For a pool in which
 * nothing can start. Apart from `toMakeRoom`: by counting, and not by who gets which.
 */
export function hasRoomToCome<R extends Work, P extends Place>(
  { maxRuns, maxProcesses, maxRunsPerTenant, shared }: Rules,
  { tenants, open }: Turns<R, P>,
  processes: readonly P[],
): boolean {
  const places = processes.filter(({ successor }) => successor === undefined);
  const busy = places.filter(({ idle, isEnding }) => !idle && !isEnding);
  const staying = busy.filter(({ leavingSince }) => leavingSince === Infinity);
  const worn = staying.filter(({ isWornOut }) => isWornOut);
  const coming = places.length - staying.length;
  const waiting = [...tenants.values()]
    .filter(({ name, next, running }) => next !== undefined && running < maxRunsPerTenant && !open.has(shared ? "" : name))
    .sort((a, b) => a.turn - b.turn);
  // With more processes than runs, one that waits has a place, and waits for a run to end.
  if (places.length < maxProcesses || maxProcesses > maxRuns) return true;
  if (shared) {
    const isHeld = waiting.some(({ name }) => worn.some(({ runs }) => [...runs].some(({ request }) => request.tenant !== name)));
    return coming > 0 || !isHeld;
  }
  // One whose last process stays waits for that, and one whose last process goes gets a place like all others.
  const needy = waiting.filter(({ name }) => !staying.some(({ domain }) => domain === name));
  const last = needy.findLastIndex(({ name }) => !busy.some(({ domain }) => domain === name));
  return worn.length === 0 || coming > last;
}

function isLeftOver({ state: { users, isReleased, isHeld }, holders }: State): boolean {
  return isReleased && users === 0 && (isHeld || holders.size > 0);
}

/** The runs of a process that waited behind a full pipe, and since when it was full. */
interface Stuck {
  readonly fullSince: number | undefined;
  readonly runs: readonly Run[];
}

interface Seen {
  readonly wrong: string[];
  steps: number;
  /** Looks now, between two steps: something may have changed, and the pool did not notice. */
  look(): void;
}

/** Looks at every pool after each of its steps, for as long as the test goes on. What is wrong is in the list. */
export function watchSteps(t: TestContext): Seen {
  const pools = new Set<Pool>();
  const released = new Map<State, Pool>();
  const stuck = new WeakMap<WorkerProcess, Stuck>();
  /** What the pool went by in its last step. */
  const busyUntil = new WeakMap<WorkerProcess, number>();
  const leavingSince = new WeakMap<WorkerProcess, number>();
  /** Of each run, in the process it is in. */
  const deadlines = new WeakMap<Run, { readonly handed: number; readonly deadline: number }>();
  const seen: Seen = {
    wrong: [],
    steps: 0,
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
    const { isClosing, processes, setups } = pool.state;
    if (isClosing && processes.size + setups.size === 0) pools.delete(pool);
    else pools.add(pool);
    seen.steps++;
    broken(pool).forEach(tell);
    for (const [environment, owner] of released) {
      if (owner !== pool || pool.state.isUpdatingSoon) continue;
      if (isLeftOver(environment)) tell("a released state is kept that no run needs");
      if (!environment.state.isHeld) released.delete(environment);
    }
    for (const process of pool.state.processes) {
      const { fullSince, runs, wasEnded } = process.state;
      const since = leavingSince.get(process) ?? Infinity;
      if (since < Infinity && process.leavingSince !== since) tell("the 10 seconds of a process have begun, and their end moves");
      leavingSince.set(process, process.leavingSince);
      const before = stuck.get(process);
      // Without its run, nothing would end a worker that reads a little now and then, and never enough.
      if (!wasEnded && fullSince !== undefined && before?.fullSince === fullSince) {
        if (before.runs.some(({ id }) => !runs.has(id))) tell("a run is taken back though the pipe is full");
      }
      const unsent = fullSince === undefined ? [] : [...runs.values()].filter(({ start }) => start?.sent !== true);
      stuck.set(process, { fullSince, runs: unsent });
      for (const run of runs.values()) {
        const last = deadlines.get(run);
        if (last?.handed === run.handed && run.deadline > last.deadline) tell("the end of a run is put off");
        deadlines.set(run, { handed: run.handed, deadline: run.deadline });
      }
    }
  };
  const { update, run, close, released: release } = Pool.prototype;
  const { receive } = Session.prototype;
  // Not `t.mock`, which keeps the arguments of every call.
  t.after(() => {
    Object.assign(Pool.prototype, { update, run, close, released: release });
    Session.prototype.receive = receive;
  });
  Session.prototype.receive = function (...args) {
    receive.apply(this, args);
    // What a worker says may change what the pool would do, and the pool must have noticed.
    seen.look();
  };
  Pool.prototype.update = function () {
    update.call(this);
    note(this);
    if (!this.state.isUpdating) for (const process of this.state.processes) busyUntil.set(process, process.busyUntil);
  };
  Pool.prototype.released = function (environment) {
    released.set(environment, this);
    release.call(this, environment);
  };
  Pool.prototype.close = async function (cancelRuns) {
    await close.call(this, cancelRuns);
    const { runs, setups, processes } = this.state;
    if (runs.size + setups.size + processes.size > 0) tell("the pool says it is closed, and something of it goes on");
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
