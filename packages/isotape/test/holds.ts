/**
 * What must hold in a pool after every step, whatever came before. Each line is a rule that a change of the pool can
 * break without any run showing it at once: more processes than allowed, a place given out twice, a run that is lost.
 */
import type { TestContext } from "node:test";
import type { State } from "../src/environment.ts";
import { Pool } from "../src/pool.ts";
import type { WorkerProcess } from "../src/process.ts";
import { Session } from "../src/protocol/index.ts";
import { Kind } from "../src/protocol/messages.ts";
import type { Run } from "../src/run.ts";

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
  const { maxRuns, maxRunsPerTenant, maxProcesses } = state.options;
  const processes = [...state.processes];

  // Places. Each has one process, and at most one that waits for it.
  const first = processes.filter(({ predecessor }) => predecessor === undefined);
  must(first.length <= maxProcesses, `${first.length} places are taken, of ${maxProcesses}`);
  must(processes.filter(({ isLaunched }) => isLaunched).length <= maxProcesses, "more processes live than may");
  must(state.replaced === processes.length - first.length, "`#replaced` is not the number of those that wait");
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
    const domain = state.domains.get(process.domain);
    must(isLeaving !== (domain?.process === process), "a process takes runs and is not found for them, or the reverse");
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
  let ready = 0;
  for (const [name, domain] of state.domains) {
    must(domain.tenants.size > 0 || domain.process !== undefined, "a domain is kept for nothing");
    if (domain.process !== undefined) must(state.processes.has(domain.process), "a domain has a process that is gone");
    let earliest: Run | undefined;
    let next: Run | undefined;
    let open = 0;
    for (const [tenant, { waiting: line, running }] of domain.tenants) {
      for (const run of line) {
        waiting.add(run);
        must(run.request.tenant === tenant && run.process === undefined, "a run waits in the wrong place");
        must(name === (state.options.shared ? "" : tenant), "a tenant is in the wrong domain");
      }
      const own = [...placed.keys()].filter(({ request }) => request.tenant === tenant).length;
      must(running === own, `a tenant has ${own} runs in processes, and ${running} are counted`);
      must(running <= maxRunsPerTenant, "a tenant is over its maximum");
      must(running > 0 || line.size > 0, "a tenant is kept for nothing");
      if (line.first === undefined) continue;
      if (line.first.order < (earliest?.order ?? Infinity)) earliest = line.first;
      if (running >= maxRunsPerTenant) continue;
      open++;
      if (line.first.order < (next?.order ?? Infinity)) next = line.first;
    }
    must(domain.ready.size === open && domain.next === next, "a domain does not know its next run");
    if (next !== undefined) ready++;
    if (domain.process !== undefined) {
      must(state.waitingFor(domain.process) === earliest, "it is not known which run waits for a process");
    }
  }
  must(state.ready.size === ready, "the line of the pool is not that of the domains with a next run");
  const line = [...state.ready];
  must(line.every((domain, i) => i === 0 || line[i - 1]!.order < domain.order), "the line of the pool has another order");
  for (const { request: { tenant } } of placed.keys()) {
    const domain = state.domains.get(state.options.shared ? "" : tenant);
    must(domain?.tenants.has(tenant) === true, "a tenant with a run is forgotten");
  }
  must(state.running === placed.size, `${placed.size} runs are in processes, and ${state.running} are counted`);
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
    const { runs, heapMiB, texts, textBytes, states, isReady, wasEnded, leavingSince, inSession, outbox } = process.state;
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
      const left = run.settled || run.cancelled ? 0 : run.request.limits.wallMs + SEND_MS;
      must(run.deadline <= now + left + LATE_MS, "nothing ends the process in time if a run does not end");
    }
    const owed = own.filter(({ settled }) => !settled).map(({ id }) => id);
    must(inSession.length === owed.length && owed.every((id) => inSession.includes(id)), "the session has other runs");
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
      if (kind === Kind.start) must(runs.get(id)?.settled !== true, "a settled run waits to be sent");
    }
    // The store let go of them when the pipe had a part. Few runs do that: a cancelled one, whose text began to go
    // out later, and one that is refused. Those keep no place, so many refused in a row could leave more than this for
    // a moment; it takes messages of 2 GiB, and the rounds do not refuse so many.
    must(left <= 2 * TEXT_BYTES, "texts that nothing names wait for the pipe, and more and more of them");
  }

  // The pool as a whole.
  if (state.isUpdatingSoon) return wrong;
  must(state.asked === 0, "something that was asked for is not done");
  must(state.next() === undefined, "a run could start, and nothing starts it");
  must(processes.length + state.setups.size === 0 || state.isLooking, "nothing looks for processes that are late");
  return wrong;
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
