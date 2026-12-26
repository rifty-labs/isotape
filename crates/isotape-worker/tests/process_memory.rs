//! The bound on what a whole process takes, against the real worker: what lies between blocks that are in use counts
//! for no program, only the system knows of it. Programs that stay within every limit of their own can
//! take all memory so: <https://github.com/rifty-labs/isotape/issues/57>.
//!
//! No test measures memory. The scenes have a lower [bound](with_little_room), so that they need not take gigabytes. Each hostile one takes far more than the bound if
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

/// A worker that may have 160 MiB, and the `buffersMiB` of each run that is there. With the usual bound there is room for its
/// heap and for more, see "Memory to plan for" in docs/api.md, and next to none of that is used here. What a run takes in
/// place of it is its `heapMiB` less, which is to be 128, and the 18 MiB for its output and values.
fn with_little_room(whose: Whose) -> Service {
    with_room(whose, 0)
}

/// The same with so many MiB for the heap of each run.
fn with_room(whose: Whose, for_heap: i32) -> Service {
    let mut command = command();
    if whose == Whose::Strangers {
        command.arg("--shared-process");
    }
    command.args(["--bound", "160", &(for_heap - 128 - 18).to_string()]);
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
    let mut service = with_little_room(Whose::One);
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

#[track_caller]
fn ends_with_the_process(code: &str) {
    let mut service = with_little_room(Whose::One);
    let run = service.start(&Job {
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

/// All others here have a lower bound. This is the one that users get: 2.2 GiB for this run, and it would take 2.7.
#[test]
fn a_worker_has_the_bound_of_the_docs_by_itself() {
    let smaller = [240.0, 300.0, 360.0, 430.0, 480.0, 600.0];
    let mut service = Service::new();
    let run = service.start(&Job {
        buffers_mib: 320,
        input: sizes(&[&smaller[..], &SIZES, &[3500.0]].concat()),
        ..job(1, KEEPS_ONE_IN_EACH_PAGE)
    });
    service.end_of(run).assert_limit("process-memory");
    assert_eq!(service.worn_out(), 0);
    service.close().assert_quiet();
}

/// Two tenants fill the process together, maybe without knowing, and a third has nothing to do with it. Nobody can say whose
/// doing it is, so nobody is accused: all end with the same words, and the process names no tenant.
#[test]
fn past_the_bound_all_strangers_go_and_nobody_is_named() {
    let mut service = with_little_room(Whose::Strangers);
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
            Message::Call(_) | Message::Taken(..) | Message::Back(_) => {}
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
    let mut service = with_little_room(Whose::Strangers);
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
    // Holds so many times 75 MiB: what lies between the blocks that it keeps.
    const HOLDS: &str = "const kept = [];
        const hold = (sizes) => {
          for (const size of sizes) {
            const all = [], step = Math.floor(16000 / size);
            for (let n = 0; n < 75 * 2 ** 20; n += size) all.push(new ArrayBuffer(size));
            for (let i = 0; i < all.length; i++) if (i % step) all[i].transfer(0); else kept.push(all[i]);
          }
        };";
    // Of the two it is the one that has let go of the most: large buffers that it has never written to.
    let hangs = "export default async (_, host) => {
        for (let n = 0; n < 10; n++) new ArrayBuffer(100 * 2 ** 20).transfer(0);
        hold([700, 850]);
        // Calls from inside: whoever hears it knows that the program does not hear any more.
        [].indexOf.call({ length: 2 ** 53 - 1, get 0() { host.meet(); } }, 1);
        return kept.length;
      }";
    // One of them is far below the 416 MiB that they may have, and both together are far above.
    let works = "export default async (_, host) => {
        await host.meet();
        hold([1000, 1200, 1500, 1750]);
        const until = Date.now() + 1500;
        while (Date.now() < until);
        return 'done';
      }";
    let [hangs, works] = [hangs, works].map(|code| format!("{HOLDS}{code}"));
    for (whose, is_cancelled) in [
        (Whose::One, false),
        (Whose::One, true),
        (Whose::Strangers, true),
    ] {
        let mut service = with_little_room(whose);
        let neighbour = service.start(&job(2, &works));
        let neighbours = service.call_of(neighbour);
        let hostile = service.start(&job(1, &hangs));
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

/// V8 keeps the pages of ended programs for a while, for the next one. By then the bound is that of those that stay.
#[test]
fn nobody_goes_for_the_heaps_of_programs_that_have_ended() {
    const FILLS_HEAP: &str = "export default async (_, host) => {
        const kept = [];
        for (let n = 0; n < 3400; n++) kept.push(new Array(4000).fill(1.5));
        await host.meet();
        const until = Date.now() + 1500;
        while (Date.now() < until);
        return kept.length;
      }";
    let mut service = with_room(Whose::One, 128);
    // All have about 550 MiB, and the last one may have 416.
    let runs = [(); 5].map(|()| service.start(&job(1, FILLS_HEAP)));
    let calls = runs.map(|run| service.call_of(run));
    for run in &runs[1..] {
        service.cancel(*run);
        assert_eq!(service.end_of(*run).outcome, Outcome::Cancelled);
    }
    service.answer(&calls[0], &Model::Undefined);
    service.end_of(runs[0]).assert_value("3400");
    goes_on(service);
}

/// The results of four runs, 440 MiB, wait in the process. That is far more than the 288 MiB that the one beside them may have:
/// they are in the part of the runs that sent them.
#[test]
fn nobody_goes_for_what_the_service_has_not_read_yet() {
    const SENDS_MUCH: &str = "export default async (_, host) => {
        const result = new Uint8Array(110 * 2 ** 20).fill(1);
        await host.meet();
        return result;
      }";
    let works = |ms: u32| {
        format!(
            "export default async (_, host) => {{
                await host.meet();
                const until = Date.now() + {ms};
                while (Date.now() < until);
                return 'done';
            }}"
        )
    };
    // Without the parts the watchdog needed 0.9 to 1.6 seconds: the runs that have ended are given some time first.
    let (stays, lasts_longer) = (works(4000), works(4500));
    let mut service = with_little_room(Whose::One);
    let stays = service.start(&job(1, &stays));
    let first = service.call_of(stays);
    // So much that a part which stays would leave room for all that comes at the end.
    let sends_much = Job {
        value_bytes: 1000 << 20,
        ..job(1, SENDS_MUCH)
    };
    let others = [(); 4].map(|()| service.start(&sends_much));
    let calls = others.map(|run| service.call_of(run));
    service.stops_reading();
    for call in calls.iter().chain([&first]) {
        service.answer(call, &Model::Undefined);
    }
    // One in another process says when the one here has worked long enough: it cannot say so itself.
    let mut elsewhere = Service::new();
    let last = elsewhere.start(&job(1, &lasts_longer));
    let call = elsewhere.call_of(last);
    elsewhere.answer(&call, &Model::Undefined);
    elsewhere.end_of(last).assert_value("\"done\"");
    service.reads_on();
    service.end_of(stays).assert_value("\"done\"");
    // When all is read, nothing is left of the parts of the others.
    for run in others {
        assert!(matches!(service.end_of(run).outcome, Outcome::Ok(_)));
        service.back(run);
    }
    whoever_leaves_holes_goes(&mut service);
    service.close().assert_quiet();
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

/// Four of those. Each has its gaps within its own limits, and all stay. A hostile one that comes on top goes, and that proves
/// that the watchdog has looked while all their gaps were there.
#[test]
fn honest_programs_may_leave_holes_within_their_limits() {
    let mut service = with_room(Whose::One, 64);
    let runs: Vec<u32> = (1..=4)
        .map(|seed| {
            service.start(&Job {
                input: Model::Number(f64::from(seed)),
                ..job(1, HONEST_CACHE)
            })
        })
        .collect();
    let calls: Vec<Call> = runs.iter().map(|run| service.call_of(*run)).collect();
    let hostile = service.start(&Job {
        buffers_mib: 256,
        input: sizes(&SIZES),
        ..job(1, KEEPS_ONE_IN_EACH_PAGE)
    });
    service.end_of(hostile).assert_limit("process-memory");
    for call in &calls {
        service.answer(call, &Model::Undefined);
    }
    for run in runs {
        service.end_of(run).assert_value("\"done\"");
    }
    goes_on(service);
}

/// What ended programs have left in V8 stays, and it counts for the tenant that had them: 2 GiB are for what is
/// left and what the running ones hold. Those that leave it run one after the other, so that what is held never comes to 2 GiB by itself.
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
    // V8 remembers each pair of an imported signature and a number of parameters, 60,000 here, and never forgets one:
    // some 6 MiB. A program can have hardly more.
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
        for (let n = round * 3; n < round * 3 + 3; n++) {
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
    let holders: Vec<_> = (0..9).map(|_| start(1, HOLDS, 19.0)).collect();
    let mut ended = HashMap::new();
    let mut leavers = 0;
    while !holders.iter().any(|(run, _)| ended.contains_key(run)) {
        assert!(leavers < 40, "nobody has to go");
        let run = service.start(&Job {
            input: Model::Number(f64::from(leavers)),
            ..job(1, LEAVES)
        });
        let call = loop {
            match service.next() {
                Message::Call(call) => break call,
                Message::Ended(run, end) => _ = ended.insert(run, end),
                // The memory of the last one is free.
                Message::Back(_) => {}
                other => panic!("{other:?}"),
            }
        };
        service.answer(&call, &Model::Undefined);
        while !ended.contains_key(&run) {
            match service.next() {
                Message::Ended(run, end) => _ = ended.insert(run, end),
                Message::Back(_) => {}
                other => panic!("{other:?}"),
            }
        }
        ended.remove(&run).unwrap().assert_value("\"done\"");
        leavers += 1;
    }
    // So it is not for what is held.
    assert!(leavers > 3, "{leavers}");
    for end in ended.values() {
        end.assert_limit("process-memory");
    }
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
