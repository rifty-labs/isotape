//! The bound on what a whole process takes, against the real worker: what lies between blocks that are in use counts
//! for no program, only the system knows of it. Programs that stay within every limit of their own can
//! take all memory so: <https://github.com/rifty-labs/isotape/issues/57>.
//!
//! No test measures memory. The bound is 512 MiB and the `buffersMiB` of the programs that are there; most scenes have a
//! lower [mark](with_little_room), so that they need not take gigabytes. Each hostile one takes far more than the bound if
//! nobody stops it, and would come to its end then with a value.
#![cfg(feature = "ptrcomp")]

mod service;

use std::collections::HashMap;

use service::hostile::{DID_NOT_STOP, NEXT, NEXT_RESULT, assert_lost};
use service::{Call, Ended, Job, Message, Model, Outcome, Service, command};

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

/// A worker in which 128 MiB need no explanation. The option takes the room for machine code too, and that for the small blocks
/// that threads keep, V8's own and as many `threads` of runs: there is next to none of either here.
fn with_little_room(threads: i32) -> Service {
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
    command.args(["--mark", &mark.to_string()]);
    let mut service = Service::with(command);
    let first = service.next();
    assert!(matches!(first, Message::Hello), "{first:?}");
    service
}

/// Those that wait for each other in `meet`.
#[derive(Default)]
struct Meeting(HashMap<u32, Call>);

impl Meeting {
    /// What came until all of `runs` have ended. Lets `both` go on when all of them wait that have not ended; the calls of
    /// others stay open.
    fn until_ended(
        &mut self,
        service: &mut Service,
        runs: &[u32],
        both: &[u32],
    ) -> (HashMap<u32, Ended>, Vec<u32>) {
        let (mut ended, mut worn_out) = (HashMap::new(), Vec::new());
        while !runs.iter().all(|run| ended.contains_key(run)) {
            let mut left = both.iter().filter(|run| !ended.contains_key(*run));
            if left.all(|run| self.0.contains_key(run)) {
                for (_, call) in self.0.drain() {
                    service.answer(&call, &Model::Undefined);
                }
            }
            match service.next() {
                Message::Call(call) if both.contains(&call.run) => {
                    self.0.insert(call.run, call);
                }
                Message::Call(_) | Message::Taken(..) => {}
                Message::Ended(run, end) => {
                    ended.insert(run, end);
                }
                Message::WornOut(by) => worn_out.push(by),
                other => panic!("{other:?}"),
            }
        }
        (ended, worn_out)
    }
}

fn goes_on(mut service: Service) {
    service.run(&Job::script(NEXT)).assert_value(NEXT_RESULT);
    service.close().assert_quiet();
}

/// Three programs of one hostile tenant at once, and at least one has to go for the memory of the process. One alone takes less than
/// the bound where that is high: what each thread may keep is in it, for every program that is there.
#[track_caller]
fn whoever_leaves_holes_goes(service: &mut Service) {
    let hostile = [(); 3].map(|()| service.start(&job(99, LEAVES_HOLES)));
    let (first, ended) = service.first_end_of(&hostile);
    ended.assert_limit("process-memory");
    for run in hostile.into_iter().filter(|run| *run != first) {
        service.cancel(run);
        // Or it had to go as well.
        service.end_of(run);
    }
}

#[test]
fn whoever_leaves_holes_goes_and_not_the_neighbour() {
    let mut service = Service::new();
    let neighbour = service.start(&job(2, WAITS));
    let call = service.call_of(neighbour);
    whoever_leaves_holes_goes(&mut service);
    service.answer(&call, &Model::Undefined);
    service.end_of(neighbour).assert_value("\"done\"");
    goes_on(service);
}

/// `malloc` adds a few bytes to each block, so of 512 bytes it takes the next larger place, with those of 520. It adds
/// fewer for `slice`, which fills its buffer itself.
const KEEPS_ANOTHER_SIZE: &str = "export default async (slices) => {
    const kept = [], from = new ArrayBuffer(8192);
    for (const size of [384, 512, 768, 1024, 1536, 2048, 3072, 4096]) {
      const all = [], step = Math.floor(16000 / size);
      for (let n = 0; n < 100 * 2 ** 20; n += size) all.push(new ArrayBuffer(size));
      for (let i = 0; i < all.length; i += step) all[i].transfer(0);
      for (let i = 0; i < all.length; i += step) kept.push(slices ? from.slice(0, size + 8) : new ArrayBuffer(size + 8));
      for (const one of all) if (!one.detached) one.transfer(0);
    }
    await new Promise(() => setTimeout(() => {}, 100_000));
  }";

#[test]
fn a_program_that_keeps_holes_with_another_size_goes_alone() {
    for slices in [0.0, 1.0] {
        let mut service = with_little_room(2);
        let neighbour = service.start(&job(2, WAITS));
        let call = service.call_of(neighbour);
        let hostile = service.start(&Job {
            input: Model::Number(slices),
            ..job(1, KEEPS_ANOTHER_SIZE)
        });
        service.end_of(hostile).assert_limit("process-memory");
        service.answer(&call, &Model::Undefined);
        service.end_of(neighbour).assert_value("\"done\"");
        goes_on(service);
    }
}

/// It was told to stop, does not hear it, and has its memory until the process ends. The others have the seconds that
/// they always have then: nobody of them ends for memory that somebody else is about to give back. It is the same whether
/// it had to stop for that memory or the service had cancelled it before.
#[test]
fn nobody_goes_for_what_a_stopped_program_still_holds() {
    // More than 400 MiB between its blocks.
    let hangs = "export default async (_, host) => {
        const kept = [];
        for (const size of [700, 850, 1000, 1200, 1500, 1750, 2000]) {
          const all = [], step = Math.floor(16000 / size);
          for (let n = 0; n < 75 * 2 ** 20; n += size) all.push(new ArrayBuffer(size));
          for (let i = 0; i < all.length; i++) if (i % step) all[i].transfer(0); else kept.push(all[i]);
        }
        // Calls from inside: whoever hears it knows that the program does not hear any more.
        [].indexOf.call({ length: 2 ** 53 - 1, get 0() { host.meet(); } }, 1);
        return kept.length;
      }";
    let works = "export default async (_, host) => {
        await host.meet();
        const until = Date.now() + 1500;
        while (Date.now() < until);
        return 'done';
      }";
    for is_cancelled in [false, true] {
        let mut service = with_little_room(2);
        let neighbour = service.start(&job(2, works));
        let neighbours = service.call_of(neighbour);
        // With what this one may have, all fit: 640 MiB. When it is gone there are 384.
        let makes_room = service.start(&Job {
            buffers_mib: 256,
            ..job(3, WAITS)
        });
        let last = service.call_of(makes_room);
        let hostile = service.start(&job(1, hangs));
        service.call_of(hostile);
        if is_cancelled {
            service.cancel(hostile);
        }
        service.answer(&last, &Model::Undefined);
        service.end_of(makes_room).assert_value("\"done\"");

        let ended = service.end_of(hostile);
        if is_cancelled {
            assert_eq!(ended.outcome, Outcome::Cancelled);
        } else {
            ended.assert_limit("process-memory");
        }
        assert!(ended.stays);
        service.leaving();
        service.answer(&neighbours, &Model::Undefined);
        service.end_of(neighbour).assert_value("\"done\"");
        assert_lost(&service.close(), 0, DID_NOT_STOP);
    }
}

/// V8 keeps the name of each language that a program has asked about, for ever. Names as long as the buffers lie between them,
/// and keep the pages when the program is gone, with nothing that counts for it. Nobody can be stopped for that, and the
/// neighbour least of all: the process takes no more runs, and those in it go on.
#[test]
fn nobody_goes_for_what_programs_have_left_that_are_gone() {
    let leaves = "export default ([size, seed]) => {
        // One name in each run of pages, which are 16 KiB for these sizes: 'en', parts of 5 to 8 letters, and one that is new
        // each time, together about as long as a buffer.
        const parts = ['en'];
        let left = size - 13;
        for (let letter = 97; left > 0; letter++) {
          const length = Math.max(6, left <= 9 ? left : left < 15 ? 6 : 9);
          parts.push(String.fromCharCode(letter).repeat(length - 1)); left -= length;
        }
        const all = [], each = Math.floor(16 * 1024 / size);
        for (let i = 0; i < 90 * 2 ** 20 / size; i++) {
          all.push(new ArrayBuffer(size));
          if (i % each === 0) {
            const last = 'z' + (seed * 1e6 + i / each).toString(36).padStart(7, '0');
            new Intl.Locale([...parts, last].join('-')).getWeekInfo();
          }
        }
        return 'done';
      }";
    let mut service = with_little_room(1);
    // They leave up to 450 MiB, and with what this one may have there is room for that.
    let neighbour = service.start(&Job {
        buffers_mib: 224,
        ..job(2, WAITS)
    });
    let call = service.call_of(neighbour);
    let mut runs: Vec<u32> = (1_u8..)
        .zip([104.0, 120.0, 136.0, 152.0, 168.0])
        .map(|(seed, size)| {
            service.start(&Job {
                heap_mib: 256,
                input: sizes(&[size, f64::from(seed)]),
                ..job(1, leaves)
            })
        })
        .collect();
    let mut by = None;
    while by.is_none() || !runs.is_empty() {
        match service.next() {
            Message::Ended(run, end) => {
                assert_ne!(run, neighbour, "{end:?}");
                end.assert_value("\"done\"");
                runs.retain(|other| *other != run);
            }
            Message::WornOut(tenant) => by = Some(tenant),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(by, Some(1));
    let next = service.start(&Job::script(NEXT));
    assert_eq!(service.end_of(next).outcome, Outcome::NotBegun);
    service.answer(&call, &Model::Undefined);
    service.end_of(neighbour).assert_value("\"done\"");
    service.close().assert_quiet();
}

/// One program fills and another keeps, both of one tenant. Many short ones fill, and each is gone before the next.
#[test]
fn a_tenant_pays_for_what_its_programs_do_together() {
    let mut service = with_little_room(3);
    let neighbour = service.start(&job(2, WAITS));
    let neighbours = service.call_of(neighbour);
    let keeps = service.start(&Job {
        input: sizes(&SIZES),
        ..job(1, KEEPS)
    });
    let (mut end, mut meeting) = (None, Meeting::default());
    for size in SIZES {
        let fills = service.start(&Job {
            input: sizes(&[size]),
            ..job(1, FILLS)
        });
        let (mut ended, worn_out) = meeting.until_ended(&mut service, &[fills], &[fills, keeps]);
        assert_eq!(worn_out, []);
        end = ended.remove(&keeps);
        if end.is_some() {
            break;
        }
    }
    end.unwrap_or_else(|| service.end_of(keeps))
        .assert_limit("process-memory");
    service.answer(&neighbours, &Model::Undefined);
    service.end_of(neighbour).assert_value("\"done\"");
    goes_on(service);
}

/// Two tenants share the work, and neither has more than its part. There is nobody to choose then, so all go, and the
/// process takes no more runs. It names the one that has taken and let go.
#[test]
fn if_nobody_has_more_than_its_part_all_go() {
    let mut service = with_little_room(3);
    let neighbour = service.start(&job(3, WAITS));
    let and_wait = [&SIZES[..], &[0.0]].concat();
    let [fills, keeps] = [(1, FILLS), (2, KEEPS)].map(|(tenant, code)| {
        service.start(&Job {
            input: sizes(if tenant == 1 { &and_wait } else { &SIZES }),
            ..job(tenant, code)
        })
    });
    let all = [fills, keeps, neighbour];
    let (ended, worn_out) = Meeting::default().until_ended(&mut service, &all, &[fills, keeps]);
    for run in all {
        ended[&run].assert_limit("process-memory");
    }
    assert_eq!(worn_out, [1]);
    service.close().assert_quiet();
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

/// We see about a third of these gaps, which is less than its part. So nobody is above it, and it is who has let go the most
/// that goes. The neighbour has not, and hears nothing of it.
#[test]
fn whoever_hides_its_holes_does_not_get_past_the_bound() {
    let mut service = with_little_room(7);
    let neighbour = service.start(&Job {
        buffers_mib: 8,
        ..job(1, WAITS)
    });
    let call = service.call_of(neighbour);
    // Each keeps about 80 MiB, and they may have 32.
    let hostile = [(); 6].map(|()| {
        service.start(&Job {
            heap_mib: 256,
            buffers_mib: 32,
            ..job(99, HIDES)
        })
    });
    let (first, ended) = service.first_end_of(&hostile);
    ended.assert_limit("process-memory");
    for run in hostile.into_iter().filter(|run| *run != first) {
        service.cancel(run);
        // Or it had to go as well.
        service.end_of(run);
    }
    service.answer(&call, &Model::Undefined);
    service.end_of(neighbour).assert_value("\"done\"");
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
    let mut service = with_little_room(2);
    let runs: Vec<u32> = (1..=8)
        .map(|seed| {
            service.start(&Job {
                input: Model::Number(f64::from(seed)),
                ..job(seed, HONEST_CACHE)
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

/// Each thread for runs keeps some blocks that its program has freed, and here each of them keeps the pages around it. That is on no
/// tenant's account, and nobody has to go for it: neither the honest neighbour, which is near its own limit, nor those that did
/// it. One that leaves gaps goes after that, so somebody has looked.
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
    let mut service = with_little_room(0);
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
        ..job(2, HONEST_CACHE)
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

/// An honest tenant that always has programs there, and whose others come and go. What those had went back with them, so
/// it is not between the blocks of the ones that stay. The hostile one goes, and nobody else.
#[test]
fn a_tenant_does_not_pay_for_what_its_ended_programs_have_given_back() {
    const TAKES: &str = "export default async ([mib, waits, ...sizes], host) => {
        const kept = [];
        for (const size of sizes) {
          for (let n = 0; n < mib * 2 ** 20 / sizes.length; n += size) kept.push(new ArrayBuffer(size));
        }
        if (waits) await host.meet();
        return 'done';
      }";
    let mut service = with_little_room(4);
    let start = |service: &mut Service, mib: f64, waits: f64, of: &[f64]| {
        service.start(&Job {
            input: sizes(&[&[mib, waits], of].concat()),
            ..job(2, TAKES)
        })
    };
    let stay: Vec<u32> = (0..4)
        .map(|_| start(&mut service, 60.0, 1.0, &SIZES[..6]))
        .collect();
    let calls: Vec<Call> = stay.iter().map(|run| service.call_of(*run)).collect();
    for size in &SIZES[..6] {
        let wave: Vec<u32> = (0..4)
            .map(|_| start(&mut service, 115.0, 0.0, &[*size]))
            .collect();
        for run in wave {
            service.end_of(run).assert_value("\"done\"");
        }
    }
    whoever_leaves_holes_goes(&mut service);
    for call in &calls {
        service.answer(call, &Model::Undefined);
    }
    for run in stay {
        service.end_of(run).assert_value("\"done\"");
    }
    goes_on(service);
}

/// More than the scenes with fewer sizes need: a count of what it has let go, of whatever size, would be far above its part.
const MANY_SIZES: [f64; 12] = [
    400.0, 500.0, 600.0, 700.0, 850.0, 1000.0, 1200.0, 1500.0, 1750.0, 2000.0, 2500.0, 3000.0,
];

/// [`with_little_room`] leaves out what threads keep, and that is not part of these scenes: an honest one that is alone for a
/// while has nobody else's buffers to make up for it.
const ROOM_FOR_CACHES: u32 = 256;

/// Works on records of one size after the other, lets all go, and keeps a few new ones of each. Those lie one beside the other:
/// all pages of the others have gone back. A hostile one goes that comes later, and not this one.
#[test]
fn whoever_has_given_its_pages_back_does_not_pay_for_a_few_new_blocks() {
    const WORKS: &str = "export default async (sizes, host) => {
        const kept = [];
        for (const size of sizes) {
          const all = [];
          for (let n = 0; n < 100 * 2 ** 20; n += size) all.push(new ArrayBuffer(size));
          for (const one of all) one.transfer(0);
          for (let n = 0; n < 1.8 * 2 ** 20; n += size) kept.push(new ArrayBuffer(size));
        }
        await host.meet();
        return 'done';
      }";
    let mut service = with_little_room(4);
    let honest = service.start(&Job {
        input: sizes(&MANY_SIZES),
        buffers_mib: ROOM_FOR_CACHES,
        ..job(2, WORKS)
    });
    let call = service.call_of(honest);
    whoever_leaves_holes_goes(&mut service);
    service.answer(&call, &Model::Undefined);
    service.end_of(honest).assert_value("\"done\"");
    goes_on(service);
}

/// The same for a small cache that takes new blocks while others of its tenant fill pages of that size and end.
#[test]
fn a_cache_that_is_renewed_does_not_pay_for_the_programs_beside_it() {
    const RENEWS: &str = "export default async (sizes, host) => {
        const caches = [];
        const renew = (size, cache) => {
          for (let n = 0; n < 1.8 * 2 ** 20; n += size) cache.push(new ArrayBuffer(size));
          for (const old of cache.splice(0, cache.length / 2)) old.transfer(0);
        };
        for (const size of sizes) {
          const cache = Array.from({ length: 1.8 * 2 ** 20 / size }, () => new ArrayBuffer(size));
          caches.push([size, cache]);
          await host.meet();
          renew(size, cache);
          await host.meet();
        }
        for (let round = 0; round < 6; round++) for (const [size, cache] of caches) renew(size, cache);
        await host.meet();
        return 'done';
      }";
    const FILLS_HALF: &str = "export default async (size, host) => {
        const kept = [];
        for (let half = 0; half < 2; half++) {
          for (let n = 0; n < 50 * 2 ** 20; n += size) kept.push(new ArrayBuffer(size));
          await host.meet();
        }
        return 'done';
      }";
    let mut service = with_little_room(4);
    let honest = service.start(&Job {
        input: sizes(&MANY_SIZES),
        buffers_mib: ROOM_FOR_CACHES,
        ..job(2, RENEWS)
    });
    for size in MANY_SIZES {
        let before = service.call_of(honest);
        let beside = service.start(&Job {
            input: Model::Number(size),
            ..job(2, FILLS_HALF)
        });
        let half = service.call_of(beside);
        service.answer(&before, &Model::Undefined);
        let after = service.call_of(honest);
        service.answer(&half, &Model::Undefined);
        let all = service.call_of(beside);
        service.answer(&all, &Model::Undefined);
        service.end_of(beside).assert_value("\"done\"");
        service.answer(&after, &Model::Undefined);
    }
    let last = service.call_of(honest);
    whoever_leaves_holes_goes(&mut service);
    service.answer(&last, &Model::Undefined);
    service.end_of(honest).assert_value("\"done\"");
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
        let (more, by) = Meeting::default().until_ended(&mut service, &runs, &[]);
        ended.extend(more);
        worn_out.extend(by);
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
