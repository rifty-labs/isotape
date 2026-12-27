import { createHash, randomUUID } from "node:crypto";
import { type BigIntStats, constants, type Stats } from "node:fs";
import { type FileHandle, lstat, mkdir, open, readdir, readlink, rename, stat, unlink } from "node:fs/promises";
import { isAbsolute, join } from "node:path";
import { badOption, IsotapeError } from "./errors.ts";
import { inNoContext } from "./launch.ts";
import type { Prepare } from "./protocol/index.ts";
import { MAX_BODY } from "./protocol/wire.ts";
import type { Prepared } from "./setup.ts";
import type { Output } from "./types.ts";

/*
 * A file: the mark, the hash of all that follows it, the length of the head, the head as JSON, the state. The hash finds a
 * file that is cut short or damaged. It is no protection from someone who can write here, and nothing is: V8 believes
 * every byte of a state. That is what the checks of the directory are for.
 */
const MARK = Buffer.from("isotape\x01", "latin1");
const HASH_BYTES = 32;
/** Where what is hashed begins. */
const HASHED = MARK.length + HASH_BYTES;
const HEAD = HASHED + 4;
/** A state, and more than what a setup can have printed takes as JSON. */
const MOST_FILE_BYTES = MAX_BODY + 16 * 1024 * 1024;
/** All files together. */
const MOST_BYTES = 4 * 1024 ** 3;
/** What is read, hashed or written in one go: the event loop waits for the hashing. */
const PIECE = 1024 * 1024;
/** As many as Linux follows. */
const MOST_LINKS = 40;

/** Whoever writes a file does so at least this often. One that is not whole and older was left by a service that was killed. */
const WRITES_MS = 60_000;
/** How the name of a file ends that is not whole yet. */
const UNFINISHED = ".new";

const NAME = /^[0-9a-f]{64}\.state(\.[0-9a-f-]{36}\.new)?$/;

/** Callers that saw the same worker keep sharing its check even if the next caller sees a new one. */
interface WorkerBuild {
  readonly identity: string;
  requested: number;
  hashing?: Promise<string | undefined>;
  calls: number;
  value?: string;
}

type WorkerFile = Pick<WorkerBuild, "identity" | "value">;

/** Reads of one path between completed setups. Callers still reading an older
 * file keep its checks, even if another pool replaced it more than once. */
interface FileReads {
  readonly file: string;
  readonly key: string;
  active?: SharedRead;
  unverified?: WeakMap<WorkerFile, Set<string>>;
}

/** The name as it was when a shared read failed. A replacement can be tried afresh. */
interface FailedRead {
  readonly failed: true;
  /** Undefined means absent. Null means even the name check failed. */
  readonly identity: StateIdentity;
}

/** After a shared failure retry only a different file. */
type Retry = "never" | "if shared" | "once" | FailedRead;
type Reading = Promise<Awaited<ReturnType<typeof read>> | FailedRead>;
/** A hint for ordering results and retries. A hit always checks the opened file. */
type WrittenFile = Pick<BigIntStats, "dev" | "ino" | "birthtimeNs"> & { path: string };

type SavedFile = Prepared & { file: WrittenFile };

interface SharedRead {
  readonly previous?: WrittenFile;
  /** Number of files saved or recovered when a second caller joined this read. */
  joinedAt?: number;
  retry: Retry;
  readonly result: Reading;
}
type StateIdentity = string | undefined | null;
interface SavedState {
  readonly info: BigIntStats;
  readonly head: Head;
  readonly state: Uint8Array;
  readonly digest: Buffer;
}
type Lookup = SavedState | StateIdentity | FailedRead;

interface Head {
  /** Of the setup. Also the name of the file, which anyone who moves files about can change. */
  readonly key: string;
  /** The hash of the worker's program file: V8, its flags, the architecture and isotape are all in there. */
  readonly build: string;
  /** What the system said of that program file. While it says the same, nobody has to read all of it. */
  readonly worker: string;
  readonly output: Output;
}

/**
 * Keeps what setups gave in files, for the next start of the service. Only bytes that came from the process of a setup
 * get there, and no program ever ran in one.
 */
export class Keeper {
  readonly #directory: string;
  readonly #worker: string;
  readonly #mostBytes: number;
  /** Both an active prepare and a worker stat that has not returned can need a previous build. */
  readonly #builds = new Map<string, WorkerBuild>();
  #checking = 0;
  #requests = 0;
  #verified?: WorkerBuild;
  #lastSaved?: WrittenFile;
  /** When the last one is over that was asked for, whether it was written or not. */
  #lastWrite: Promise<void> = inNoContext(() => Promise.resolve());
  /** Only callers of the same resolved file can use a setup saved while they check the old file. */
  readonly #pending = new Map<string, {
    calls: number;
    writes: number;
    reads: FileReads;
    /** What the latest active setup is replacing. Null if the open failed. */
    replacing?: StateIdentity;
    /** Only calls already in progress can use this result after a failed read or a hit on the old file. */
    saved?: SavedFile & { worker: string; build: string; remaining: number; readFailedTwice: boolean };
    making?: Promise<string>;
    earlier?: Set<Promise<string>>;
  }>();
  #hasWarned = false;
  #isCancelled = false;

  /** `directory` is absolute, `worker` the program file that makes and loads the states. */
  constructor(directory: string, worker: string, mostBytes = MOST_BYTES) {
    this.#directory = directory;
    this.#worker = worker;
    this.#mostBytes = mostBytes;
  }

  /** What takes long is not begun any more: to read a file, to write one, to hash the program of the worker. Each asks first. */
  cancel(): void {
    this.#isCancelled = true;
  }

  /**
   * What is kept of this setup. Or else what `setUp` gives, which is kept from then on. If an equal one goes on, this waits for its
   * file, and sets up by itself if there is none.
   */
  async get(request: Prepare, setUp: () => Promise<Prepared>): Promise<Prepared> {
    const directory = await safeDirectory(this.#directory).catch((error) => {
      // It is not there and cannot be made now. Then nothing can be wrong with what is in it either.
      if (!isFull(error.cause)) throw error;
      this.#warn(error.cause);
    });
    if (directory === undefined) return setUp();
    const order = ++this.#requests;
    this.#checking++;
    const identity = await this.#lookAtWorker();
    this.#checking--;
    // `setUp` will say what is wrong with it.
    if (identity === undefined) {
      this.#forgetUnused();
      return setUp();
    }
    const key = createHash("sha256").update(JSON.stringify([request.trustedCode, request.modules, request.limits])).digest("hex");
    const file = join(directory, `${key}.state`);
    let worker = this.#builds.get(identity);
    if (!worker) this.#builds.set(identity, (worker = { identity, calls: 0, requested: 0 }));
    worker.calls++;
    this.#forgetUnused();
    let pending = this.#pending.get(file);
    if (pending === undefined) this.#pending.set(file, (pending = { calls: 0, writes: 0, reads: { file, key } }));
    pending.calls++;
    const { writes: initialWrites, reads: initialReads } = pending;
    let ours: Promise<string> | undefined;
    let waited = false;
    let rechecked = false;
    let waitingForRepair = false;
    let failedRead: FailedRead | undefined;
    let writesAtReadError: number | undefined;
    let beforeError: StateIdentity = null;
    let miss: StateIdentity = null;
    try {
      let found: Lookup;
      for (;;) {
        const { reads, writes } = pending;
        const afterError = writesAtReadError === writes;
        // An open error gives us no handle. Before trying again, remember the name's
        // identity so a second error cannot hide a replacement made during that open.
        // A group already knows the previous identity. It can check for a change once
        // in the shared retry instead of delaying each caller with a separate check.
        const checkName: boolean = miss !== null || (afterError && !failedRead);
        const before: StateIdentity = checkName && !this.#isCancelled ? await stateIdentity(file) : null;
        // Another pool can save a replacement even if our write failed.
        const changed: boolean = beforeError !== null && before !== null && before !== beforeError;
        const canRetryAlone: boolean = writes !== initialWrites || (reads !== initialReads && (!afterError || changed));
        const saved = writes !== initialWrites ? pending.saved : undefined;
        const sameWorker = saved?.worker === worker.identity;
        // The scan before the write may already have tried to read a replacement
        // twice. Those waiting on the same worker can take the successful setup.
        if (failedRead && saved?.readFailedTwice && sameWorker && pending.writes === writes && !this.#isCancelled) {
          return { bytes: saved.bytes, output: { ...saved.output } };
        }
        // A failed open on a missing file already spent one attempt. An ordinary
        // miss leaves both the open and its retry for the replacement.
        const lastAttempt = sameWorker && failedRead && failedRead.identity === undefined;
        const retryRead: Retry = lastAttempt ? "never" : canRetryAlone ? "once" : failedRead ?? "if shared";
        if (!afterError && retryRead === "if shared" && !this.#isCancelled && (pending.making || pending.earlier?.size)) {
          // Use the file that prompted the setup. If it could not be opened,
          // check the name before opening it ourselves. An error can arrive after a repair.
          beforeError = pending.making && pending.replacing !== null ? pending.replacing : await stateIdentity(file);
        }
        found = miss !== null && before === miss ? miss : await this.#find(reads, worker, order, retryRead);
        // The name was absent when these callers first failed to open it.
        // If their shared retry also failed, give them one last attempt on
        // the newly saved file. They can still share that read.
        if (saved && !waitingForRepair && beforeError === undefined && found && typeof found === "object" && "failed" in found) {
          found = await this.#find(reads, worker, order, "never");
        }
        if (found && typeof found === "object" && !("failed" in found)) {
          // Only prefer a repair that still owns the name. If another local
          // write finishes during the check, the result may already be stale.
          // Refresh once so a stream of writes cannot keep this caller waiting.
          const checking = pending.writes;
          if (checking !== writes && pending.saved?.build === found.head.build && !this.#isCancelled) {
            let current = await stateInfo(file);
            if (pending.writes !== checking && !this.#isCancelled) current = await stateInfo(file);
            const repair = pending.saved;
            if (repair?.build === found.head.build && !this.#isCancelled) {
              // If the check failed, prefer a verified hit unless it was already unlinked.
              const useRepair = current === null ? found.info.nlink === 0n : current && sameFile(repair.file, file, current);
              if (useRepair) return { bytes: repair.bytes, output: { ...repair.output } };
            }
          }
          return { bytes: found.state, output: { ...found.head.output } };
        }
        // Count a miss or a shared failure even on the last attempt. An
        // independent open error alone still leaves the caller to set up.
        if (found !== null) waitingForRepair = true;
        // A saved file may have been evicted before its waiters could open it.
        // A file we actually checked and rejected still requires a new setup.
        if (waitingForRepair && saved && typeof found !== "string" && pending.writes === writes && !this.#isCancelled) {
          // A moved worker can still have the same build. The file can be
          // replaced and the pool can close while the program is being hashed.
          const matches = sameWorker || saved.build === (this.#requestedBuild(worker, order) ?? await this.#checkedBuild(worker));
          if (matches && pending.writes === writes && !this.#isCancelled) {
            return { bytes: saved.bytes, output: { ...saved.output } };
          }
        }
        if (typeof found === "object") {
          writesAtReadError = writes;
          if (found) {
            failedRead = found;
            beforeError = found.identity;
            found = found.identity;
          } else found = before;
        }
        // A successful write can replace the file even while we check a previous repair.
        if (pending.writes !== writes) {
          miss = null;
          continue;
        }
        // Look again after an overlapping failure without using up the wait for an active
        // setup. Without a file identity, retry a read error only once.
        if (pending.reads !== reads && !this.#isCancelled && (found !== null || !afterError)) {
          miss = rechecked || waited ? found : null;
          rechecked = true;
          continue;
        }
        if (waited) break;
        const making = pending.making ?? pending.earlier?.values().next().value;
        if (making === undefined) break;
        waited = (await making) === worker.identity;
        miss = rechecked && pending.writes === writes ? found : null;
      }
      const made = this.#make(directory, file, key, worker, order, setUp, failedRead !== undefined);
      ours = made.then(
        () => worker.identity,
        () => worker.identity,
      );
      // Only after a failure can several setups run at once. Any of them may finish first.
      if (pending.making !== undefined) (pending.earlier ??= new Set()).add(pending.making);
      pending.replacing = found;
      pending.making = ours;
      return await made;
    } finally {
      // A caller may still be checking metadata after the read ended. Even if our write failed,
      // it needs a fresh look for another pool's file.
      if (ours !== undefined) {
        if (pending.calls > 1) pending.reads = { file, key };
        if (pending.making === ours) delete pending.making;
        else pending.earlier?.delete(ours);
      }
      // Later calls neither use nor prolong the life of the last saved state.
      if (pending.writes !== initialWrites && pending.saved && --pending.saved.remaining === 0) delete pending.saved;
      if (--pending.calls === 0) this.#pending.delete(file);
      if (--worker.calls === 0) this.#forgetUnused();
    }
  }

  /** Sets up and saves the result, unless another pool has repaired the file. */
  async #make(
    directory: string,
    file: string,
    key: string,
    worker: WorkerBuild,
    order: number,
    setUp: () => Promise<Prepared>,
    recheck: boolean,
  ): Promise<Prepared> {
    const settingUp = setUp();
    // Meanwhile, since the setup has a process of its own. Not before: `setUp` throws if there is to be none.
    const hashing = this.#requestedBuild(worker, order) ?? this.#build(worker);
    const prepared = await settingUp;
    try {
      const build = await hashing;
      // Asked last. If somebody has installed another one, nobody knows which of the two made the state.
      if (build !== undefined && (await this.#lookAtWorker()) === worker.identity) {
        const head = { key, build, worker: worker.identity, output: prepared.output };
        return (await this.#write(directory, file, head, prepared.bytes, recheck)) ?? prepared;
      }
    } catch (error) {
      this.#warn(error);
    }
    return prepared;
  }

  #startRead(reads: FileReads, worker: WorkerBuild, retry: Retry): SharedRead {
    const current: SharedRead = {
      previous: this.#lastSaved,
      retry,
      result: read(reads, worker)
        // Retry only for the original callers. Later ones may already have a readable replacement.
        .finally(() => {
          if (reads.active === current) delete reads.active;
        })
        .catch((error): Reading => this.#retry(reads, worker, current.retry, current.joinedAt, error)),
    };
    reads.active = current;
    return current;
  }

  async #join(reading: SharedRead, reads: FileReads, worker: WorkerBuild, retry: Retry, shareReplacement = true): Reading {
    const { file } = reads;
    const pending = this.#pending.get(file)!;
    reading.joinedAt ??= pending.writes;
    // One fresh caller is enough to allow the group a retry.
    if (reading.retry === "never" || retry === "once") reading.retry = retry;
    else if (typeof reading.retry === "object") {
      if (retry === "if shared") reading.retry = retry;
      else if (typeof retry === "object" && retry.identity !== reading.retry.identity) reading.retry = "once";
    }
    const info = await stateInfo(file);
    const current = info && stateIdentityOf(info);
    let shared;
    try {
      shared = await reading.result;
    } catch (error) {
      if (!isOfSystem(error)) throw error;
      if (error instanceof ReadError) return { failed: true, identity: error.identity };
      // The denial can reach us after another pool has replaced the file.
      // Only skip a retry if we recognize a file saved before this open.
      const known = info && sameFile(reading.previous, file, info);
      return { failed: true, identity: known ? current : null };
    }
    // A local write during a failed read sends all the original callers back to
    // check the saved file. Otherwise they must have seen the same file or absence.
    if (shared?.identity === current || (shared && "failed" in shared && pending.writes !== reading.joinedAt)) return shared;
    if (this.#isCancelled) return undefined;
    // This caller already joined a read. Keep its retry even if nobody joins the next one.
    if (retry === "if shared") retry = "once";
    // A touch for eviction can change the times for many callers at once. Share the next read too.
    if (current !== null && shareReplacement) {
      const next = reads.active;
      return next ? this.#join(next, reads, worker, retry, false) : this.#startRead(reads, worker, retry).result;
    }
    try {
      return await read(reads, worker);
    } catch (error) {
      return this.#retry(reads, worker, retry, undefined, error);
    }
  }

  /** Open directly. Only a replacement can have a retry of its own. */
  async #retry(
    reads: FileReads,
    worker: WorkerBuild,
    retry: Retry,
    joinedAt: number | undefined,
    error: unknown,
  ): Reading {
    const { file } = reads;
    if (!isOfSystem(error) || this.#isCancelled || retry === "never") throw error;
    if (retry === "once") return read(reads, worker);
    if (retry === "if shared" && joinedAt === undefined) throw error;
    const pending = joinedAt === undefined ? undefined : this.#pending.get(file);
    if (pending?.writes !== joinedAt) return { failed: true, identity: undefined };

    // A handle identifies the file whose read failed. The name may already
    // refer to a replacement, so consult it only if the open itself failed.
    let identity: string;
    if (error instanceof ReadError) identity = error.identity;
    else {
      const info = await lstat(file, { bigint: true }).catch(unlessGone);
      if (pending?.writes !== joinedAt || info === undefined) return { failed: true, identity: undefined };
      if (this.#isCancelled) throw error;
      identity = stateIdentityOf(info);
      if (!info.isFile()) return { failed: true, identity };
    }
    if (typeof retry === "object" && retry.identity === identity) return retry;
    try {
      return await read(reads, worker);
    } catch (again) {
      if (!isOfSystem(again) || this.#isCancelled) throw again;
      if (pending?.writes !== joinedAt) return { failed: true, identity: undefined };
      // If we know the first handle was old, a denied open may have been
      // our first attempt on a repair. Allow one last try unless the name
      // is gone or we can confirm that both attempts were on the same file.
      if (error instanceof ReadError) {
        const current = again instanceof ReadError ? again.identity : await stateIdentity(file);
        if (pending?.writes !== joinedAt) return { failed: true, identity: undefined };
        if (!this.#isCancelled && current !== undefined && current !== identity) return read(reads, worker);
      }
      return { failed: true, identity: again instanceof ReadError ? again.identity : identity };
    }
  }

  /** On a miss, return the identity of the unusable file, undefined for no file or null for a read error. */
  async #find(reads: FileReads, worker: WorkerBuild, order: number, retry: Retry): Promise<Lookup> {
    if (this.#isCancelled) return undefined;
    // Keep the original group through all attempts, even when checking the
    // name or reading a replacement also fails. Only a lone error is independent.
    const active = reads.active;
    const group = active ?? this.#startRead(reads, worker, retry);
    let source;
    try {
      source = await (active ? this.#join(active, reads, worker, retry) : group.result);
    } catch (error) {
      if (!isOfSystem(error)) throw error;
      return group.joinedAt === undefined ? null : { failed: true, identity: error instanceof ReadError ? error.identity : null };
    }
    if (source && "failed" in source) return source;
    if (!source?.found) return source?.identity;
    const { found } = source;
    // The state is closed before hashing. If the worker cannot be read, the identity of
    // the state is still known and we have not used up a retry of the state read.
    if (found.head.worker !== worker.identity) {
      // The same file can be opened again, even after another pool touched it.
      // A different state from that pool can still pass its own check.
      const failed = reads.unverified?.get(worker);
      if (failed?.has(found.digest.toString("hex"))) return source.identity;
      const build = this.#requestedBuild(worker, order) ?? await this.#checkedBuild(worker);
      if (build === undefined) {
        // Several versions can join the same failing hash before it settles.
        const failures = reads.unverified ??= new WeakMap<WorkerFile, Set<string>>();
        let rejected = failures.get(worker);
        if (!rejected) failures.set(worker, (rejected = new Set()));
        rejected.add(found.digest.toString("hex"));
        return source.identity;
      }
      if (found.head.build !== build) return source.identity;
    }
    if (source.used !== true && !this.#isCancelled) {
      await (source.used ||= touchIfUnchanged(reads.file, source.identity).catch(() => {}));
    }
    return found;
  }

  /** A worker stat can return after other prepares have checked another build and finished. */
  #forgetUnused(): void {
    if (this.#checking || this.#builds.size <= 1) return;
    for (const worker of this.#builds.values()) {
      if (!worker.calls && !worker.hashing && worker !== this.#verified) this.#builds.delete(worker.identity);
    }
  }

  async #lookAtWorker(): Promise<string | undefined> {
    try {
      return identityOf(await stat(this.#worker, { bigint: true }));
    } catch {
      return undefined;
    }
  }

  /** Count a check even when it joins a hash or uses its result. A delayed stat
   * or state read must not displace a later request for a different build. */
  #requestedBuild(worker: WorkerBuild, order: number): string | undefined {
    worker.requested = Math.max(worker.requested, order);
    if (worker.value !== undefined) this.#remember(worker);
    return worker.value;
  }

  #remember(worker: WorkerBuild): void {
    if (!this.#verified || worker.requested > this.#verified.requested) this.#verified = worker;
  }

  /** An unreadable program cannot confirm a hit, from disk or from a local write. */
  async #checkedBuild(worker: WorkerBuild): Promise<string | undefined> {
    try {
      return await this.#build(worker);
    } catch (error) {
      if (!isOfSystem(error)) throw error;
      return undefined;
    }
  }

  /** A caller may have opened another worker just before the path changed back.
   * Other callers of this worker may still be checking their state files.
   * Retry once for them and the original caller together. */
  async #hash(worker: WorkerBuild): Promise<string | undefined> {
    try {
      const build = await hashOf(this.#worker, worker.identity);
      if (build !== undefined || worker.calls < 2) return build;
    } catch (error) {
      if (worker.calls < 2 || !isOfSystem(error)) throw error;
    }
    if (this.#isCancelled) return undefined;
    if ((await this.#lookAtWorker()) !== worker.identity || this.#isCancelled) return undefined;
    return hashOf(this.#worker, worker.identity);
  }

  /** The hash of the program file that `worker` stands for. Undefined if it is not there any more, or not worth it. */
  #build(worker: WorkerBuild): Promise<string | undefined> {
    if (this.#isCancelled) return Promise.resolve(undefined);
    if (worker.hashing !== undefined) return worker.hashing;
    // It stays, and the caller's context must not.
    worker.hashing = inNoContext(() => this.#hash(worker));
    const done = (build?: string) => {
      delete worker.hashing;
      if (build !== undefined) {
        worker.value = build;
        this.#remember(worker);
      }
      this.#forgetUnused();
    };
    worker.hashing.then(done, () => done());
    return worker.hashing;
  }

  /** One at a time, so that each sees what those before it take, and none takes away what another is writing. */
  #write(directory: string, file: string, head: Head, state: Uint8Array, recheck: boolean): Promise<Prepared | undefined> {
    // `#lastWrite` stays, and the caller's context must not.
    return inNoContext(() => {
      const written = this.#lastWrite.then(async () => {
        if (this.#isCancelled) return;
        const text = Buffer.from(JSON.stringify(head));
        // Before, so that services which are killed while they write do not leave more and more.
        const repair = await this.#makeRoom(directory, HEAD + text.length + state.length, recheck ? head : undefined);
        if (this.#isCancelled) return;
        const saved = repair?.file ?? await write(file, text, state);
        if (!repair) this.#lastSaved = saved;
        const pending = this.#pending.get(file)!;
        pending.writes++;
        // Replace the previous result even when the worker changed between setups.
        // A single caller already has the result and needs no copy.
        if (pending.calls > 1) {
          pending.saved = {
            file: saved, worker: head.worker, build: head.build,
            remaining: pending.calls, readFailedTwice: repair === null,
            bytes: repair?.bytes ?? state, output: { ...(repair?.output ?? head.output) },
          };
        }
        return repair ?? undefined;
      });
      // Serialize writes without retaining the bytes of a recovered state.
      this.#lastWrite = written.then(() => {}, () => {});
      return written;
    });
  }

  /** Returns a repair if found. Otherwise makes room, returning null if both attempts to read the file failed. */
  async #makeRoom(directory: string, coming: number, recheck?: Head): Promise<SavedFile | null | undefined> {
    const files: { readonly path: string; readonly size: number; readonly used: number }[] = [];
    const target = recheck && `${recheck.key}.state`;
    let readFailures = 0;
    let bytes = coming;
    for (const name of await readdir(directory)) {
      if (!NAME.test(name)) continue;
      const path = join(directory, name);
      // Another service may use the same directory, and have taken it away.
      const info = name === target ? await lstat(path, { bigint: true }).catch(unlessGone) : await lstat(path).catch(unlessGone);
      if (!info?.isFile()) continue;
      // A delayed denial may belong to a file another pool has already replaced.
      // Check the replacement before evicting anything. Its first open can fail too.
      if (name === target && recheck && isPrivate(info) && !sameFile(this.#lastSaved, path, info)) {
        const worker = { identity: recheck.worker, value: recheck.build };
        while (readFailures < 2 && !this.#isCancelled) {
          try {
            const other = await read({ file: path, key: recheck.key }, worker);
            if (other?.found && other.used) {
              const { dev, ino, birthtimeNs } = other.found.info;
              return { file: { path, dev, ino, birthtimeNs }, bytes: other.found.state, output: { ...other.found.head.output } };
            }
            break;
          } catch (error) {
            if (!isOfSystem(error)) throw error;
            readFailures++;
          }
        }
      }
      const size = Number(info.size);
      const used = "mtimeNs" in info ? Number(info.mtimeNs) / 1e6 : info.mtimeMs;
      if (!name.endsWith(UNFINISHED)) files.push({ path, size, used });
      // In both directions: the clock may have been set back.
      else if (Math.abs(Date.now() - used) < WRITES_MS) bytes += size;
      // It goes before all that are whole. Only for want of room: by the clock of a network file system it may look older than it is.
      else files.push({ path, size, used: -Infinity });
    }
    files.sort((one, other) => other.used - one.used);
    for (const { path, size } of files) {
      bytes += size;
      if (bytes > this.#mostBytes) await unlink(path).catch(unlessGone);
    }
    return readFailures === 2 ? null : undefined;
  }

  /** Nothing is wrong with the environment, and an operator has to know: every start will take as long as this one. */
  #warn(error: unknown): void {
    if (this.#hasWarned) return;
    this.#hasWarned = true;
    process.emitWarning(
      `isotape: a prepared environment was not kept in \`cacheDirectory\`, so the next start prepares it again. ${String(error)}`,
      { code: "ISOTAPE_ENVIRONMENT_NOT_KEPT" },
    );
  }
}

/** Inodes can be reused. Without a creation time the file is unknown. */
function sameFile(prior: WrittenFile | undefined, path: string, info: BigIntStats | Stats) {
  return prior?.path === path && prior.dev === info.dev && prior.ino === info.ino
    && prior.birthtimeNs > 0n && "birthtimeNs" in info && prior.birthtimeNs === info.birthtimeNs;
}

/** An absent file can match a miss. An unknown one must be opened independently. */
function stateInfo(file: string) {
  return lstat(file, { bigint: true }).catch((error: unknown) => {
    if (!isOfSystem(error)) throw error;
    return error.code === "ENOENT" ? undefined : null;
  });
}

async function stateIdentity(file: string) {
  const info = await stateInfo(file);
  return info && stateIdentityOf(info);
}

/** The owner or permissions can change within one tick of the file system clock. */
function stateIdentityOf({ dev, ino, size, mtimeNs, ctimeNs, uid, mode }: BigIntStats): string {
  return [dev, ino, size, mtimeNs, ctimeNs, uid, mode].join(" ");
}

// Never follow a link, and never wait for a writer if the file was replaced by a pipe.
const READ_STATE = constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK;

/** Keep the identity from the handle when reading the state fails. */
class ReadError extends Error {
  readonly identity: string;
  readonly code: string | undefined;

  constructor(identity: string, cause: NodeJS.ErrnoException) {
    super(cause.message, { cause });
    this.identity = identity;
    this.code = cause.code;
  }
}

/** The identity of the file actually opened, even when its contents are unusable. */
async function read(reads: FileReads, worker: WorkerFile) {
  const { file: path, key } = reads;
  const file = await open(path, READ_STATE).catch(unlessGone);
  if (file === undefined) return undefined;
  let identity: string | undefined;
  try {
    try {
      const info = await file.stat({ bigint: true });
      identity = stateIdentityOf(info);
      const found = await contents(file, info);
      if (!found || found.head.key !== key) return { identity };
      // A repair can finish hashing its worker while an old handle is open.
      // Leave the eviction time alone until the caller accepts those bytes.
      const used = found.head.worker === worker.identity || (worker.value !== undefined && found.head.build === worker.value
        && !reads.unverified?.get(worker)?.has(found.digest.toString("hex")));
      if (used) await touch(file);
      return { identity, found, used: used as boolean | Promise<void> };
    } finally {
      await file.close();
    }
  } catch (error) {
    if (identity === undefined || !isOfSystem(error)) throw error;
    throw new ReadError(identity, error);
  }
}

/** A file replaced while we checked the worker must keep its own eviction time. */
async function touchIfUnchanged(path: string, identity: string): Promise<void> {
  const file = await open(path, READ_STATE);
  try {
    if (stateIdentityOf(await file.stat({ bigint: true })) === identity) await touch(file);
  } finally {
    await file.close();
  }
}

/** If the time cannot be written, the file only goes earlier. */
function touch(file: FileHandle): Promise<void> {
  const now = new Date();
  return file.utimes(now, now).catch(() => {});
}

async function contents(file: FileHandle, info: BigIntStats): Promise<SavedState | undefined> {
  const size = Number(info.size);
  if (!info.isFile() || !isPrivate(info) || size > MOST_FILE_BYTES) return undefined;
  // What is checked are the bytes in memory, which V8 gets. The file may change.
  const bytes = Buffer.allocUnsafeSlow(size);
  const hash = createHash("sha256");
  for (let at = 0; at < size; ) {
    const { bytesRead } = await file.read(bytes, at, Math.min(PIECE, size - at), at);
    if (bytesRead === 0) return undefined;
    hash.update(bytes.subarray(Math.max(at, HASHED), Math.max(at + bytesRead, HASHED)));
    at += bytesRead;
  }
  if (!bytes.subarray(0, MARK.length).equals(MARK)) return undefined;
  const digest = hash.digest();
  if (!bytes.subarray(MARK.length, HASHED).equals(digest)) return undefined;
  const end = HEAD + bytes.readUInt32LE(HASHED);
  const head: Head = JSON.parse(bytes.toString("utf8", HEAD, end));
  return { head, state: bytes.subarray(end), digest, info };
}

/** Under another name until it is whole. Whether it reaches the disk before a power cut is not waited for: `read` sees it. */
async function write(path: string, text: Buffer, state: Uint8Array): Promise<WrittenFile> {
  const start = Buffer.alloc(HEAD);
  MARK.copy(start);
  start.writeUInt32LE(text.length, HASHED);
  const hash = createHash("sha256").update(start.subarray(HASHED)).update(text);
  const unfinished = `${path}.${randomUUID()}${UNFINISHED}`;
  const file = await open(unfinished, "wx", 0o600);
  try {
    let info: BigIntStats;
    try {
      info = await file.stat({ bigint: true });
      if (!isPrivate(info)) {
        // `read` would not take it, at any start.
        const mode = (Number(info.mode) & 0o7777).toString(8);
        throw new Error(
          `A file that isotape makes there has the mode ${mode}, and belongs to the user ${info.uid}. It has to have the mode 600 and ` +
            `belong to ${process.geteuid!()}. If the file system takes both from its mount, mount it that way, or take another one.`,
        );
      }
      await file.writeFile(start);
      await file.writeFile(text);
      for (let at = 0; at < state.length; at += PIECE) {
        const piece = state.subarray(at, at + PIECE);
        hash.update(piece);
        await file.writeFile(piece);
      }
      await file.write(hash.digest(), 0, HASH_BYTES, MARK.length);
    } finally {
      await file.close();
    }
    await rename(unfinished, path);
    return { path, dev: info.dev, ino: info.ino, birthtimeNs: info.birthtimeNs };
  } catch (error) {
    await unlink(unfinished).catch(() => {});
    throw error;
  }
}

/** Nobody else could have written or read it. */
function isPrivate({ uid, mode }: Stats | BigIntStats): boolean {
  return Number(uid) === process.geteuid!() && (Number(mode) & 0o077) === 0;
}

/** Undefined if the file is not the one that `identity` stands for, or was written to meanwhile. */
async function hashOf(path: string, identity: string): Promise<string | undefined> {
  const file = await open(path);
  try {
    const hash = createHash("sha256");
    const piece = Buffer.allocUnsafeSlow(PIECE);
    for (;;) {
      const { bytesRead } = await file.read(piece, 0, PIECE);
      if (bytesRead === 0) break;
      hash.update(piece.subarray(0, bytesRead));
    }
    // Of the file that was read. The path may lead to another one by now, and back again later.
    if (identityOf(await file.stat({ bigint: true })) !== identity) return undefined;
    return hash.digest("hex");
  } finally {
    await file.close();
  }
}

function identityOf({ dev, ino, size, mtimeNs, ctimeNs }: BigIntStats): string {
  return [dev, ino, size, mtimeNs, ctimeNs].join(" ");
}

/**
 * The directory by its real path. It is made if it is missing. Every directory and every link on the way is looked at,
 * since whoever can change one of them can put another directory of this user in its place, such as one with uploads.
 */
async function safeDirectory(path: string): Promise<string> {
  try {
    let at = "/";
    // The first one is empty and stands for `/`, which is looked at too.
    const names = path.split("/");
    for (let links = 0; names.length > 0; ) {
      const next = join(at, names.shift()!);
      const info = (await lstat(next).catch(unlessGone)) ?? (await make(next));
      checkOnTheWay(path, next, info);
      if (!info.isSymbolicLink()) {
        at = next;
        continue;
      }
      if (++links > MOST_LINKS) throw badOption(`\`cacheDirectory\` is ${JSON.stringify(path)}, and leads through too many links.`);
      const target = await readlink(next);
      if (isAbsolute(target)) at = "/";
      names.unshift(...target.split("/"));
    }
    const info = await lstat(at);
    if (info.uid !== process.geteuid!()) throw ofAnother(path, at, info.uid);
    if ((info.mode & 0o022) !== 0) throw openToOthers(path, at, info.mode);
    return at;
  } catch (cause) {
    if (!isOfSystem(cause)) throw cause;
    const message = `\`cacheDirectory\` is ${JSON.stringify(path)}, and cannot be used: ${cause.message}`;
    throw new IsotapeError("ISOTAPE_BAD_OPTION", message, { cause });
  }
}

async function make(path: string): Promise<Stats> {
  await mkdir(path, 0o700).catch((error) => {
    // Another service was faster.
    if (error.code !== "EEXIST") throw error;
  });
  return lstat(path);
}

/** With the sticky bit, as `/tmp` has it, others can add names but not change those that are there. */
function checkOnTheWay(path: string, at: string, info: Stats): void {
  if (!info.isDirectory() && !info.isSymbolicLink()) {
    throw badOption(`\`cacheDirectory\` is ${JSON.stringify(path)}, and ${at === path ? "that" : JSON.stringify(at)} is not a directory.`);
  }
  if (info.uid !== 0 && info.uid !== process.geteuid!()) throw ofAnother(path, at, info.uid);
  // Of a link the system ignores these bits.
  if (info.isSymbolicLink()) return;
  if ((info.mode & 0o022) !== 0 && (info.mode & 0o1000) === 0) throw openToOthers(path, at, info.mode);
}

function ofAnother(path: string, at: string, uid: number): IsotapeError {
  return unsafe(path, at, `belongs to ${uid === 0 ? "root" : `another user, ${uid}`}`, "");
}

function openToOthers(path: string, at: string, mode: number): IsotapeError {
  const whom = (mode & 0o002) !== 0 ? "every user" : "its group";
  const bits = (mode & 0o7777).toString(8);
  return unsafe(path, at, `can be written to by ${whom}, with the mode ${bits}`, `Run: chmod go-w ${quoted(at)}. Or give`, OLD);
}

/** They may be of others, and once the directory is mended nobody sees that. */
const OLD = " If others could write there until now, first delete the `.state` files in `cacheDirectory`.";

function unsafe(path: string, at: string, what: string, hint: string, last = ""): IsotapeError {
  const where = at === path ? "which" : `and leads to or through ${JSON.stringify(at)}, which`;
  return new IsotapeError(
    "ISOTAPE_CACHE_DIRECTORY_UNSAFE",
    `\`cacheDirectory\` is ${JSON.stringify(path)}, ${where} ${what}. Whoever can change what is kept there can run code of ` +
      `their own in the worker processes. ${hint === "" ? "Give" : hint} the service a directory of its own that only this user, ` +
      `${process.geteuid!()}, can write to, in one where no other user can put something else in its place.${last}`,
  );
}

/** For a shell. */
function quoted(path: string): string {
  return `'${path.replaceAll("'", `'\\''`)}'`;
}

function isOfSystem(error: unknown): error is NodeJS.ErrnoException {
  return error instanceof Error && typeof (error as NodeJS.ErrnoException).code === "string" && !(error instanceof IsotapeError);
}

function isFull(error: unknown): boolean {
  return isOfSystem(error) && (error.code === "ENOSPC" || error.code === "EDQUOT");
}

function unlessGone(error: NodeJS.ErrnoException): undefined {
  if (error.code !== "ENOENT") throw error;
}
