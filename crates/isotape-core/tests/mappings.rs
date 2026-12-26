//! Each in a process of its own: they count the memory mappings of all of it.
#![cfg(target_os = "linux")]

mod common;

use std::process::Command;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use common::{Ended, Outcome, input, program, small, string};
use isotape_core::{Answer, Input, Limits, Lost, Outlet, Program, SharedBytes, SharedBytesById};
use isotape_protocol::Violation;

const CHILD: &str = "ISOTAPE_SCENE";

/// Runs this test again in a process of its own, and there `scene`.
fn alone(name: &str, scene: &str) {
    let ended = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, scene)
        .output()
        .unwrap();
    assert!(
        ended.status.success(),
        "{scene}: {}: {}{}",
        ended.status,
        String::from_utf8_lossy(&ended.stdout),
        String::from_utf8_lossy(&ended.stderr)
    );
}

fn mappings() -> usize {
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    maps.lines().count()
}

/// 4000 functions. The simple compiler makes about 7 KB of `f64.min` whose results are dropped, and the
/// optimizing compiler nothing. The code is jumped over, and each jump back over it brings the function closer
/// to being optimized.
const FUNCTIONS: &str = "
    const leb = (n) => { const out = []; do { const low = n % 128; n = Math.floor(n / 128); out.push(n ? low | 128 : low) } while (n); return out };
    const cat = (...parts) => Uint8Array.from(parts.flatMap((part) => [...part]));
    const section = (id, ...parts) => { const body = cat(...parts); return cat([id], leb(body.length), body) };
    const N = 4000, dropped = Array(130).fill([0x20, 1, 0x20, 1, 0xa4, 0x1a]).flat();
    const body = [1, 1, 0x7c, 3, 0x40, 2, 0x40, 0x20, 0, 0x41, 0, 0x4e, 0x0d, 0, ...dropped, 0x0b,
      0x20, 0, 0x41, 1, 0x6b, 0x22, 0, 0x41, 0, 0x4a, 0x0d, 0, 0x0b, 0x0b];
    const calls = Array.from({ length: N }, (_, i) => [0x41, 0xc0, 0xb8, 2, 0x10, ...leb(i + 1)]);
    const all = cat([0], ...calls, [0x0b]);
    const one = [...leb(body.length), ...body];
    const module = new WebAssembly.Module(cat([0, 97, 115, 109, 1, 0, 0, 0],
      section(1, [2, 0x60, 0, 0, 0x60, 1, 0x7f, 0]), section(3, leb(N + 1), [0], Array(N).fill(1)),
      section(7, [1, 1, 102, 0, 0]), section(10, leb(N + 1), leb(all.length), all, ...Array(N).fill(one))));
    new WebAssembly.Instance(module).exports.f();
    'done'";

/// V8 would give back the pages of each function it has optimized, and each gap is a mapping: 90,000 for five
/// programs. Linux often allows a process 65,530, and V8 ends it when there are no more.
#[test]
fn optimized_functions_leave_no_gaps() {
    if std::env::var_os(CHILD).is_none() {
        return alone("optimized_functions_leave_no_gaps", "functions");
    }
    let limits = Limits {
        cpu_time: Duration::from_secs(60),
        wall_time: Duration::from_secs(60),
        heap_bytes: 128 << 20,
        ..small()
    };
    let code = "export default (script) => (0, eval)(script)";
    let runs = program(code)
        .limits(limits)
        .input(input(&string(FUNCTIONS)));
    let running = common::start(runs).unwrap();
    let ended = running.end();
    let left = mappings();
    running.gone();
    ended.assert_value("\"done\"");
    assert!(left < 1000, "{left} mappings");
}

/// What programs can do to have many mappings, and what they usually do. Each fills `kept`.
#[cfg(feature = "ptrcomp")]
const SCENES: &[(&str, &str)] = &[
    ("nothing", ""),
    ("buffers of 100 bytes", "fill(20000, () => new ArrayBuffer(100)); leaves(7)"),
    ("buffers of 9,000 bytes", "fill(9000, () => new ArrayBuffer(9000)); leaves(3)"),
    ("buffers of 300,000 bytes", "fill(600, () => new ArrayBuffer(300_000)); leaves(2)"),
    ("buffers of 900,000 bytes", "fill(200, () => new ArrayBuffer(900_000)); leaves(2)"),
    ("buffers of all sizes", "fill(6000, (i) => new ArrayBuffer(16 + (i * 7919) % 60000)); leaves(4)"),
    ("large buffers", "fill(60, () => new ArrayBuffer(1e6)); leaves(2)"),
    ("resizable buffers", "fill(120, () => new ArrayBuffer(4096, { maxByteLength: 8192 }))"),
    ("resizable buffers that were cut short", "fill(120, () => { const buffer = new ArrayBuffer(65536, { maxByteLength: 1 << 20 }); new Uint8Array(buffer).fill(1); buffer.resize(4096); return buffer })"),
    ("resizable shared buffers", "fill(120, () => new SharedArrayBuffer(4096, { maxByteLength: 8192 }))"),
    ("memories", "fill(120, () => new WebAssembly.Memory({ initial: 1, maximum: 65536 }))"),
    ("memories that grow", "fill(60, (i) => { const memory = new WebAssembly.Memory({ initial: 1, maximum: 9, shared: i % 2 > 0 }); memory.grow(1); memory.grow(1); return memory })"),
    ("modules", "fill(200, () => called(new WebAssembly.Module(module(false))))"),
    ("modules with a memory", "fill(100, () => called(new WebAssembly.Module(module(true))))"),
    ("instances", "const one = new WebAssembly.Module(module(false)); fill(2000, () => called(one)); leaves(3)"),
    ("tables", "fill(200, () => new WebAssembly.Table({ initial: 10000, element: 'anyfunc' }))"),
    ("machine code", "fill(500, (i) => { const f = new Function('a', `let s = 0; for (let i = 0; i < a; i++) s += i * ${i}; return s`); f(20000); return f }); leaves(3)"),
    ("functions", "fill(20, (i) => (0, eval)(`[${'() => 1,'.repeat(5000)}${i}]`)); leaves(2)"),
    (
        "holes in the table of functions",
        "fill(120, (i) => { const f = (0, eval)(`() => [${'() => 1,'.repeat(4096)}${i}]`); f(); return f }); leaves(2);
         for (let r = 0; r < 200; r++) { new Array(100_000).fill(1.5); if (r % 10 === 0) await rests() }",
    ),
    (
        "objects with a C++ half",
        "fill(200_000, () => new Temporal.Duration(1)); kept = kept.filter((_, i) => i % 3400 === 0);
         for (let r = 0; r < 200; r++) { new Array(100_000).fill(1.5); if (r % 10 === 0) await rests() }",
    ),
    ("regular expressions", "fill(1000, (i) => { const r = new RegExp(`a+b${i}(c|d)*`); for (let k = 0; k < 5; k++) r.test(`aaaab${i}cdcd`); return r })"),
    ("arrays that were cut short", "fill(100, (i) => { const a = new Array(20000).fill(1.1); a.length = i % 2 ? 1 : 15000; return a })"),
    ("holes in the heap", "for (let r = 0; r < 20; r++) { fill(60, (i) => new Array(1000 + (i * 7919) % 90000).fill(i)); kept = kept.filter((_, i) => i % 3 === r % 3); await rests() }"),
    ("maps", "fill(3, () => new Map(Array.from({ length: 50000 }, (_, i) => [i, i])))"),
    ("texts", "fill(50, (i) => ('x'.repeat(200_000) + i).toUpperCase())"),
    ("number formats", "fill(100, (i) => new Intl.NumberFormat('de', { maximumFractionDigits: i % 20 }))"),
    ("all come and go", "for (let r = 0; r < 20; r++) { fill(40, (i) => [new WebAssembly.Memory({ initial: 1 }), new ArrayBuffer(1e6), new WebAssembly.Module(module(false)), new Array(30000).fill(i)]); kept = []; await rests() }"),
    ("usual work", "const text = JSON.stringify(Array.from({ length: 3000 }, (_, i) => ({ i, name: `n${i}`, tags: ['a', i % 7] })));
      for (let i = 0; i < 20; i++) { kept.push(JSON.parse(text).filter((it) => it.i % 50 === i), new TextEncoder().encode(text)); await rests() }
      kept.push(called(new WebAssembly.Module(module(true))), new Uint8Array(5e6).fill(1), new Intl.DateTimeFormat('de').format(0));
      fill(200, (i) => new Uint8Array(16384).fill(i))"),
];

#[cfg(feature = "ptrcomp")]
const TOOLS: &str = "
    let kept = [];
    const rests = () => new Promise((done) => setTimeout(done, 1));
    const fill = (count, make) => { for (let i = 0; i < count; i++) kept.push(make(i)) };
    const leaves = (every) => { kept = kept.filter((_, i) => i % every) };
    const module = (hasMemory) => Uint8Array.of(0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 0x60, 0, 0, 3, 2, 1, 0,
      ...(hasMemory ? [5, 3, 1, 0, 1] : []), 7, 5, 1, 1, 102, 0, 0, 10, 4, 1, 2, 0, 0x0b);
    const called = (module) => { const { exports } = new WebAssembly.Instance(module); exports.f(); return exports };";

/// Its call when a program holds all it wanted, and then its end.
#[cfg(feature = "ptrcomp")]
struct Says(mpsc::Sender<Said>);

/// The number of a call, or the end.
#[cfg(feature = "ptrcomp")]
type Said = Result<Ended, u32>;

#[cfg(feature = "ptrcomp")]
impl Outlet for Says {
    fn call(&self, call: u32, _: &mut Vec<u8>) {
        self.0.send(Err(call)).unwrap();
    }
    fn leaving(&self, _: Lost) {
        eprintln!("a program did not stop");
        std::process::abort();
    }
    fn worn_out(&self, _: u32) {}
    fn ended(&self, body: Vec<u8>) {
        self.0.send(Ok(Ended::read(&body))).unwrap();
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}")
    }
}

/// We count what each thing can cost, see `src/mappings.rs`, and the system says how many mappings there are. If this turns red with a new V8, it has
/// some that we do not know of.
#[cfg(feature = "ptrcomp")]
#[test]
fn a_process_never_has_more_mappings_than_we_count() {
    let Ok(name) = std::env::var(CHILD) else {
        let next = std::sync::Mutex::new(SCENES.iter());
        // Not all at once: each starts several programs.
        std::thread::scope(|threads| {
            for _ in 0..4 {
                threads.spawn(|| {
                    loop {
                        let Some((name, _)) = next.lock().unwrap().next() else {
                            break;
                        };
                        alone("a_process_never_has_more_mappings_than_we_count", name);
                    }
                });
            }
        });
        return;
    };
    const PROGRAMS: usize = 16;
    let (_, scene) = SCENES.iter().find(|(it, _)| *it == name).unwrap();
    let code = format!(
        "{TOOLS}
         export default async (_, {{ holds }}) => {{ await rests(); try {{ {scene} }} catch (error) {{ if (!(error instanceof RangeError)) throw error }} await holds() }}"
    );
    let limits = Limits {
        cpu_time: Duration::from_secs(600),
        wall_time: Duration::from_secs(600),
        heap_bytes: 128 << 20,
        ..Limits::default()
    };
    // What the system says, what we count, and how many of these are for single things.
    let look = || {
        let (before, aside_before) = isotape_core::mappings();
        let there = mappings();
        let (after, aside) = isotape_core::mappings();
        let is_quiet = (before, aside_before) == (after, aside);
        let counted = before.max(after);
        assert!(there <= counted, "{there} mappings, and we count {counted}");
        (there, is_quiet.then_some(after - aside))
    };
    let (says, said) = mpsc::channel();
    let hears = || {
        loop {
            match said.try_recv() {
                Ok(it) => break it,
                Err(_) => look(),
            };
        }
    };
    let runs = [(); PROGRAMS].map(|()| {
        let program = Program::new(&*code)
            .limits(limits.clone())
            .host_function("holds");
        isotape_core::start(program, Says(says.clone())).unwrap()
    });
    for _ in &runs {
        let it = hears();
        assert!(it.is_err(), "{:?}", it.unwrap().outcome);
    }
    let (there, counted) = loop {
        if let (there, Some(counted)) = look() {
            break (there, counted);
        }
    };
    println!("{name}: {there} mappings, and we count {counted} for single things");
    // So that nothing new hides in what is set aside. Those are the process, its libraries, and for each program its isolate and its thread. The
    // larger buffers of a program do not count one by one.
    let large = if scene.contains("1e6") || scene.contains("5e6") {
        3 * 64
    } else {
        0
    };
    let rest = 100 + PROGRAMS * (20 + large);
    assert!(there <= counted + rest, "{there}, {counted} + {rest}");
    for run in &runs {
        run.cancel();
    }
    for _ in &runs {
        assert!(matches!(hears().unwrap().outcome, Outcome::Cancelled));
    }
    drop(runs);
    drop(says);
    // Until all isolates are gone.
    while let Err(mpsc::TryRecvError::Empty) = said.try_recv() {
        look();
    }
    // What programs had is off the count, but for the addresses of their heaps and what `malloc` keeps.
    let (all, aside) = isotape_core::mappings();
    let left = all - aside;
    println!("{name}: {left} are left");
    let has_small_heap = ["nothing", "large", "resizable", "memories", "modules"];
    if has_small_heap.iter().any(|it| name.starts_with(it)) {
        assert!(left < 1000, "{left} are left");
    }
}

/// It has a small part of the memory it may have, and nearly all addresses for heaps. No more than a few pages of each array stay open.
#[cfg(feature = "ptrcomp")]
#[test]
fn a_program_that_cuts_its_arrays_short_ends_no_other() {
    let Ok(length) = std::env::var(CHILD) else {
        for length in ["20000", "40000"] {
            alone("a_program_that_cuts_its_arrays_short_ends_no_other", length);
        }
        return;
    };
    isotape_core::bound_mappings(65_530);
    let start = |code: &str| {
        let limits = Limits {
            cpu_time: Duration::from_secs(600),
            wall_time: Duration::from_secs(600),
            ..Limits::default()
        };
        let program = Program::new(code).limits(limits).host_function("holds");
        let (says, said) = mpsc::channel();
        (isotape_core::start(program, Says(says)).unwrap(), said)
    };
    let (other, its) = start("export default (_, { holds }) => holds()");
    let call = its.recv().unwrap().expect_err("it waits");
    let (_hostile, said) = start(&format!(
        "export default async (_, {{ holds }}) => {{
           const kept = [];
           for (let i = 0; i < 16000; i++) {{
             const array = new Array({length}).fill(1.1);
             array.length = 1;
             kept.push(array);
             if (i % 2000 === 1999) for (let j = 0; j < 200; j++) new Array(10000).fill(1.1);
           }}
           await holds();
         }}"
    ));
    let (mut most, mut most_counted) = (0, 0);
    let end = loop {
        let there = mappings();
        let counted = isotape_core::mappings().0;
        most = most.max(there);
        most_counted = most_counted.max(counted);
        match said.try_recv() {
            Ok(end) => break end,
            Err(gone) => assert_eq!(gone, mpsc::TryRecvError::Empty),
        }
    };
    println!("{length}: {most} mappings, and we count {most_counted}");
    end.expect("it ends before it rests").assert_limit("memory");
    assert!(most > 10_000, "{most}");
    other.answer(call, Answer::Value(input(&string("still here"))));
    its.recv().unwrap().unwrap().assert_value("\"still here\"");
}

/// It has one mapping, and as many bytes as a program gets only when it is stopped for it. If each of its steps counted, a few such programs would
/// have all others end.
#[cfg(feature = "ptrcomp")]
#[test]
fn one_large_string_is_not_many_mappings() {
    if std::env::var_os(CHILD).is_none() {
        return alone("one_large_string_is_not_many_mappings", "large");
    }
    isotape_core::bound_mappings(65_530);
    let before = isotape_core::mappings().0;
    let runs = program("export default () => '\\u1000'.repeat(450_000_000).indexOf('z')");
    let running = common::start(runs.limits(Limits::default())).unwrap();
    let ended = running.end();
    running.gone();
    ended.assert_limit("memory");
    let more = isotape_core::mappings().0 - before;
    assert!(more < 1000, "{more} more");
}

/// Together they would have more than the system allows. Whoever is refused some ends as all others do by then, and not with an error of its own.
#[cfg(feature = "ptrcomp")]
#[test]
fn programs_that_get_too_many_shared_bytes_end_with_the_limit_of_the_process() {
    const PROGRAMS: usize = 64;
    let Ok(scene) = std::env::var(CHILD) else {
        for scene in ["in an answer", "in the input"] {
            alone(
                "programs_that_get_too_many_shared_bytes_end_with_the_limit_of_the_process",
                scene,
            );
        }
        return;
    };
    isotape_core::bound_mappings(65_530);
    let mut by_id = SharedBytesById::default();
    // An array of 950 shared bytes, as a message has it.
    let mut array = vec![10, 0xb6, 7];
    for id in 128..128 + 950 {
        by_id.insert(id, SharedBytes::new(b"a page").unwrap());
        array.extend([12, id as u8 | 0x80, (id >> 7) as u8]);
    }
    let array = Arc::new(array);
    let shared = || Input::in_message(&array, 0).shared_bytes(&by_id);
    let is_in_input = scene == "in the input";
    let runs = [(); PROGRAMS].map(|()| {
        let limits = Limits {
            heap_bytes: 8 << 20,
            wall_time: Duration::from_secs(600),
            ..small()
        };
        let program = Program::new(
            "export default async (_, { more, still }) => {
               try { await more() } catch { console.log('refused') }
               await still()
             }",
        )
        .limits(limits)
        .input(if is_in_input {
            shared()
        } else {
            input(&string(""))
        })
        .host_function("more")
        .host_function("still");
        let (says, said) = mpsc::channel();
        (isotape_core::start(program, Says(says)).unwrap(), said)
    });
    let hears = |said: &mpsc::Receiver<Said>| {
        loop {
            let there = mappings();
            assert!(there < 65_530, "{there}");
            match said.try_recv() {
                Ok(it) => return it,
                Err(gone) => assert_eq!(gone, mpsc::TryRecvError::Empty),
            }
        }
    };
    let first = runs.each_ref().map(|(_, said)| hears(said));
    if is_in_input {
        // How many begin before the process takes no more depends on the machine, and so whether they are stopped. But no other end is right.
        for ((run, said), first) in runs.iter().zip(first) {
            let end = first.or_else(|_| {
                run.cancel();
                hears(said)
            });
            match end.unwrap() {
                Ended {
                    outcome: Outcome::NotBegun | Outcome::Cancelled,
                    ..
                } => {}
                end => end.assert_limit("process-memory"),
            }
        }
        return;
    }
    // All have begun by then.
    let calls = first.map(|it| it.expect_err("one has ended"));
    for ((run, _), call) in runs.iter().zip(calls) {
        run.answer(call, Answer::Value(shared()));
    }
    for (_, said) in &runs {
        // Some get all of theirs, and call once more.
        let end = hears(said).or_else(|_| hears(said));
        let end = end.unwrap();
        end.assert_limit("process-memory");
        assert!(end.stdout.is_empty(), "a program went on: {:?}", end.stdout);
    }
}
