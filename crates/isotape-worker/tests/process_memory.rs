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

use service::hostile::{NEXT, NEXT_RESULT};
use service::{Call, Ended, Job, Message, Model, Service, command};

fn job(tenant: u32, code: &str) -> Job<'_> {
    Job {
        tenant,
        heap_mib: 128,
        buffers_mib: 128,
        host: &["meet"],
        ..Job::new(code)
    }
}

/// Waits in a host call for as long as the test likes.
const WAITS: &str = "export default async (_, host) => { await host.meet(); return 'done' }";

/// The program of the issue: fills pages, drops all blocks but one in each, and goes on with the next size.
const LEAVES_HOLES: &str = "export default () => {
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
    const until = Date.now() + 5000;
    while (Date.now() < until);
    return kept.length;
  }";

/// Takes 110 MiB of one size, gives a block of each page back, and when others have taken those, all the rest.
const FILLS: &str = "export default async (sizes, host) => {
    for (const size of sizes) {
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
    return 'done';
  }";

/// Each is of another class of blocks.
const SIZES: [f64; 9] = [
    700.0, 850.0, 1000.0, 1200.0, 1500.0, 1750.0, 2000.0, 2500.0, 3000.0,
];

fn sizes(sizes: &[f64]) -> Model {
    Model::Array(sizes.iter().map(|size| Model::Number(*size)).collect())
}

/// A worker in which 128 MiB need no explanation. The option takes the room for machine code too, 512 MiB, and there is
/// next to none here.
fn with_little_room() -> Service {
    let mut command = command();
    command.args(["--mark", "-384"]);
    let mut service = Service::with(command);
    let first = service.next();
    assert!(matches!(first, Message::Hello), "{first:?}");
    service
}

/// What came until all of `runs` have ended. Lets those that `meet` go on when `together` of them wait; the calls
/// of others stay open.
fn until_ended(
    service: &mut Service,
    runs: &[u32],
    meet: &[u32],
) -> (HashMap<u32, Ended>, Vec<u32>) {
    let mut waiting: HashMap<u32, Call> = HashMap::new();
    let (mut ended, mut worn_out) = (HashMap::new(), Vec::new());
    while !runs.iter().all(|run| ended.contains_key(run)) {
        match service.next() {
            Message::Call(call) if meet.contains(&call.run) => {
                waiting.insert(call.run, call);
            }
            Message::Call(_) | Message::Taken(..) => {}
            Message::Ended(run, end) => {
                ended.insert(run, end);
            }
            Message::WornOut(by) => worn_out.push(by),
            other => panic!("{other:?}"),
        }
        let all = meet.iter().filter(|run| !ended.contains_key(run));
        if all.clone().all(|run| waiting.contains_key(run)) {
            for (_, call) in waiting.drain() {
                service.answer(&call, &Model::Undefined);
            }
        }
    }
    (ended, worn_out)
}

fn goes_on(mut service: Service) {
    service.run(&Job::script(NEXT)).assert_value(NEXT_RESULT);
    service.close().assert_quiet();
}

#[test]
fn whoever_leaves_holes_goes_and_not_the_neighbour() {
    let mut service = Service::new();
    let neighbour = service.start(&job(2, WAITS));
    let call = service.call_of(neighbour);
    let hostile = service.start(&job(1, LEAVES_HOLES));
    service.end_of(hostile).assert_limit("process-memory");
    service.answer(&call, &Model::Undefined);
    service.end_of(neighbour).assert_value("\"done\"");
    goes_on(service);
}

/// One program fills and another keeps, both of one tenant. Many short ones fill, and each is gone before the next.
#[test]
fn a_tenant_pays_for_what_its_programs_do_together() {
    let mut service = with_little_room();
    let neighbour = service.start(&job(2, WAITS));
    let neighbours = service.call_of(neighbour);
    let keeps = service.start(&Job {
        input: sizes(&SIZES),
        ..job(1, KEEPS)
    });
    let mut end = None;
    for size in SIZES {
        let fills = service.start(&Job {
            input: sizes(&[size]),
            ..job(1, FILLS)
        });
        let (mut ended, worn_out) = until_ended(&mut service, &[fills], &[fills, keeps]);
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
    let mut service = with_little_room();
    let neighbour = service.start(&job(3, WAITS));
    let [fills, keeps] = [(1, FILLS), (2, KEEPS)].map(|(tenant, code)| {
        service.start(&Job {
            input: sizes(&SIZES),
            ..job(tenant, code)
        })
    });
    let all = [fills, keeps, neighbour];
    let (ended, worn_out) = until_ended(&mut service, &all, &[fills, keeps]);
    for run in all {
        ended[&run].assert_limit("process-memory");
    }
    assert_eq!(worn_out, [1]);
    service.close().assert_quiet();
}

/// Caches that have been large, and now hold one entry in ten, whichever. Together that is far more between the blocks
/// than the mark, but each has had it within its own limit.
#[test]
fn honest_programs_may_leave_holes_within_their_limits() {
    let cache = "export default async (seed, host) => {
        const random = () => (seed = (seed * 48271) % 2147483647) / 2147483647;
        const cache = [];
        for (let bytes = 0; bytes < 115 * 2 ** 20;) {
          const size = Math.floor(100 * Math.exp(random() * 4));
          cache.push(new Uint8Array(size)); bytes += size;
        }
        await host.meet();
        for (const one of cache) if (random() > 0.1) one.buffer.transfer(0);
        await host.meet();
        // As long as it takes to look several times.
        const until = Date.now() + 1000;
        while (Date.now() < until);
        return 'done';
      }";
    let mut service = with_little_room();
    let runs: Vec<u32> = (1..=8)
        .map(|seed| {
            service.start(&Job {
                input: Model::Number(f64::from(seed)),
                ..job(seed, cache)
            })
        })
        .collect();
    let (ended, worn_out) = until_ended(&mut service, &runs, &runs);
    for end in ended.values() {
        end.assert_value("\"done\"");
    }
    assert_eq!(worn_out, []);
    goes_on(service);
}
