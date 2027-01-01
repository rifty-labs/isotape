/**
 * Not a worker but an attacker in its place: what a program can do that broke V8 and owns the process. Started
 * by hostile.test.ts with the name of what it does. Runs no program.
 */
import { closeSync, writeSync } from "node:fs";
import { Socket } from "node:net";
import { cutBody, FrameReader } from "../src/protocol/frame.ts";
import { Kind, TAKEN_STEP, writeHello } from "../src/protocol/messages.ts";
import { writeValue } from "../src/protocol/value.ts";
import { HEADER_BYTES, Reader, Writer } from "../src/protocol/wire.ts";
import { skipRules } from "./skip-rules.ts";

skipRules();
const input = new Socket({ fd: 0, readable: true, writable: false });
const output = new Socket({ fd: 1, readable: false, writable: true });

function send(kind: number, id: number, write: (writer: Writer) => void = () => {}): void {
  const writer = new Writer();
  writer.begin();
  write(writer);
  for (const frame of cutBody(kind, id, writer.finish().subarray(HEADER_BYTES))) output.write(Buffer.concat(frame));
}

/** An outcome without content, then no output and no times but how long it waited. */
const ended = (run: number, outcome: Uint8Array, { stays = false, makesForms = false, clearsUp = false, waitedMs = 0 } = {}) =>
  send(Kind.ended, run, (writer) => {
    writer.raw(outcome);
    writer.raw(Uint8Array.of(0, 0, (stays ? 2 : 0) + (makesForms ? 8 : 0) + (clearsUp ? 16 : 0)));
    writer.f64(waitedMs);
    writer.raw(new Uint8Array(16));
  });
const call = (run: number, id: number) =>
  send(Kind.call, run, (writer) => {
    writer.varint(id);
    writer.raw(new Uint8Array(2)); // The first function, with `undefined`.
  });
const ok = new Uint8Array(2);

/** The number of its tenant is the first thing in a `start`. */
const onStart = (does: (run: number, tenant: number) => void) =>
  on(Kind.start, (run, body) => does(run, new Reader(body).varint()));
const wearOut = (tenant: number) => send(Kind.wornOut, 0, (writer) => writer.varint(tenant));

const refuse = (message: string) =>
  send(Kind.unavailable, 0, (writer) => {
    writer.u8(0);
    writer.string(message);
  });

function on(what: number, does: (id: number, body: Buffer) => void): void {
  const reader = new FrameReader();
  input.on("data", (chunk: Buffer) =>
    reader.receive(
      chunk,
      () => Infinity,
      (kind, id, body) => void (kind === what && does(id, body)),
    ),
  );
}

/** Calls, and reads no more than the begin of the answer. */
function hold(then: (run: number) => void): void {
  send(Kind.hello, 0, writeHello);
  onStart((run) => {
    call(run, 1);
    setImmediate(() =>
      input.once("data", () => {
        input.pause();
        then(run);
      }),
    );
  });
}

const attacks: Record<string, () => void> = {
  /** Never says that it is ready. */
  "silent": () => {},
  /** Takes runs and never ends them. */
  "endless": () => (send(Kind.hello, 0, writeHello), onStart(() => {})),
  /** Takes a run, closes the pipe that more would come from, and calls. */
  "closes its input": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      input.destroy();
      setImmediate(() => {
        // Node keeps descriptor 0 open.
        closeSync(0);
        call(run, 1);
      });
    });
  },
  /** Reads nothing, or no more than it has to. */
  "deaf": () => send(Kind.hello, 0, writeHello),
  /** Calls, and ends its run once the answer begins to come. Reads no more of that. */
  "holds": () => hold((run) => ended(run, ok)),
  /** The same, but its program reaches a limit and goes on for a moment. */
  "holds and comes back": () =>
    hold((run) => {
      ended(run, Uint8Array.of(2, 1), { stays: true });
      send(Kind.back, run);
    }),
  /** Ends its run, and says that it had to wait for a day before that. */
  "waited": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => ended(run, ok, { waitedMs: 86_400_000 }));
  },
  /** Ends a setup because its process holds too much. */
  "full": () => {
    send(Kind.hello, 0, writeHello);
    on(Kind.prepare, (run) => ended(run, Uint8Array.of(2, 4)));
  },
  /** Ends runs it has not read. */
  "early": () => {
    send(Kind.hello, 0, writeHello);
    ended(1, ok);
  },
  /**
   * Ends the first of two runs, so that a third one is on its way here, and begins to end that one too. Then the second
   * calls and ends. All in one piece: the service can have sent nothing of the third before it has read all this.
   */
  "ends the next run too": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      if (run !== 2) return;
      output.cork();
      ended(1, ok);
      const header = Buffer.alloc(HEADER_BYTES + 1);
      header.writeUInt16LE(Kind.ended, 0);
      header.writeUInt16LE(1, 2);
      header.writeUInt32LE(3, 4);
      header.writeUInt32LE(8 << 20, 8);
      output.write(header);
      call(2, 1);
      ended(2, ok);
      output.uncork();
    });
  },
  /** Calls on and on, and reads no answer. */
  "calls": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      input.pause();
      for (let id = 1; id < 1000; id++) setTimeout(call, id * 2, run, id);
    });
  },
  /** Its first run calls, and once more when it is cancelled: a call can cross the cancel on its way. The others end well. */
  "calls across a cancel": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => (run === 1 ? call(run, 1) : ended(run, ok)));
    on(Kind.cancel, (run) => {
      call(run, 2);
      ended(run, Uint8Array.of(3));
    });
  },
  /** Calls, and reaches a limit just when it is cancelled. */
  "calls until its time is up": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => call(run, 1));
    on(Kind.cancel, (run) => ended(run, Uint8Array.of(2, 2)));
  },
  /** Calls twice in one piece, and ends its run when it is cancelled. */
  "calls twice": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      output.cork();
      call(run, 1);
      call(run, 2);
      output.uncork();
    });
    on(Kind.cancel, (run) => ended(run, Uint8Array.of(3)));
  },
  /** Calls, and twice more once the answer begins to come, of which it reads no more. */
  "holds and calls": () =>
    hold((run) => {
      call(run, 2);
      setTimeout(call, 100, run, 3);
    }),
  /** Calls, and when it is cancelled on and on. Never ends its run. */
  "calls on after a cancel": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => call(run, 1));
    on(Kind.cancel, (run) => {
      for (let id = 2; id < 100; id++) setTimeout(call, id * 2, run, id);
    });
  },
  /** Calls once and never ends its run. */
  "calls once": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => call(run, 1));
  },
  /** Calls on and on, reads every answer, and never says that its program has taken one. */
  "takes nothing": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      for (let id = 1; id < 1000; id++) setTimeout(call, id * 2, run, id);
    });
  },
  "noise": () => {
    send(Kind.hello, 0, writeHello);
    onStart(() => {
      const errors = new Socket({ fd: 2, readable: false, writable: true });
      const more = () => void errors.write("x".repeat(1000), more);
      more();
    });
  },
  /** Text that a terminal or a log would act on. */
  "text": () => {
    send(Kind.hello, 0, writeHello);
    onStart(() => {
      writeSync(2, `first line\n\x1b[2J\r€${"x".repeat(1000)}`);
      process.exit(3);
    });
  },
  "garbage": () => {
    send(Kind.hello, 0, writeHello);
    onStart(() => output.write(Buffer.alloc(100, 0xff)));
  },
  "no sandbox": () => refuse(`seccomp\n is missing${", allow it".repeat(1000)}`),
  /** Says so too, but only when it has been given two programs. */
  "no sandbox any more": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => run === 2 && refuse("nothing ran, try again"));
  },
  /** Leaves, and does not end its run. */
  "stays": () => {
    send(Kind.hello, 0, writeHello);
    let told = false;
    onStart(() => {
      // Twice would break the protocol.
      if (!told) send(Kind.leaving, 0);
      told = true;
    });
  },
  /** Its first program reaches a limit and goes on, and nothing ever comes of that. It leaves when the second is cancelled. */
  "goes on": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => run === 1 && ended(run, Uint8Array.of(2, 1), { stays: true }));
    on(Kind.cancel, () => send(Kind.leaving, 0));
  },
  /** Its first run goes on until it is cancelled. Of any other it says that its program goes on, and that it is back. Never that it takes no more. */
  "goes on and is back": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      if (run === 1) return;
      ended(run, Uint8Array.of(2, 1), { stays: true });
      send(Kind.back, run);
    });
    on(Kind.cancel, (run) => ended(run, Uint8Array.of(3)));
  },
  /** With its fourth run it loses the programs of the first three, as a real one says it. The fourth goes on until it is cancelled. */
  "loses three": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      if (run !== 4) return;
      ended(1, Uint8Array.of(2, 1), { stays: true });
      send(Kind.leaving, 0);
      for (const other of [2, 3]) ended(other, Uint8Array.of(2, 1), { stays: true });
    });
    on(Kind.cancel, (run) => ended(run, Uint8Array.of(3)));
  },
  /** Loses the program of any run when it is cancelled. */
  "loses a cancelled one": () => {
    send(Kind.hello, 0, writeHello);
    on(Kind.cancel, (run) => {
      output.cork();
      send(Kind.leaving, 0);
      ended(run, Uint8Array.of(3), { stays: true });
      output.uncork();
    });
  },
  /** Loses the programs of three at once when the last of them is cancelled. */
  "loses three cancelled ones": () => {
    send(Kind.hello, 0, writeHello);
    const lost: number[] = [];
    on(Kind.cancel, (run) => {
      if (lost.push(run) < 3) return;
      output.cork();
      send(Kind.leaving, 0);
      for (const one of lost) ended(one, Uint8Array.of(3), { stays: true });
      output.uncork();
    });
  },
  /** Loses the program of a cancelled run, and its second run ends at once. */
  "loses a cancelled one, and ends the second": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => run === 2 && ended(run, ok));
    on(Kind.cancel, (run) => {
      output.cork();
      send(Kind.leaving, 0);
      ended(run, Uint8Array.of(3), { stays: true });
      output.uncork();
    });
  },
  /** Loses the program of its first run, and then the other two have to go for the memory of the process. */
  "loses one, and is too full": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      if (run !== 3) return;
      ended(1, Uint8Array.of(2, 1), { stays: true });
      send(Kind.leaving, 0);
      for (const other of [2, 3]) ended(other, Uint8Array.of(2, 5));
    });
  },
  /** Is too full for its three runs, and the program of the last does not stop then. */
  "is too full, and loses one": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      if (run !== 3) return;
      wearOut(0);
      for (const one of [1, 2]) ended(one, Uint8Array.of(2, 5));
      ended(3, Uint8Array.of(2, 5), { stays: true });
      send(Kind.leaving, 0);
    });
  },
  /** The same first program, but it is back when the second run is cancelled. */
  "comes back": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => run === 1 && ended(run, Uint8Array.of(2, 1), { stays: true }));
    on(Kind.cancel, (run) => {
      if (run === 2) send(Kind.back, 1);
      // Apart, so that what the first message changes shows.
      setTimeout(ended, 20, run, Uint8Array.of(3));
    });
  },
  /** Its first program reaches a limit and is back a little later. The others end well. */
  "is late": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      if (run > 1) return ended(run, ok);
      ended(run, Uint8Array.of(2, 1), { stays: true });
      setTimeout(() => send(Kind.back, run), 500);
    });
  },
  /** Its first program comes to its result, and its thread makes forms until the second run is there. */
  "makes forms": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      if (run === 2) send(Kind.back, 1);
      ended(run, ok, { makesForms: run === 1 });
    });
  },
  /** The same, and its first program held much when it ended. */
  "makes forms and clears up": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      if (run === 2) send(Kind.back, 1);
      ended(run, ok, { makesForms: run === 1, clearsUp: run === 1 });
    });
  },
  /** Its first program comes to its result, and its thread is done with the forms a little later. */
  "makes forms for a while": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      ended(run, ok, { makesForms: run === 1 });
      if (run === 1) setTimeout(() => send(Kind.back, run), 500);
    });
  },
  /** Its first program held much when it ended, and its thread gives that back until the second run is there. */
  "clears up": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      if (run === 2) send(Kind.back, 1);
      ended(run, ok, { clearsUp: run === 1 });
    });
  },
  /** The same, and its thread is done with that a little later. */
  "clears up for a while": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      ended(run, ok, { clearsUp: run === 1 });
      if (run === 1) setTimeout(() => send(Kind.back, run), 500);
    });
  },
  /** Is worn out, and goes on with its runs. A cancelled one makes it leave. */
  "worn out": () => {
    send(Kind.hello, 0, writeHello);
    let told = false;
    onStart((_, tenant) => {
      // Twice would break the protocol.
      if (!told) wearOut(tenant);
      told = true;
    });
    on(Kind.cancel, () => send(Kind.leaving, 0));
  },
  /** Is worn out once its run is gone. */
  "worn out after an end": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run, tenant) => {
      ended(run, ok);
      wearOut(tenant);
    });
  },
  /** Is worn out by a tenant that it was never sent. It says so once it has runs of two. */
  "worn out by nobody": () => {
    send(Kind.hello, 0, writeHello);
    const sent = new Set<number>();
    let told = false;
    onStart((_, tenant) => {
      sent.add(tenant);
      if (told || sent.size < 2) return;
      let other = 1;
      while (sent.has(other)) other++;
      wearOut(other);
      told = true;
    });
  },
  /** The same with its first run. */
  "worn out by another": () => {
    send(Kind.hello, 0, writeHello);
    // Not a negative number: that would break the protocol in another way.
    onStart((_, tenant) => wearOut((tenant ^ 1) >>> 0));
  },
  /** Is worn out, and does not know by whom. Its run goes on until it is told more. */
  "worn out by no tenant": () => {
    send(Kind.hello, 0, writeHello);
    onStart(() => wearOut(0));
  },
  /** The same, and then programs of its tenant have left too much in V8. */
  "worn out by no tenant, and then by its own": () => {
    send(Kind.hello, 0, writeHello);
    onStart((_, tenant) => {
      wearOut(0);
      wearOut(tenant);
    });
  },
  /**
   * Holds too much as soon as it has runs of three tenants, as a real one says it: nobody is to come any more, and then all have
   * to go. Fewer go on.
   */
  "too full for three": () => {
    send(Kind.hello, 0, writeHello);
    const runs: number[] = [];
    onStart((run) => {
      if (runs.push(run) !== 3) return;
      wearOut(0);
      for (const one of runs) ended(one, Uint8Array.of(2, 5));
    });
  },
  /** The same with two. */
  "too full for two": () => {
    send(Kind.hello, 0, writeHello);
    const runs: number[] = [];
    onStart((run) => {
      if (runs.push(run) !== 2) return;
      wearOut(0);
      for (const one of runs) ended(one, Uint8Array.of(2, 5));
    });
  },
  /** As with three, but the run that has filled it ends well just before. */
  "filled by one that is gone": () => {
    send(Kind.hello, 0, writeHello);
    const runs: number[] = [];
    onStart((run) => {
      if (runs.push(run) !== 3) return;
      ended(runs.shift()!, ok);
      wearOut(0);
      for (const one of runs) ended(one, Uint8Array.of(2, 5));
    });
  },
  /** Holds too much with any run: near the bound first, and then past it. */
  "too full for one": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      wearOut(0);
      ended(run, Uint8Array.of(2, 5));
    });
  },
  /** Ends each run as if all had to go for the memory of the process, and never says that nobody is to come any more. */
  "full without a word": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => ended(run, Uint8Array.of(2, 5)));
  },
  /** Stops any run for working memory or machine code, and is far from its bound on memory in all. */
  "too much of one kind for one": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => ended(run, Uint8Array.of(2, 4)));
  },
  /** Is worn out by the tenant of its run, for what that has left in V8, and the run ends well. */
  "worn out by its own": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run, tenant) => {
      wearOut(tenant);
      ended(run, ok);
    });
  },
  /** Is near its bound with any run, and is gone before that ends. */
  "nearly too full for one, and lost": () => {
    send(Kind.hello, 0, writeHello);
    onStart(() => {
      wearOut(0);
      process.exit(1);
    });
  },
  /** Has no room for the input of any run. */
  "too small for one": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => ended(run, Uint8Array.of(4)));
  },
  /** Is near its bound with any run, and that run ends well. */
  "nearly too full for one": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      wearOut(0);
      ended(run, ok);
    });
  },
  /** Its second run ends. With the third it is worn out by the tenant of the second, as an honest worker may be. */
  "worn out by one that is gone": () => {
    send(Kind.hello, 0, writeHello);
    const sent: number[] = [];
    onStart((run, tenant) => {
      sent.push(tenant);
      if (sent.length === 2) ended(run, ok);
      if (sent.length === 3) wearOut(sent[1]!);
    });
  },
  /** Hands back a run when it is cancelled. */
  "too late": () => {
    send(Kind.hello, 0, writeHello);
    on(Kind.cancel, (run) => {
      send(Kind.leaving, 0);
      ended(run, Uint8Array.of(8));
    });
  },
  /**
   * Its first run ends at a limit and its second one well, each when its call is answered. With the third it says that it
   * leaves, and hands back that one and all that come after it.
   */
  "leaves after an end": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      if (run < 3) return call(run, 1);
      if (run === 3) send(Kind.leaving, 0);
      ended(run, Uint8Array.of(8));
    });
    on(Kind.answer, (run) => ended(run, run === 1 ? Uint8Array.of(2, 0) : ok));
  },
  /** Says that its program has taken more than it was sent. */
  "takes too much": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => call(run, 1));
    on(Kind.answer, (run) => send(Kind.taken, run, (writer) => writer.varint(TAKEN_STEP)));
  },
  /** Says that its program has taken an answer once that begins to come, and reads no more of it. */
  "takes too early": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      call(run, 1);
      setImmediate(() =>
        input.once("data", () => {
          input.pause();
          send(Kind.taken, run, (writer) => writer.varint(TAKEN_STEP));
        }),
      );
    });
  },
  /** Leaves though it was given nothing. */
  "leaves at once": () => {
    send(Kind.hello, 0, writeHello);
    send(Kind.leaving, 0);
  },
  /** Ends a run nobody gave it. */
  "ends a run at once": () => {
    send(Kind.hello, 0, writeHello);
    ended(1, ok);
  },
  /** Has no room for any run, not even for one that is alone. */
  "no room": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => ended(run, Uint8Array.of(9)));
  },
  /** Never ends its first run, and has no room for any other. */
  "no room beside": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => run > 1 && ended(run, Uint8Array.of(9)));
  },
  /** Has no room for a run of which it has called a function. */
  "no room after a call": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      if (run === 1) return;
      call(run, 1);
      ended(run, Uint8Array.of(9));
    });
  },
  /** Has no room for the second run, and for no other once the first has ended, which is when the third is cancelled. */
  "no room after an end": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => run === 2 && ended(run, Uint8Array.of(9)));
    on(Kind.cancel, (run) => {
      ended(1, ok);
      ended(run, Uint8Array.of(9));
    });
  },
  /** Ends the first run when the second comes, and then has no room for that one: what the first held is not free yet. */
  "no room, and nobody else there": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      if (run !== 2) return;
      ended(1, ok);
      ended(run, Uint8Array.of(9));
    });
  },
  /** Calls from each of eight runs with a text of 100 000 characters. All end in one piece, and with that it ends itself. */
  "ends with many values": () => {
    send(Kind.hello, 0, writeHello);
    const ends: Buffer[] = [];
    onStart((run) => {
      const writer = new Writer();
      writer.begin();
      writer.varint(1);
      writer.varint(0);
      writeValue(writer, "x".repeat(100_000), () => undefined);
      const [first, second] = cutBody(Kind.call, run, writer.finish().subarray(HEADER_BYTES));
      const [header, payload] = second!.map((bytes) => Buffer.from(bytes)) as [Buffer, Buffer];
      // All of the second frame but its last byte, which comes as a frame of its own.
      const last = Buffer.from(header);
      header.writeUInt16LE(payload.length - 1, 2);
      last.writeUInt16LE(1, 2);
      output.write(Buffer.concat([...first!, header, payload.subarray(0, -1)]));
      ends.push(last, payload.subarray(-1));
      if (ends.length === 16) output.write(Buffer.concat(ends), () => process.exit());
    });
  },
  /** Hands back every run. */
  "leaves": () => {
    send(Kind.hello, 0, writeHello);
    onStart((run) => {
      if (run === 1) send(Kind.leaving, 0);
      ended(run, Uint8Array.of(8));
    });
  },
};

// A real one would live on. This one ends with whoever started it.
const { ppid } = process;
setInterval(() => process.ppid === ppid || process.exit(), 200);
attacks[process.argv[2]!]!();
