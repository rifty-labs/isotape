//! The bound on what a whole process takes, against the real worker: what lies between blocks that are in use counts
//! for no program, only the system knows of it. Programs that stay within every limit of their own can
//! take all memory so: <https://github.com/rifty-labs/isotape/issues/57>.
//!
//! No test measures memory. The bound is 512 MiB and the `buffersMiB` of the programs that are there; the scenes have a
//! lower [mark](with_little_room), so that they need not take gigabytes. Each hostile one takes far more than the bound if
//! nobody stops it, and would come to its end then with a value.
#![cfg(feature = "ptrcomp")]

mod service;

use std::collections::HashMap;

use service::hostile::{DID_NOT_STOP, NEXT, NEXT_RESULT, assert_lost};
use service::{Call, Job, Message, Model, Outcome, Service, command};

fn job(tenant: u32, code: &str) -> Job<'_> {
    Job {
        tenant,
        heap_mib: 128,
        buffers_mib: 128,
        // What waits for a limit that does not come ends by this one.
        wall_ms: 60_000,
        host: &["meet"],
        ..Job::new(code)
    }
}

/// Waits in a host call for as long as the test likes.
const WAITS: &str = "export default async (_, host) => { await host.meet(); return 'done' }";

/// The program of the issue: fills pages, drops all blocks but one in each, and goes on with the next size. Then it waits.
const LEAVES_HOLES: &str = "export default async (_, host) => {
    const kept = []; let bytes = 0;
    for (let size = 500; size < 60000; size = Math.floor(size * 1.12)) {
      const room = 120 * 2 ** 20 - bytes; let all = [];
      if (room < 8 * 2 ** 20) break;
      try { for (let n = 0; n < room; n += size) all.push(new ArrayBuffer(size)); } catch {}
      const step = Math.max(3, Math.floor(28000 / size));
      for (let i = 0; i < all.length; i++) {
        if (i % step) all[i].transfer(0);
        else { kept.push(all[i]); bytes += size; }
      }
    }
    await host.meet();
    return kept.length;
  }";

/// Takes 110 MiB of one size, gives a block of each page back, and when others have taken those, all the rest.
/// At the size 0 it waits, and so does the next one at its end: how fast they are must not decide whether they are still
/// there when somebody looks.
const FILLS: &str = "export default async (sizes, host) => {
    for (const size of sizes) {
      if (!size) await new Promise(() => setTimeout(() => {}, 100_000));
      const all = [], step = Math.floor(16000 / size);
      for (let n = 0; n < 110 * 2 ** 20; n += size) all.push(new ArrayBuffer(size));
      for (let i = 0; i < all.length; i += step) all[i].transfer(0);
      await host.meet();
      for (const one of all) if (!one.detached) one.transfer(0);
      await host.meet();
    }
    return 'done';
  }";

/// Takes the blocks that were given back.
const KEEPS: &str = "export default async (sizes, host) => {
    const kept = [];
    for (const size of sizes) {
      await host.meet();
      const step = Math.floor(16000 / size);
      for (let n = 0; n < 110 * 2 ** 20 / size / step; n++) kept.push(new ArrayBuffer(size));
      await host.meet();
    }
    await new Promise(() => setTimeout(() => {}, 100_000));
  }";

/// Each is of another class of blocks.
const SIZES: [f64; 9] = [
    700.0, 850.0, 1000.0, 1200.0, 1500.0, 1750.0, 2000.0, 2500.0, 3000.0,
];

fn sizes(sizes: &[f64]) -> Model {
    Model::Array(sizes.iter().map(|size| Model::Number(*size)).collect())
}

#[derive(Clone, Copy, PartialEq)]
enum Whose {
    /// The process is for one tenant.
    One,
    /// It is for all.
    Strangers,
}

/// A worker in which 128 MiB need no explanation. The option takes the room for machine code too, and that for the small blocks
/// that threads keep, V8's own and as many `threads` of runs: there is next to none of either here.
fn with_little_room(whose: Whose, threads: i32) -> Service {
    let machine_code = if cfg!(target_arch = "aarch64") {
        256
    } else {
        512
    };
    // As docs/api.md says, "Memory to plan for".
    let (for_helpers, for_a_thread) = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        (116, 31)
    } else {
        (109, 31)
    };
    let mark = 128 - machine_code - for_helpers - threads * for_a_thread;
    let mut command = command();
    if whose == Whose::Strangers {
        command.arg("--shared-process");
    }
    command.args(["--mark", &mark.to_string()]);
    let mut service = Service::with(command);
    let first = service.next();
    assert!(matches!(first, Message::Hello), "{first:?}");
    service
}

fn goes_on(mut service: Service) {
    service.run(&Job::script(NEXT)).assert_value(NEXT_RESULT);
    service.close().assert_quiet();
}

/// The process has said that it takes no more, and names nobody.
#[track_caller]
fn takes_no_more(service: &mut Service) {
    let next = service.start(&Job::script(NEXT));
    assert_eq!(service.end_of(next).outcome, Outcome::NotBegun);
}

/// Three programs that leave holes at once, and at least one has to go for the memory of the process. One alone takes less than
/// the bound where that is high: what each thread may keep is in it, for every program that is there.
#[track_caller]
fn whoever_leaves_holes_goes(service: &mut Service) {
    let hostile = [(); 3].map(|()| service.start(&job(1, LEAVES_HOLES)));
    let (first, ended) = service.first_end_of(&hostile);
    ended.assert_limit("process-memory");
    for run in hostile.into_iter().filter(|run| *run != first) {
        service.cancel(run);
        // Or it had to go as well.
        service.end_of(run);
    }
}

/// In a process of one tenant it is who has let go the most, and the others go on.
#[test]
fn whoever_leaves_holes_goes_and_not_the_one_beside_it() {
    let mut service = with_little_room(Whose::One, 4);
    let beside = service.start(&job(1, WAITS));
    let call = service.call_of(beside);
    whoever_leaves_holes_goes(&mut service);
    service.answer(&call, &Model::Undefined);
    service.end_of(beside).assert_value("\"done\"");
    goes_on(service);
}

/// Whatever it has is its own, or stays when it is gone. So the next one gets another process.
#[test]
fn one_that_is_there_alone_goes_with_the_process() {
    ends_with_the_process(KEEPS_ONE_IN_EACH_PAGE);
}

/// V8 gives back what an array had when it becomes shorter, but for the step of 256 KiB that it begins in. Those 2 GiB of
/// addresses are open, and nearly nothing is behind them. They explain nothing.
#[test]
fn arrays_that_were_long_are_no_room_for_holes() {
    let short = "for (let n = 0; n < 8000; n++) {
        const one = new Array(16800).fill(1.5);
        one.length = 1;
        kept.push(one);
      }
      for (const size of sizes)";
    ends_with_the_process(&KEEPS_ONE_IN_EACH_PAGE.replace("for (const size of sizes)", short));
}

#[track_caller]
fn ends_with_the_process(code: &str) {
    let mut service = with_little_room(Whose::One, 1);
    let run = service.start(&Job {
        // On a Mac each of the short arrays keeps 16 KiB.
        heap_mib: 256,
        buffers_mib: 256,
        input: sizes(&SIZES),
        ..job(1, code)
    });
    // First: if nobody stops it, it ends by its time, and nothing is worn out.
    service.end_of(run).assert_limit("process-memory");
    assert_eq!(service.worn_out(), 0);
    takes_no_more(&mut service);
    service.close().assert_quiet();
}

/// Takes 150 MiB of one size after the other, and keeps one block in each page.
const KEEPS_ONE_IN_EACH_PAGE: &str = "export default async (sizes) => {
    const kept = [];
    for (const size of sizes) {
      const all = [], step = Math.floor(16000 / size);
      for (let n = 0; n < 150 * 2 ** 20; n += size) all.push(new ArrayBuffer(size));
      for (let i = 0; i < all.length; i++) if (i % step) all[i].transfer(0); else kept.push(all[i]);
    }
    await new Promise(() => setTimeout(() => {}, 100_000));
  }";

/// Two tenants fill the process together, maybe without knowing, and a third has nothing to do with it. Nobody can say whose
/// doing it is, so nobody is accused: all end with the same words, and the process names no tenant.
#[test]
fn past_the_bound_all_strangers_go_and_nobody_is_named() {
    let mut service = with_little_room(Whose::Strangers, 3);
    let neighbour = service.start(&job(3, WAITS));
    let and_wait = [&SIZES[..], &[0.0]].concat();
    let [fills, keeps] = [(1, FILLS), (2, KEEPS)].map(|(tenant, code)| {
        service.start(&Job {
            input: sizes(if tenant == 1 { &and_wait } else { &SIZES }),
            ..job(tenant, code)
        })
    });
    let both = [fills, keeps];
    let mut left = vec![fills, keeps, neighbour];
    let (mut meeting, mut worn_out) = (HashMap::<u32, Call>::new(), 0);
    while !left.is_empty() {
        if both.iter().all(|run| meeting.contains_key(run)) {
            for (_, call) in meeting.drain() {
                service.answer(&call, &Model::Undefined);
            }
        }
        match service.next() {
            Message::Call(call) if both.contains(&call.run) => {
                meeting.insert(call.run, call);
            }
            Message::Call(_) | Message::Taken(..) => {}
            Message::WornOut(by) => {
                assert_eq!((by, left.len()), (0, 3), "before the first end");
                worn_out += 1;
            }
            Message::Ended(run, end) => {
                end.assert_limit("process-memory-of-all");
                left.retain(|other| *other != run);
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(worn_out, 1);
    takes_no_more(&mut service);
    service.close().assert_quiet();
}

/// There is no saying who will bring it past the bound, so nobody else is to come, and those that are there have all their time.
#[test]
fn near_the_bound_strangers_go_on_and_no_other_comes_to_them() {
    const HOLDS: &str = "export default async (_, host) => {
        const kept = new Uint8Array(110 * 2 ** 20).fill(1);
        await host.meet();
        return kept[7];
      }";
    let mut service = with_little_room(Whose::Strangers, 2);
    // More than 128 MiB, and less than the 384 they may have.
    let runs = [1, 2].map(|tenant| service.start(&job(tenant, HOLDS)));
    let calls = runs.map(|run| service.call_of(run));
    assert_eq!(service.worn_out(), 0);
    takes_no_more(&mut service);
    for call in &calls {
        service.answer(call, &Model::Undefined);
    }
    for run in runs {
        service.end_of(run).assert_value("1");
    }
    service.close().assert_quiet();
}

/// It was told to stop, does not hear it, and has its memory until the process ends. The others have the seconds that
/// they always have then: nobody of them ends for memory that somebody else is about to give back. It is the same whether
/// it had to stop for that memory or the service had cancelled it before.
#[test]
fn nobody_goes_for_what_a_stopped_program_still_holds() {
    // With what lies between its blocks it holds 300 MiB.
    let hangs = "export default async (_, host) => {
        const kept = [];
        for (const size of [700, 850, 1000, 1200]) {
          const all = [], step = Math.floor(16000 / size);
          for (let n = 0; n < 75 * 2 ** 20; n += size) all.push(new ArrayBuffer(size));
          for (let i = 0; i < all.length; i++) if (i % step) all[i].transfer(0); else kept.push(all[i]);
        }
        // Calls from inside: whoever hears it knows that the program does not hear any more.
        [].indexOf.call({ length: 2 ** 53 - 1, get 0() { host.meet(); } }, 1);
        return kept.length;
      }";
    // With that of this one it is more than the 384 MiB that they may have.
    let works = "export default async (_, host) => {
        await host.meet();
        const kept = new Uint8Array(120 * 2 ** 20).fill(1);
        const until = Date.now() + 1500;
        while (Date.now() < until) kept[0]++;
        return 'done';
      }";
    for (whose, is_cancelled) in [
        (Whose::One, false),
        (Whose::One, true),
        (Whose::Strangers, true),
    ] {
        let mut service = with_little_room(whose, 2);
        let neighbour = service.start(&job(2, works));
        let neighbours = service.call_of(neighbour);
        let hostile = service.start(&job(1, hangs));
        service.call_of(hostile);
        if is_cancelled {
            service.cancel(hostile);
        }
        // It needs no answer to end, so this one goes past the bound with it still there.
        service.answer(&neighbours, &Model::Undefined);
        let ended = service.end_of(hostile);
        if is_cancelled {
            assert_eq!(ended.outcome, Outcome::Cancelled);
        } else {
            ended.assert_limit("process-memory");
        }
        assert!(ended.stays);
        service.leaving();
        service.end_of(neighbour).assert_value("\"done\"");
        assert_lost(&service.close(), 0, DID_NOT_STOP);
    }
}

/// Nobody lets go of anything here. But the blocks of all lie in the same pages, so the one that stays keeps those of the others.
/// They are not small: V8 has a block of its own for each, and the gaps that those leave are part of what needs no explanation.
#[test]
fn nobody_goes_because_its_neighbours_have_gone() {
    const FULL: &str = "export default async (_, host) => {
        const kept = [];
        for (let n = 0; n < 90 * 2 ** 20; n += 1000) kept.push(new ArrayBuffer(1000));
        await host.meet();
        const until = Date.now() + 1500;
        while (Date.now() < until);
        return kept.length > 1;
      }";
    for whose in [Whose::One, Whose::Strangers] {
        // The caches of the others go with them.
        let mut service = with_little_room(whose, 1);
        let runs = [1, 2, 3, 4, 5, 6].map(|n| {
            let tenant = if whose == Whose::One { 1 } else { n };
            service.start(&job(tenant, FULL))
        });
        let calls = runs.map(|run| service.call_of(run));
        for run in &runs[1..] {
            service.cancel(*run);
            assert_eq!(service.end_of(*run).outcome, Outcome::Cancelled);
        }
        service.answer(&calls[0], &Model::Undefined);
        service.end_of(runs[0]).assert_value("true");
        service.close().assert_quiet();
    }
}

/// V8 has a block of `malloc` for each of these objects, and only some of the blocks are looked at. This one takes many, lets go
/// of all but one in each run of pages, and leaves some runs with many: those hide the others.
const HIDES: &str = "export default async (_, host) => {
    let all = [];
    for (let i = 0; i < 4e5; i++) all.push(new Intl.Locale('en'));
    const dense = all.length * 0.12;
    const kept = all.filter((_, i) => i < dense ? i % 4 === 0 : i % 64 === 0);
    all = [];
    // V8 collects them when it has much to do.
    const gone = new WeakRef(new Intl.Locale('en'));
    while (gone.deref()) {
      const garbage = [];
      for (let i = 0; i < 100; i++) garbage.push(new Array(1e4).fill(1.5));
      await new Promise((resolve) => setTimeout(resolve, 1));
    }
    await host.meet();
    return kept.length;
  }";

/// We see some of these gaps only, and the system sees them all.
#[test]
fn whoever_hides_its_holes_does_not_get_past_the_bound() {
    let mut service = with_little_room(Whose::One, 6);
    // Each keeps about 80 MiB, and they may have 32.
    let hostile = [(); 6].map(|()| {
        service.start(&Job {
            heap_mib: 256,
            buffers_mib: 32,
            ..job(1, HIDES)
        })
    });
    let (first, ended) = service.first_end_of(&hostile);
    ended.assert_limit("process-memory");
    for run in hostile.into_iter().filter(|run| *run != first) {
        service.cancel(run);
        // Or it had to go as well.
        service.end_of(run);
    }
    goes_on(service);
}

/// A cache that has been large, and now holds one entry in ten, whichever.
const HONEST_CACHE: &str = "export default async (seed, host) => {
    const random = () => (seed = (seed * 48271) % 2147483647) / 2147483647;
    const cache = [];
    for (let bytes = 0; bytes < 115 * 2 ** 20;) {
      const size = Math.floor(100 * Math.exp(random() * 4));
      cache.push(new Uint8Array(size)); bytes += size;
    }
    for (const one of cache) if (random() > 0.1) one.buffer.transfer(0);
    await host.meet();
    return cache.length > 0 ? 'done' : 'nothing';
  }";

/// Eight of those. Together that is far more between the blocks
/// than the mark, but each has had it within its own limit. A hostile one that comes on top goes, and that proves
/// that the watchdog has looked while all their gaps were there.
#[test]
fn honest_programs_may_leave_holes_within_their_limits() {
    let mut service = with_little_room(Whose::One, 2);
    let runs: Vec<u32> = (1..=8)
        .map(|seed| {
            service.start(&Job {
                input: Model::Number(f64::from(seed)),
                ..job(1, HONEST_CACHE)
            })
        })
        .collect();
    let calls: Vec<Call> = runs.iter().map(|run| service.call_of(*run)).collect();
    whoever_leaves_holes_goes(&mut service);
    for call in &calls {
        service.answer(call, &Model::Undefined);
    }
    for run in runs {
        service.end_of(run).assert_value("\"done\"");
    }
    goes_on(service);
}

/// Each thread for runs keeps some blocks that its program has freed, and here each of them keeps the pages around it. That is on
/// nobody's account, and nobody has to go for it: neither the honest one, which is near its own limit, nor those that did it. One that leaves gaps goes after that, so somebody has looked.
#[test]
fn nobody_goes_for_the_blocks_that_threads_keep() {
    // One block in each run of pages is freed after all others, and is among the last ones that the thread keeps. With pages of
    // 16 KiB the runs are longer, and this keeps fewer.
    const FILLS_CACHE: &str = "export default async (_, host) => {
        for (let size = 64; size <= 512; size += size < 256 ? 16 : 64) {
          const all = [], each = Math.floor(16384 / size);
          for (let i = 0; i < 140 * each; i++) all.push(new ArrayBuffer(size - 16));
          for (let i = 0; i < all.length; i++) if (i % each) all[i].transfer(0);
          for (let i = 0; i < all.length; i += each) all[i].transfer(0);
        }
        await host.meet();
        return 'done';
      }";
    // Nothing is taken off for the threads: this is what they are to have room for.
    let mut service = with_little_room(Whose::One, 0);
    let mut runs: Vec<u32> = (0..12)
        .map(|_| {
            service.start(&Job {
                heap_mib: 64,
                buffers_mib: 3,
                ..job(1, FILLS_CACHE)
            })
        })
        .collect();
    let mut calls: Vec<Call> = runs.iter().map(|run| service.call_of(*run)).collect();
    let honest = service.start(&Job {
        input: Model::Number(1.0),
        ..job(1, HONEST_CACHE)
    });
    calls.push(service.call_of(honest));
    runs.push(honest);
    whoever_leaves_holes_goes(&mut service);
    for call in &calls {
        service.answer(call, &Model::Undefined);
    }
    for run in runs {
        service.end_of(run).assert_value("\"done\"");
    }
    goes_on(service);
}

/// What ended programs have left in V8 stays, and it counts for the tenant that had them: 2 GiB are for what is
/// left and what the running ones hold. Those that leave it run two at a time, so that what is held never comes near 2 GiB by itself.
#[test]
fn a_tenant_pays_for_what_its_ended_programs_have_left() {
    // Each text takes 10 MiB.
    const HOLDS: &str = "export default async (texts, host) => {
        const kept = [], text = 'a b '.repeat(1 << 20);
        const words = new Intl.Segmenter('en');
        for (let i = 0; i < texts; i++) kept.push(words.segment(text));
        await host.meet();
        return 'done';
      }";
    // V8 remembers each pair of an imported signature and a number of parameters, 1.2 million here, and never forgets one:
    // about 160 MiB.
    const LEAVES: &str = "export default async (round, host) => {
        await host.meet();
        const leb = (n) => { const out = []; do { const low = n % 128; n = Math.floor(n / 128); out.push(n ? low | 128 : low) } while (n); return out };
        const N = 20000, types = leb(N), imports = leb(N), kinds = [0x7f, 0x7e, 0x7d, 0x7c];
        for (let i = 0; i < N; i++) {
          types.push(0x60, 8);
          for (let k = 0, n = i; k < 8; k++, n >>= 2) types.push(kinds[n & 3]);
          types.push(0);
          imports.push(0, 0, 0, ...leb(i));
        }
        const module = new WebAssembly.Module(Uint8Array.from([0, 97, 115, 109, 1, 0, 0, 0,
          1, ...leb(types.length), ...types, 2, ...leb(imports.length), ...imports]));
        for (let n = round * 60; n < round * 60 + 60; n++) {
          const f = new Function(...Array.from({ length: n }, (_, i) => 'a' + i), '');
          new WebAssembly.Instance(module, { '': { '': f } });
        }
        return 'done';
      }";
    let mut service = Service::new();
    let mut start = |tenant, code, input| {
        let run = service.start(&Job {
            input: Model::Number(input),
            ..job(tenant, code)
        });
        (run, service.call_of(run))
    };
    // The neighbour holds the most of all.
    let (neighbour, neighbours) = start(2, HOLDS, 24.0);
    let holders: Vec<_> = (0..7).map(|_| start(1, HOLDS, 19.0)).collect();
    // They begin before there is much, because a process that is worn out takes no more.
    let leavers: Vec<_> = (0..4).map(|n| start(1, LEAVES, f64::from(n))).collect();

    let (mut ended, mut worn_out) = (HashMap::new(), Vec::new());
    for two in leavers.chunks(2) {
        // Not yet, so it is not for what is held.
        assert!(!holders.iter().any(|(run, _)| ended.contains_key(run)));
        for (_, call) in two {
            service.answer(call, &Model::Undefined);
        }
        let runs: Vec<u32> = two.iter().map(|(run, _)| *run).collect();
        while !runs.iter().all(|run| ended.contains_key(run)) {
            match service.next() {
                Message::Ended(run, end) => {
                    ended.insert(run, end);
                }
                Message::WornOut(by) => worn_out.push(by),
                other => panic!("{other:?}"),
            }
        }
    }
    // That the process is worn out is said when the last one is gone, and the one that has to go may end after it.
    while worn_out.is_empty() || !holders.iter().any(|(run, _)| ended.contains_key(run)) {
        match service.next() {
            Message::Ended(run, end) => {
                ended.insert(run, end);
            }
            Message::WornOut(by) => worn_out.push(by),
            other => panic!("{other:?}"),
        }
    }
    for (run, _) in &leavers {
        ended[run].assert_value("\"done\"");
    }
    for (run, end) in &ended {
        if !leavers.iter().any(|(leaver, _)| leaver == run) {
            end.assert_limit("process-memory");
        }
    }
    assert_eq!(worn_out, [1]);
    service.answer(&neighbours, &Model::Undefined);
    service.end_of(neighbour).assert_value("\"done\"");
    let mut stopped = 0;
    for (run, call) in holders {
        if ended.contains_key(&run) {
            stopped += 1;
        } else {
            service.answer(&call, &Model::Undefined);
            service.end_of(run).assert_value("\"done\"");
        }
    }
    assert_eq!(stopped, 1);
    service.close().assert_quiet();
}
