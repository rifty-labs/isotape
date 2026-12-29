//! Hostile programs that use WebAssembly and buffers that can change their size, against the real
//! worker process. See `hostile.rs` for how such a test looks.

mod service;

use std::io::Write as _;

use service::hostile::{
    DID_NOT_STOP, FULL_OR_LATE, NEXT, NEXT_RESULT, STACK_FULL, assert_lost, hostile, hostile_job,
    lost_job,
};
use service::{Ended, Job, LONG, Message, Model, Outcome, Service, show, string};

/// Takes nothing of `buffersMiB`. `attempt` gives an error as a text instead of throwing it.
const COUNT: &str = "
    const attempt = (what) => { try { return what() } catch (error) { return String(error) } };
    const count = (what) => {
      let done = 0;
      const error = attempt(() => { for (; done < 1e6; done++) what() });
      return [done, error];
    };
    ";

/// Makes modules byte by byte.
const TOOLS: &str = "
    const leb = (n) => {
      const out = [];
      do { const low = n % 128; n = Math.floor(n / 128); out.push(n ? low | 128 : low) } while (n);
      return out;
    };
    const cat = (...parts) => {
      parts = parts.map((part) => part instanceof Uint8Array ? part : Uint8Array.from(part));
      const all = new Uint8Array(parts.reduce((sum, part) => sum + part.length, 0));
      let at = 0;
      for (const part of parts) { all.set(part, at); at += part.length }
      return all;
    };
    const times = (n, bytes) => {
      const all = new Uint8Array(n * bytes.length);
      for (let i = 0; i < n; i++) all.set(bytes, i * bytes.length);
      return all;
    };
    const section = (id, ...parts) => { const body = cat(...parts); return cat([id], leb(body.length), body) };
    const wasm = (...sections) => cat([0, 97, 115, 109, 1, 0, 0, 0], ...sections);
    // One function without parameters, exported as `f`.
    const T0 = section(1, [1, 0x60, 0, 0]), F0 = section(3, [1, 0]), E0 = section(7, [1, 1, 102, 0, 0]);
    const empty = wasm(T0, F0, E0, section(10, [1, 2, 0, 0x0b]));
    ";

fn script(source: &str) -> String {
    format!("{COUNT}{TOOLS}{source}")
}

fn job(source: &str) -> Job<'static> {
    Job::script(&script(source))
}

fn run(source: &str) -> Ended {
    hostile(LONG, &script(source))
}

/// Runs `before`, waits for an answer to `host.wait()`, and gives the value of `after`, which can use what
/// `before` has defined.
fn waits(before: &str, after: &str) -> Job<'static> {
    Job {
        host: &["wait"],
        input: string(&script(&format!("{before}; () => {after}"))),
        ..Job::new(
            "export default async (script, host) => {
               const after = (0, eval)(script);
               await host.wait();
               return after();
             }",
        )
    }
}

// Memory.

/// The two guests of <https://github.com/rifty-labs/isotape/issues/4>, and their kin. A program has
/// 64 MiB here.
#[test]
fn memories_and_resizable_buffers_count_toward_the_limit() {
    const MIB: &str = "1 << 20, { maxByteLength: 1 << 20 }";
    for make in [
        format!("new ArrayBuffer({MIB})"),
        format!("new SharedArrayBuffer({MIB})"),
        "new WebAssembly.Memory({ initial: 16 }).buffer".into(),
        "new WebAssembly.Memory({ initial: 16, maximum: 16, shared: true }).buffer".into(),
    ] {
        let source = format!(
            "{COUNT} const kept = [];
             const make = () => {{ const it = {make}; new Uint8Array(it).fill(1); kept.push(it) }};
             const [made, error] = count(make);
             // With one less there is room for one, and for no more.
             kept.pop();
             [made, error.startsWith('RangeError: '), count(make)[0], kept.length]"
        );
        hostile(LONG, &source).assert_value("[64,true,1,64]");
    }
}

/// All kinds take from one limit, also the ordinary buffers.
#[test]
fn every_kind_of_buffer_counts_toward_the_same_limit() {
    let source = "const kept = [
           new Uint8Array(16 << 20), new ArrayBuffer(16 << 20, { maxByteLength: 16 << 20 }),
           new WebAssembly.Memory({ initial: 256 }), new SharedArrayBuffer(16 << 20)];
         [() => new Uint8Array(1), () => new ArrayBuffer(1, { maxByteLength: 1 }),
          () => new WebAssembly.Memory({ initial: 1 }), () => new SharedArrayBuffer(1),
          // Nothing of these is open, so they fit.
          () => new WebAssembly.Memory({ initial: 0 }), () => new ArrayBuffer(0, { maxByteLength: 1 })]
           .map((make) => attempt(make).toString().split(':')[0])";
    hostile(LONG, &format!("{COUNT}{source}")).assert_value(
        r#"["RangeError","RangeError","RangeError","RangeError","[object WebAssembly.Memory]","[object ArrayBuffer]"]"#,
    );
}

/// A refusal leaves everything as it was: the size, what is in it, and what is still free.
#[test]
fn growing_past_the_limit_is_refused_and_growing_up_to_it_is_not() {
    // `f(n)` is `memory.grow`. The memory has one page, 64 KiB, and the limit is 1024. The bytes of the
    // module and what made them count too, so not all of these are free.
    let grow = "const module = new WebAssembly.Module(wasm(
           section(1, [1, 0x60, 1, 0x7f, 1, 0x7f]), F0, section(5, [1, 0, 1]),
           section(7, [2, 1, 102, 0, 0, 1, 109, 2, 0]), section(10, [1, 6, 0, 0x20, 0, 0x40, 0, 0x0b])));
         const { f, m } = new WebAssembly.Instance(module).exports;";
    run(&format!(
        "{grow}
         new Uint8Array(m.buffer)[0] = 7;
         const refused = [f(1024), attempt(() => m.grow(1024)).split(':')[0], m.buffer.byteLength];
         let pages = f(1000);
         while (f(1) !== -1) pages = f(0);
         [refused, pages > 1015 && pages <= 1024, m.buffer.byteLength === pages << 16,
          attempt(() => m.grow(1)).split(':')[0], new Uint8Array(m.buffer)[0], f(0) === pages]"
    ))
    .assert_value(r#"[[-1,"RangeError",65536],true,true,"RangeError",7,true]"#);
    for (kind, resize) in [("ArrayBuffer", "resize"), ("SharedArrayBuffer", "grow")] {
        let source = format!(
            "{COUNT} const buffer = new {kind}(1 << 20, {{ maxByteLength: 1 << 30 }});
             new Uint8Array(buffer)[0] = 7;
             const to = (size) => attempt(() => {{ buffer.{resize}(size) }})?.split(':')[0];
             [to((64 << 20) + 1), buffer.byteLength, to(64 << 20), buffer.byteLength,
              to((64 << 20) + 1), new Uint8Array(buffer)[0], new Uint8Array(buffer).at(-1)]"
        );
        hostile(LONG, &source)
            .assert_value(r#"["RangeError",1048576,undefined,67108864,"RangeError",7,0]"#);
    }
}

/// V8 asks once for a buffer that grows, and again and again for one it makes. If we took the first for the
/// second, V8's next word about a full heap would not stop the program, and its process would be lost.
#[test]
fn a_refused_buffer_does_not_hide_a_full_heap() {
    for refused in [
        "new ArrayBuffer(0, { maxByteLength: 1 << 30 }).resize(1 << 30)",
        "new SharedArrayBuffer(0, { maxByteLength: 1 << 30 }).grow(1 << 30)",
        "new WebAssembly.Memory({ initial: 0 }).grow(16384)",
        "new ArrayBuffer(1 << 30, { maxByteLength: 1 << 30 })",
        "new ArrayBuffer(1 << 30)",
    ] {
        run(&format!(
            "for (let i = 0; i < 3; i++) {{
               if (!String(attempt(() => {refused})).startsWith('RangeError')) throw 'not refused';
             }}
             const kept = [];
             for (;;) kept.push([kept.length])"
        ))
        .assert_limit("memory");
    }
}

#[test]
fn two_programs_are_charged_each_for_its_own() {
    let mut service = Service::new();
    let hold = "const kept = [];
         const fill = () => count(() => kept.push(new WebAssembly.Memory({ initial: 16 })))[0];
         for (let i = 0; i < 60; i++) kept.push(new WebAssembly.Memory({ initial: 16 }));";
    let beside = service.start(&waits(hold, "fill() + kept.length"));
    let call = service.call_of(beside);
    for _ in 0..3 {
        service
            .run(&job(&format!("{hold} fill() + kept.length")))
            .assert_value("66");
    }
    service.answer(&call, &Model::Undefined);
    service.end_of(beside).assert_value("66");
    service.close().assert_quiet();
}

/// V8 frees some of them on threads of its own.
#[test]
fn memory_that_nobody_holds_does_not_count() {
    run("for (let i = 0; i < 2000; i++) {
           new WebAssembly.Memory({ initial: 160 });
           new ArrayBuffer(10 << 20, { maxByteLength: 10 << 20 });
         }
         'done'")
    .assert_value("\"done\"");
}

/// A memory without a maximum reserves 4 GiB of addresses, one with addresses of 64 bits up to 16.
#[test]
fn addresses_have_a_limit_and_the_neighbours_keep_theirs() {
    let mut service = Service::new();
    let beside = service.start(&waits("", "new WebAssembly.Memory({ initial: 1 }).grow(1)"));
    let call = service.call_of(beside);
    // All of these at once, and each has what it would have alone.
    let runs = [
        ("new WebAssembly.Memory({ initial: 0 })", 128),
        (
            "new WebAssembly.Memory({ initial: 0n, address: 'i64' })",
            64,
        ),
        ("new ArrayBuffer(0, { maxByteLength: 2 ** 40 })", 1),
        ("new ArrayBuffer(0, { maxByteLength: 1 })", 128),
    ]
    .map(|(make, made)| {
        let source = format!("const kept = [], [made, error] = count(() => kept.push({make}))");
        let run = service.start(&waits(&source, "[made, error.split(':')[0]]"));
        (service.call_of(run), made)
    });
    for (call, made) in runs {
        service.answer(&call, &Model::Undefined);
        let expected = format!("[{made},\"RangeError\"]");
        service.end_of(call.run).assert_value(&expected);
    }
    service.answer(&call, &Model::Undefined);
    service.end_of(beside).assert_value("1");
    service.close().assert_quiet();
}

// Modules.

#[test]
fn web_assembly_works() {
    run("(async () => {
           const add = wasm(section(1, [1, 0x60, 2, 0x7f, 0x7f, 1, 0x7f]), F0, E0,
             section(10, [1, 7, 0, 0x20, 0, 0x20, 1, 0x6a, 0x0b]));
           const { Module, Instance } = WebAssembly;
           const module = await WebAssembly.compile(add);
           const both = await WebAssembly.instantiate(add);
           return [
             new Instance(new Module(add)).exports.f(1, 2),
             module instanceof Module, both.module instanceof Module, both.instance.exports.f(2, 3),
             (await WebAssembly.instantiate(module)).exports.f(3, 4),
             WebAssembly.validate(add), WebAssembly.validate(add.subarray(1)),
             await WebAssembly.compile(add.subarray(1)).catch((error) => error.name),
             await WebAssembly.compile(5).catch((error) => error.name),
             attempt(() => WebAssembly.validate(5)).split(':')[0],
             new WebAssembly.Tag({ parameters: ['i32'] }) instanceof WebAssembly.Tag];
         })()")
    .assert_value(r#"[3,true,true,5,7,true,false,"CompileError","TypeError","TypeError",true]"#);
}

/// The order of V8's own `instantiate`: is it a module, are the imports an object, and only then the bytes.
#[test]
fn instantiate_takes_what_v8s_own_takes() {
    run("(async () => {
           // A section without a name: V8 gives a copy of it to who asks for that name.
           const module = new WebAssembly.Module(cat(empty, section(0, [0], Array(1000).fill(7))));
           const fails = (...args) => WebAssembly.instantiate(...args).then(() => 'fine', (error) => error.name);
           let asked = 0;
           const options = { get builtins() { asked++ } };
           const bad = [];
           for (const imports of [null, 1, 'x']) {
             bad.push(await fails(new Uint8Array(3), imports, options), await fails(module, imports));
           }
           const good = [await fails(empty, () => 0), await fails(empty, {}), await fails(empty)];
           const kept = [];
           count(() => kept.push(new ArrayBuffer(1 << 20)));
           count(() => kept.push(new ArrayBuffer(100)));
           return [new Set(bad).size, bad[0], asked, good, await fails(module)];
         })()")
    .assert_value(r#"[1,"TypeError",0,["fine","fine","fine"],"fine"]"#);
}

/// V8's own `validate` throws only for what is no source of bytes. Whatever goes wrong with the options is
/// `false`, and nothing that a program can change has a say.
#[test]
fn validate_says_false_when_v8s_own_does() {
    run("const seen = [];
         const options = new Proxy({ get builtins() { return ['js-string'] } }, {
           has(target, key) { seen.push('has ' + key); return key in target },
           get(target, key) { seen.push('get ' + key); return target[key] },
         });
         const fine = [undefined, null, 1, {}, options].map((it) => WebAssembly.validate(empty, it));
         const never = { get builtins() { seen.push('never') } };
         Object.defineProperty(WebAssembly.CompileError, Symbol.hasInstance, { value: () => false });
         [fine, seen,
           WebAssembly.validate(empty, { builtins: { length: 1n } }),
           WebAssembly.validate(empty, { get builtins() { throw 42 } }),
           WebAssembly.validate(empty, { get importedStringConstants() { throw 42 } }),
           WebAssembly.validate(new Uint8Array(3)), WebAssembly.validate(new Uint8Array(0)),
           attempt(() => WebAssembly.validate(5, never)).split(':')[0], seen.length]")
    .assert_value(
        r#"[[true,true,true,true,true],["get builtins","has importedStringConstants"],false,false,false,false,false,"TypeError",2]"#,
    );
}

#[test]
fn what_cannot_work_yet_says_so() {
    run("[attempt(() => WebAssembly.promising(() => 1)), attempt(() => new WebAssembly.Suspending(() => 1))]")
        .assert_value(
            r#"["Error: WebAssembly.promising is not available: isotape cannot suspend WebAssembly yet","Error: WebAssembly.Suspending is not available: isotape cannot suspend WebAssembly yet"]"#,
        );
}

/// One kind of section each, with ever more entries. V8 is never asked for a module that would stop the
/// program: it gets an error, or the module is good.
#[test]
fn a_huge_module_of_any_kind_is_refused_or_fits() {
    let kinds = [
        ("types", "vec(1, [0x5f, 0])"),
        ("functions of types", "vec(1, [0x60, 0, 0])"),
        ("imports", "T0, vec(2, [0, 0, 0, 0])"),
        ("imported globals", "vec(2, [0, 0, 3, 0x7f, 0])"),
        ("imported tags", "T0, vec(2, [0, 0, 4, 0, 0])"),
        ("functions", "T0, vec(3, [0]), vec(10, [2, 0, 0x0b])"),
        ("tables", "vec(4, [0x70, 0, 0])"),
        ("memories", "vec(5, [0, 0])"),
        ("tags", "T0, vec(13, [0, 0])"),
        ("globals", "vec(6, [0x7f, 0, 0x41, 0, 0x0b])"),
        (
            "segments",
            "T0, F0, section(4, [1, 0x70, 0, 0]), vec(9, [1, 0, 0]), section(10, [1, 2, 0, 0x0b])",
        ),
        (
            "elements",
            "T0, F0, section(9, [1, 1, 0], leb(n), times(n, [0])), section(10, [1, 2, 0, 0x0b])",
        ),
        ("data", "vec(11, [1, 0])"),
        ("bytes", "section(11, [1, 1], leb(n), times(n, [0]))"),
        ("sections", "times(n, section(0, [0]))"),
        ("a section", "section(0, [0], times(n, [0]))"),
        (
            "names",
            "T0, F0, section(10, [1, 2, 0, 0x0b]), section(0, [4, 110, 97, 109, 101], section(1, leb(n), times(n, [0, 0])))",
        ),
        (
            "hints for functions",
            "section(0, [25], HINTS, leb(n), noHints(n))",
        ),
        // Sizes between those: each kind is tried only with twice as many as before.
        (
            "hints for more functions",
            "section(0, [25], HINTS, leb(1.6 * n), noHints(1.6 * n))",
        ),
    ];
    // Each in a process of its own, as many at a time as there are threads for tests of a small machine.
    std::thread::scope(|threads| {
        for part in kinds.chunks(kinds.len().div_ceil(4)) {
            threads.spawn(move || {
                for (kind, sections) in part {
                    let source = script(&format!(
                        "const vec = (id, entry) => section(id, leb(n), times(n, entry));
                         const HINTS = Array.from('metadata.code.branch_hint', (letter) => letter.charCodeAt());
                         // For each function its number, one after the other, and that it has none.
                         const noHints = (n) => {{
                           const all = new Uint8Array(5 * n);
                           let at = 0;
                           for (let i = 0; i < n; i++) {{
                             let rest = i;
                             for (; rest > 127; rest >>= 7) all[at++] = rest | 128;
                             all[at++] = rest;
                             at++;
                           }}
                           return all.subarray(0, at);
                         }};
                         let n = 1000, error;
                         while (!error && n < 2e7) {{
                           const bytes = wasm({sections});
                           try {{ new WebAssembly.Module(bytes); n *= 2 }}
                           catch (caught) {{ error = caught }}
                         }}
                         error?.name"
                    ));
                    let ended = hostile_job(&Job {
                        heap_mib: 1000,
                        buffers_mib: 1000,
                        ..Job::script(&source)
                    });
                    let Outcome::Ok(name) = &ended.outcome else {
                        panic!("{kind}: {ended:?}");
                    };
                    let names = [
                        string("RangeError"),
                        string("CompileError"),
                        Model::Undefined,
                    ];
                    assert!(names.contains(name), "{kind}: {name:?}");
                }
            });
        }
    });
}

/// `named(n, step, len)`: a module with `n` empty names of functions, whose numbers are `step` apart. `len`: what the part with them says
/// it has. It exports `f`, which calls its import.
const NAMED: &str = "
    const named = (n, step, len = 'names.length') => {
      const all = new Uint8Array(5 * n);
      let at = 0;
      for (let i = 0; i < n; i++) {
        let rest = Math.floor(i * step);
        for (; rest > 127; rest >>= 7) all[at++] = rest | 128;
        all[at++] = rest;
        // An empty name.
        at++;
      }
      const names = cat(leb(n), all.subarray(0, at));
      return wasm(T0, section(2, [1, 0, 0, 0, 0]), section(3, [1, 0]), section(7, [1, 1, 102, 0, 1]),
        section(10, [1, 4, 0, 0x10, 0, 0x0b]),
        section(0, [4, 110, 97, 109, 101, 1], leb(len === 'names.length' ? names.length : len), names));
    };
    const link = (module, f) => new WebAssembly.Instance(module, { '': { '': f } }).exports.f;
    let stack;
    const get = () => { stack = new Error('x').stack };
    // These take a good part of what a program may have beside the names.
    const kept = [];
    const fill = (n) => { for (let i = 0; i < n; i++) kept.push(new ArrayBuffer(1)) };
    ";
const TOO_MANY_NAMES: &str = "RangeError: too many or too long names in WebAssembly modules: those of the functions in all modules \
    of a program together can take 120 MiB. Names of imports and exports count too. A module without the section `name` needs less, \
    and so do fewer or shorter names";

/// V8 makes a map of the names of functions when an error is made with such a function in its stack, long after it has made the module.
#[test]
fn names_of_functions_cost_no_thread() {
    // V8 reads all of them, whatever length the part with them says it has.
    let cases = [
        ("6e6, 1", true),
        ("6e6, 1, 0", true),
        ("1.6e6, 1", true),
        ("1.5e6, 1", false),
        // V8 needs the most when they are just so far apart.
        ("1.5e6, 4", false),
        ("1.5e6, 4.1", false),
    ];
    for (names, is_refused) in cases {
        let source = script(&format!(
            "{NAMED}
             const module = attempt(() => new WebAssembly.Module(named({names})));
             if (typeof module === 'string') {{
               module.split(':')[0];
             }} else {{
               fill(6e5);
               link(module, get)();
               typeof stack;
             }}"
        ));
        // It fails if the process has gone.
        let ended = hostile_job(&Job {
            heap_mib: 1000,
            buffers_mib: 1000,
            ..Job::script(&source)
        });
        if is_refused {
            ended.assert_value(r#""RangeError""#);
        } else {
            assert_is_text_or_memory(&ended);
        }
    }
}

fn assert_is_text_or_memory(ended: &Ended) {
    let is_fine = match &ended.outcome {
        Outcome::Ok(kind) => *kind == string("string"),
        outcome => *outcome == Outcome::Limit("memory"),
    };
    assert!(is_fine, "{ended:?}");
}

/// One error can come through many modules. A module that is refused does not count, so a smaller one still fits.
#[test]
fn names_of_functions_count_together_for_all_modules() {
    run(&format!(
        "{NAMED}
         const large = named(5e5, 1), small = named(6e4, 1);
         const [made, error] = count(() => new WebAssembly.Module(large));
         [made, error, count(() => WebAssembly.validate(small))[0]]"
    ))
    .assert_value(&format!(r#"[3,"{TOO_MANY_NAMES}",1]"#));

    // As many as fit, beside much else.
    for step in [1.0, 4.0, 4.1] {
        let source = script(&format!(
            "{NAMED}
             const all = [];
             for (let i = 0; i < 3; i++) all.push(new WebAssembly.Module(named(5e5 + i, {step})));
             fill(1.2e6);
             all.reduce((f, module) => link(module, f), get)();
             typeof stack"
        ));
        assert_is_text_or_memory(&hostile_job(&Job {
            heap_mib: 1000,
            buffers_mib: 1000,
            ..Job::script(&source)
        }));
    }
}

/// V8 copies the names of all functions that a module imports or exports, if one without a name of its own is in the stack of an error, and
/// it makes a string of a name.
#[test]
fn long_names_count_together_for_all_modules_too() {
    let import =
        "wasm(T0, section(2, [1], leb(len), long, leb(len), long, [0, 0]), section(3, [1, 0]),
        section(7, [1, 1, 102, 0, 1]), code)";
    let export = "wasm(T0, section(2, [1, 0, 0, 0, 0]), section(3, [1, 0]), section(7, [2], leb(len), long, [0, 1], [1, 102, 0, 1]), code)";
    let own = "cat(wasm(T0, section(2, [1, 0, 0, 0, 0]), section(3, [1, 0]), section(7, [1, 1, 102, 0, 1]), code),
        section(0, [4, 110, 97, 109, 101, 1, 0, 1, 1], leb(len), wide))";
    for (module, len, fit) in [
        (import, 5e5, 20),
        (export, 1e6, 20),
        (own, 4e6, 7),
        (own, 3e7, 1),
    ] {
        for buffers in [0.0, 6e5] {
            let source = script(&format!(
                "{NAMED}
                 const len = {len}, long = new Uint8Array(len).fill(97), code = section(10, [1, 4, 0, 0x10, 0, 0x0b]);
                 // One character that is not Latin-1, so V8 needs the most for it.
                 const wide = long.slice();
                 wide.set([0xc4, 0x81]);
                 const all = [];
                 const error = attempt(() => {{ for (;;) all.push(new WebAssembly.Module({module})) }});
                 fill({buffers});
                 const name = String.fromCharCode(...long.subarray(0, 1)).repeat(len);
                 const from = (f) => ({{ '': {{ '': f }}, [name]: {{ [name]: f }} }});
                 all.reduce((f, module) => new WebAssembly.Instance(module, from(f)).exports.f, get)();
                 [all.length, error, typeof stack]"
            ));
            // It fails if the process has gone.
            let ended = hostile_job(&Job {
                heap_mib: 1000,
                buffers_mib: 1000,
                ..Job::script(&source)
            });
            if ended.outcome != Outcome::Limit("memory") || buffers == 0.0 {
                ended.assert_value(&format!(r#"[{fit},"{TOO_MANY_NAMES}","string"]"#));
            }
        }
    }
}

/// Each way to a module counts, those that only check one too.
#[test]
fn a_program_can_make_only_so_many_modules_and_instances() {
    for make in [
        "new WebAssembly.Module(empty)",
        "WebAssembly.validate(empty)",
        "WebAssembly.validate(new Uint8Array(3))",
        "new (class extends WebAssembly.Module {})(empty)",
        "Reflect.construct(WebAssembly.Module, [empty], Object)",
        "new (Object.getPrototypeOf(new WebAssembly.Module(empty)).constructor)(empty)",
    ] {
        run(&format!(
            "const [made, error] = count(() => {make});
             [made <= 256, error, attempt(() => WebAssembly.validate(empty)) === error]"
        ))
        .assert_value(
            r#"[true,"RangeError: too many WebAssembly modules: a program can compile or validate 256",true]"#,
        );
    }
    for make in ["compile", "instantiate"] {
        run(&format!(
            "(async () => {{
               let made = 0;
               try {{ for (;; made++) await WebAssembly.{make}(empty) }} catch (error) {{ return [made, error.name] }}
             }})()"
        ))
        .assert_value(r#"[256,"RangeError"]"#);
    }
    run("const module = new WebAssembly.Module(empty), kept = [];
         count(() => kept.push(new WebAssembly.Instance(module)))")
    .assert_value(
        r#"[16384,"RangeError: too many WebAssembly instances: a program can make 16384"]"#,
    );
}

/// `importing(n)`: a module that imports `n` functions, all of them `from['']['']`.
const IMPORTING: &str = "
    const importing = (n) => wasm(T0, section(2, leb(n), times(n, [0, 0, 0, 0])));
    const from = { '': { '': () => {} } };
    ";
const TOO_MANY_IMPORTS: &str =
    "RangeError: too many WebAssembly imports: all instances of a program together can have 65536";

/// However it makes them, and also those that fail.
#[test]
fn all_instances_of_a_program_have_only_so_many_imports() {
    run(&format!(
        "{IMPORTING}
         const {{ Module, Instance, instantiate }} = WebAssembly, one = new Module(importing(1)), none = new Module(empty);
         const large = importing(1500), module = new Module(large);
         (async () => {{
           const more = async () => {{ try {{ await instantiate(one, from) }} catch (error) {{ return String(error) }} }};
           for (let i = 0; i < 40; i++) new Instance(module, from);
           new (class extends Instance {{}})(module, from);
           await instantiate(module, from);
           const {{ instance }} = await instantiate(large, from);
           new Instance(new Module(importing(1036)), from);
           new Instance(none).exports.f();
           return [instance instanceof Instance, attempt(() => new Instance(one, from)), await more(),
             attempt(() => Reflect.construct(Instance, [one, from], Object))];
         }})()"
    ))
    .assert_value(&format!(
        r#"[true,"{TOO_MANY_IMPORTS}","{TOO_MANY_IMPORTS}","{TOO_MANY_IMPORTS}"]"#
    ));
    run(&format!(
        "{IMPORTING}
         const make = (n) => attempt(() => new WebAssembly.Instance(new WebAssembly.Module(importing(n)), {{}})).slice(0, 10);
         const all = new Set(Array.from({{ length: 43 }}, () => make(1500)));
         [...all, make(1035), make(2), make(1), make(1)]"
    ))
    .assert_value(r#"["TypeError:","TypeError:","RangeError","TypeError:","RangeError"]"#);
}

/// The largest module we know has 834. One that is refused does not count.
#[test]
fn an_instance_has_only_so_many_imports() {
    run(&format!(
        "{IMPORTING}
         const make = (n) => new WebAssembly.Instance(new WebAssembly.Module(importing(n)), from) instanceof WebAssembly.Instance;
         [...new Set(Array.from({{ length: 50 }}, () => attempt(() => make(1501)))), make(1500)]"
    ))
    .assert_value(
        r#"["RangeError: too many WebAssembly imports: one instance can have 1500",true]"#,
    );
}

/// V8 keeps something of each import for the whole process, in which other tenants have programs.
#[test]
fn a_program_that_imports_without_end_costs_its_neighbour_nothing() {
    let mut command = service::command();
    command.arg("--shared-process");
    let mut service = Service::with(command);
    assert!(matches!(service.next(), Message::Hello));
    let beside = service.start(&Job {
        tenant: 1,
        ..waits(
            &format!("{IMPORTING} const module = new WebAssembly.Module(importing(100))"),
            "new WebAssembly.Instance(module, from) instanceof WebAssembly.Instance",
        )
    });
    let call = service.call_of(beside);
    // A thousand types, and each instance gets a function with another number of parameters. So all of it is new to V8.
    let source = "
        const kinds = [0x7f, 0x7e, 0x7d, 0x7c], types = [], imports = [];
        for (let i = 0; i < 1000; i++) {
          types.push(0x60, 5, ...[0, 1, 2, 3, 4].map((k) => kinds[i >> 2 * k & 3]), 0);
          imports.push(0, 0, 0, ...leb(i));
        }
        const module = new WebAssembly.Module(wasm(section(1, leb(1000), types), section(2, leb(1000), imports)));
        const names = [];
        for (;; names.push('a' + names.length)) new WebAssembly.Instance(module, { '': { '': new Function(...names, '') } });";
    let ended = service.run(&Job {
        tenant: 2,
        ..job(source)
    });
    let Outcome::Error(error) = &ended.outcome else {
        panic!("{ended:?}");
    };
    assert_eq!(
        format!("{}: {}", error.name, error.message),
        TOO_MANY_IMPORTS
    );
    service.answer(&call, &Model::Undefined);
    service.end_of(beside).assert_value("true");
    // And the process takes the next one.
    service.run(&Job::script(NEXT)).assert_value(NEXT_RESULT);
    service.close().assert_quiet();
}

/// Alone and beside a program of another tenant, which goes on as if nothing had been. The process stays, whatever the program has done.
///
/// But for one thing, which is the promise of docs/api.md under "Programs that do not stop": among strangers a program has a second to
/// stop in, and that is real time. If its thread did not get a processor for so long, the process is given up for that and for nothing
/// else. The neighbour ends as always, and the next run is handed back. That is let pass once in the whole test, and the same program
/// then has to stop in a new process. So a machine that stood still once passes, and a program that never stops does not, even if
/// it is the only one here that does so.
#[test]
fn tables_that_grow_without_end_end_only_their_program() {
    let grows = |element: &str, first: &str| {
        script(&format!(
            "for (const all = [];;) {{
               const it = new WebAssembly.Table({{ element: '{element}', initial: {first} }});
               all.push(it);
               while (it.length <= 9_800_000) it.grow(200_000);
             }}"
        ))
    };
    let start = || {
        let mut command = service::command();
        command.arg("--shared-process");
        let mut service = Service::with(command);
        assert!(matches!(service.next(), Message::Hello));
        service
    };
    let mut given_up: Option<(String, Ended)> = None;
    for has_neighbour in [false, true] {
        let mut service = start();
        for element in ["anyfunc", "externref"] {
            for heap_mib in [16, 32, 128] {
                // In small steps, and as large as one can be in a single one.
                for first in ["1000", "10_000_000"] {
                    let what = format!(
                        "{element}, {heap_mib} MiB, {first} at first, beside another: {has_neighbour}"
                    );
                    eprintln!("{what}");
                    loop {
                        let beside = has_neighbour.then(|| {
                            let beside = service.start(&Job {
                                tenant: 1,
                                ..waits(
                                    "const all = new WebAssembly.Table({ element: 'anyfunc', initial: 100_000 })",
                                    "all.grow(100_000) + all.length",
                                )
                            });
                            (beside, service.call_of(beside))
                        });
                        let ended = service.run(&Job {
                            tenant: 2,
                            heap_mib,
                            ..Job::script(&grows(element, first))
                        });
                        if ended.outcome != Outcome::Limit("memory") {
                            panic!("{what}: {ended:?}, {:?}", service.last_words());
                        }
                        if ended.stays {
                            service.leaving();
                        }
                        if let Some((beside, call)) = beside {
                            service.answer(&call, &Model::Undefined);
                            service.end_of(beside).assert_value("300000");
                        }
                        if ended.stays {
                            assert_lost(&service.close(), 0, DID_NOT_STOP);
                            // With a processor for all that time it is most likely V8 that did not stop.
                            assert!(ended.cpu_ms < 900.0, "{what}: {ended:?}");
                            assert!(
                                given_up.is_none(),
                                "{what}: {ended:?}, and before it {given_up:?}"
                            );
                            // Not `eprintln!`: of a test that passes, `cargo test` would not show it.
                            writeln!(
                                std::io::stderr(),
                                "given up once, now again: {what}: {ended:?}"
                            )
                            .unwrap();
                            given_up = Some((what.clone(), ended));
                            service = start();
                            continue;
                        }
                        // Before the next program, or that one would be blamed for this one.
                        let next = service.run(&Job::script(NEXT));
                        if !matches!(&next.outcome, Outcome::Ok(value) if show(value) == NEXT_RESULT)
                        {
                            panic!(
                                "after {what}: {ended:?}, {next:?}, {:?}",
                                service.last_words()
                            );
                        }
                        break;
                    }
                }
            }
        }
        service.close().assert_quiet();
    }
}

/// `claiming(n)`: a module that has a type for each of `n` functions and no code. V8 looks at it and refuses it. `having(n)`: one that
/// has the code too, and exports the first as `f`.
const CLAIMING: &str = "
    const functions = (n) => section(3, leb(n), new Uint8Array(n));
    const claiming = (n) => wasm(T0, functions(n));
    const claim = (n) => attempt(() => new WebAssembly.Module(claiming(n)));
    const having = (n) => wasm(T0, functions(n), E0, section(10, leb(n), times(n, [2, 0, 0x0b])));
    ";

const TOO_MANY_FUNCTIONS: &str = "RangeError: too many WebAssembly functions: all modules of a program together can have 1310720";

/// Also those that fail, and those that are only checked. A module that is refused does not count, so a smaller one still fits.
#[test]
fn all_modules_of_a_program_have_only_so_many_functions() {
    run(&format!(
        "{CLAIMING}
         const large = claim(1e6).startsWith('CompileError');
         [large, claim(310721), WebAssembly.validate(claiming(310719)), claim(2),
           new WebAssembly.Instance(new WebAssembly.Module(empty)).exports.f(),
           claim(1), attempt(() => WebAssembly.validate(empty)) === claim(1)]"
    ))
    .assert_value(&format!(
        r#"[true,"{TOO_MANY_FUNCTIONS}",false,"{TOO_MANY_FUNCTIONS}",undefined,"{TOO_MANY_FUNCTIONS}",true]"#
    ));
}

/// V8 never sees one of these.
#[test]
fn the_functions_of_a_module_that_is_too_large_do_not_count() {
    run(&format!(
        "{CLAIMING}
         const large = wasm(T0, section(3, leb(1e6), new Uint8Array(3e6)));
         const all = [0, 1].map(() => attempt(() => new WebAssembly.Module(large)).slice(0, 47));
         [...all, claim(1e6).slice(0, 12)]"
    ))
    .assert_value(
        r#"["RangeError: the WebAssembly module is too large","RangeError: the WebAssembly module is too large","CompileError"]"#,
    );
}

/// About as many as the module with the most we know has. That one is refused for its size, 270 MiB, and not for its functions.
#[test]
fn a_module_with_about_as_many_functions_as_the_largest_we_know_works() {
    run(&format!(
        "{CLAIMING}
         const {{ f }} = new WebAssembly.Instance(new WebAssembly.Module(having(617490))).exports;
         f()"
    ))
    .assert_value("undefined");
}

/// V8 can open a part of its table for each import of an instance, and has asked the program for all of them by then. So what has begun has
/// to find room, however long the program takes over its imports.
#[test]
fn an_instance_that_has_begun_keeps_its_room_and_a_small_one_beside_it_still_begins() {
    let mut command = service::command();
    command.arg("--shared-process");
    let mut service = Service::with(command);
    assert!(matches!(service.next(), Message::Hello));
    let stays = script(&format!(
        "{IMPORTING} (host) => new WebAssembly.Instance(new WebAssembly.Module(importing(1500)), {{ '': {{ get ''() {{ host.wait(); for (;;); }} }} }})"
    ));
    let holds = service.start(&Job {
        tenant: 2,
        host: &["wait"],
        input: string(&stays),
        ..Job::new("export default (script, host) => void (0, eval)(script)(host)")
    });
    service.call_of(holds);
    let beside = service.start(&Job {
        tenant: 1,
        ..job(&format!(
            "{CLAIMING}{IMPORTING}
             const make = (bytes, from) => new WebAssembly.Instance(new WebAssembly.Module(bytes), from);
             [attempt(() => void make(importing(834), from)), make(importing(40), from) instanceof WebAssembly.Instance,
               make(having(16384)).exports.f()]"
        ))
    });
    service
        .end_of(beside)
        .assert_value(&format!(r#"["{NO_ROOM}",true,undefined]"#));
    assert_eq!(service.worn_out(), 2);
    service.cancel(holds);
    service.end_of(holds);
    service.close().assert_quiet();
}

/// It has got nothing, and the other one keeps the room.
#[test]
fn who_asks_for_much_beside_one_that_stays_is_not_named() {
    let mut command = service::command();
    command.arg("--shared-process");
    let mut service = Service::with(command);
    assert!(matches!(service.next(), Message::Hello));
    let stays = script(&format!(
        "{IMPORTING} (host) => new WebAssembly.Instance(new WebAssembly.Module(importing(300)), {{ '': {{ get ''() {{ host.wait(); for (;;); }} }} }})"
    ));
    let holds = service.start(&Job {
        tenant: 2,
        host: &["wait"],
        input: string(&stays),
        ..Job::new("export default (script, host) => void (0, eval)(script)(host)")
    });
    service.call_of(holds);
    let beside = service.start(&Job {
        tenant: 1,
        ..job(&format!(
            "{IMPORTING} attempt(() => void new WebAssembly.Instance(new WebAssembly.Module(importing(1500)), from))"
        ))
    });
    service
        .end_of(beside)
        .assert_value(&format!(r#""{NO_ROOM}""#));
    assert_eq!(service.worn_out(), 2);
    service.cancel(holds);
    service.end_of(holds);
    service.close().assert_quiet();
}

const NO_ROOM: &str = "RangeError: no room for more WebAssembly functions in this process. \
     It takes no new programs now, so if this program is run again it gets another process";

const NO_ROOM_BESIDE_ITS_OWN: &str = "RangeError: no room for more WebAssembly functions beside the modules and \
     instances that this program is still making. Make this one when those are made";

/// All eight programs have made their module before any starts its instances, and all are halfway before any can finish.
/// Two such instances fit together. A third could spend its whole wait beside a succession of pairs.
#[test]
fn large_instances_at_the_same_time_all_begin() {
    let mut service = Service::new();
    let source = format!(
        "{TOOLS}{IMPORTING}
         export default async (_, host) => {{
           const module = new WebAssembly.Module(importing(834));
           await host.wait();
           let made = 0;
           for (let half = 0; half < 2; half++) {{
             for (let i = 0; i < 10; i++) {{
               if (new WebAssembly.Instance(module, from) instanceof WebAssembly.Instance) made++;
             }}
             await host.wait(made);
           }}
           return made;
         }}"
    );
    let job = Job {
        host: &["wait"],
        ..Job::new(&source)
    };
    let runs = [(); 8].map(|()| service.start(&job));
    let mut calls = runs.map(|run| service.call_of(run));
    for made in [10.0, 20.0] {
        for pair in calls.chunks_mut(2) {
            service.at_once(|service| {
                for call in pair.iter() {
                    service.answer(call, &Model::Undefined);
                }
            });
            for call in pair {
                *call = service.call_of(call.run);
                assert_eq!(call.value, Model::Number(made));
            }
        }
    }
    for call in calls {
        service.answer(&call, &Model::Undefined);
        service.end_of(call.run).assert_value("20");
    }
    service.run(&Job::script(NEXT)).assert_value(NEXT_RESULT);
    service.close().assert_quiet();
}

/// `wasm_size::imports` of the core reads how many there are from the front of the section. If V8 takes this after an update, one entry can
/// stand for many: count what is in the groups.
#[test]
fn v8_takes_no_groups_of_imports() {
    for group in [
        "[1, 0, 0, 0x7f, 2, 1, 97, 0, 0, 1, 98, 0, 0]",
        "[1, 0, 0, 0x7e, 0, 0, 2, 1, 97, 1, 98]",
    ] {
        let said = format!(
            "const said = attempt(() => new WebAssembly.Module(wasm(T0, section(2, {group}))));
             [said.startsWith('CompileError'), said.includes('--wasm-compact-imports')]"
        );
        run(&said).assert_value("[true,true]");
    }
}

/// V8 cannot be stopped while it makes one of these. If an import of each came from a function that makes the next one, they would all have
/// begun before the first has taken its room.
#[test]
fn instances_that_make_each_other_begin_only_as_long_as_there_is_room_for_all() {
    let made = |imports: u32| {
        let mut service = Service::new();
        let run = service.start(&job(&format!(
            "{IMPORTING}
             const module = new WebAssembly.Module(importing({imports}));
             let depth = 0;
             const make = () => {{
               let isFirst = true;
               depth++;
               return new WebAssembly.Instance(module, {{ '': {{ get ''() {{
                 if (isFirst) {{ isFirst = false; if (depth < 60) make(); }}
                 return () => {{}};
               }} }} }});
             }};
             [attempt(() => void make()), depth]"
        )));
        (service, run)
    };
    for (imports, depth) in [(1500, 2), (64, 31)] {
        let (mut service, run) = made(imports);
        service
            .end_of(run)
            .assert_value(&format!(r#"["{NO_ROOM_BESIDE_ITS_OWN}",{depth}]"#));
        // Nothing is wrong with the process, so it stays.
        service.close().assert_quiet();
    }
    let (mut service, run) = made(30);
    service.end_of(run).assert_value("[undefined,60]");
    service.close().assert_quiet();
}

/// One function `f` that calls the first import, `a.b`, and runs at once if `starts`.
const CALLS_AN_IMPORT: &str = "
    const callsAnImport = (starts) => wasm(T0, section(2, [1, 1, 97, 1, 98, 0, 0]), F0, section(7, [1, 1, 102, 0, 1]),
      ...starts ? [section(8, [1])] : [], section(10, [1, 4, 0, 0x10, 0, 0x0b]));
    ";

/// Each of these is honest: V8 asks for an import or an option, or calls one, and the program makes something for that.
#[test]
fn a_program_can_make_one_while_it_is_asked_for_another() {
    run(&format!(
        "{CALLS_AN_IMPORT}
         const {{ Module, Instance }} = WebAssembly, seen = [];
         const inner = () => new Instance(new Module(empty)).exports.f;
         const options = (what) => ({{ get builtins() {{ seen.push(what); inner(); return ['js-string'] }} }});
         const imports = (what) => ({{ get a() {{ inner(); return {{ get b() {{ return () => {{ inner()(); seen.push(what) }} }} }} }} }});
         new Instance(new Module(callsAnImport(false), options('option')), imports('import')).exports.f();
         new Instance(new Module(callsAnImport(true)), imports('start'));
         class Mine extends Instance {{}}
         const mine = new Mine(new Module(callsAnImport(false)), imports('mine'));
         mine.exports.f();
         [seen, mine instanceof Mine, mine instanceof Instance, Reflect.construct(Module, [empty], Array) instanceof Array]"
    ))
    .assert_value(r#"[["option","import","start","mine"],true,true,true]"#);
}

#[test]
fn imports_and_options_are_read_as_v8_reads_them() {
    run("const { Module, Instance } = WebAssembly;
         // Two functions from `a.b`, one from `a.c`, a global from `__proto__.0`.
         const bytes = wasm(T0, section(2, [4, 1, 97, 1, 98, 0, 0, 1, 97, 1, 98, 0, 0, 1, 97, 1, 99, 0, 0,
           9, ...Array.from('__proto__', (c) => c.charCodeAt(0)), 1, 48, 3, 0x7f, 0]));
         const module = new Module(bytes), seen = [];
         const watched = (name, it) => new Proxy(it, { get(target, key) { seen.push(name + String(key)); return target[key] } });
         const f = () => {};
         new Instance(module, watched('', { a: watched('a.', { b: f, c: f }), ['__proto__']: [5] }));
         const fails = (imports, of = module) => attempt(() => { new Instance(of, imports); return 'fine' });
         const never = { get a() { seen.push('never') } };
         const all = [
           fails(), fails(null), fails(1), fails({}), fails({ a: 1 }), fails({ a: { b: 1 } }), fails({ a: { b: f, c: f } }),
           fails({ get a() { throw 'mine' } }), fails({ a: { get b() { throw 'mine' } } }), fails(never, {}), fails(never, empty),
           attempt(() => new Instance()), attempt(() => Instance(module, never)), attempt(() => Module(empty)),
           attempt(() => new Module()), attempt(() => new Module(5, { get builtins() { seen.push('never') } })),
           attempt(() => new Module(new Uint8Array(0), { get builtins() { seen.push('never') } })),
           attempt(() => new Module(new ArrayBuffer(0), { get builtins() { seen.push('never') } })),
           attempt(() => new Module(empty, { get builtins() { throw 'mine' } })),
           fails(undefined, new Module(empty)),
           Module.length, Instance.length, Module.name, Instance.name,
           module.constructor === Module, new Instance(new Module(empty)).constructor === Instance,
         ];
         // A function that V8 brings along, and a text: nobody is asked for those.
         const T1 = section(1, [1, 0x60, 1, 0x6f, 1, 0x7f]);
         const text = (it) => [it.length, ...Array.from(it, (c) => c.charCodeAt(0))];
         const brought = new Module(wasm(T1, section(2, [2, ...text('wasm:js-string'), ...text('length'), 0, 0,
           ...text('#'), ...text('hello'), 3, 0x64, 0x6f, 0]), section(7, [1, 1, 102, 0, 0])),
           { builtins: { length: 1.9, 0: 'js-string', get 1() { seen.push('never') } }, importedStringConstants: '#' });
         all.push(new Instance(brought).exports.f('four'), new Instance(brought, new Proxy({}, { get() { seen.push('never') } })).exports.f('123'));
         [seen, all]")
    .assert_value(
        r##"[["a","a.b","a","a.b","a","a.c","__proto__"],["TypeError: WebAssembly.Instance(): Imports argument must be present and must be an object","TypeError: WebAssembly.Instance(): Argument 1 must be an object","TypeError: WebAssembly.Instance(): Argument 1 must be an object","TypeError: WebAssembly.Instance(): Import #0 \"a\": module is not an object or function","TypeError: WebAssembly.Instance(): Import #0 \"a\": module is not an object or function","LinkError: WebAssembly.Instance(): Import #0 \"a\" \"b\": function import requires a callable","LinkError: WebAssembly.Instance(): Import #3 \"__proto__\" \"0\": global import must be a number, valid Wasm reference, or WebAssembly.Global object","mine","mine","TypeError: WebAssembly.Instance(): Argument 0 must be a WebAssembly.Module","TypeError: WebAssembly.Instance(): Argument 0 must be a WebAssembly.Module","TypeError: WebAssembly.Instance(): Argument 0 must be a WebAssembly.Module","TypeError: WebAssembly.Instance(): WebAssembly.Instance must be invoked with 'new'","TypeError: WebAssembly.Module(): WebAssembly.Module must be invoked with 'new'","TypeError: WebAssembly.Module(): Argument 0 must be a buffer source","TypeError: WebAssembly.Module(): Argument 0 must be a buffer source","CompileError: WebAssembly.Module(): BufferSource argument is empty","CompileError: WebAssembly.Module(): BufferSource argument is empty","mine","fine",1,1,"Module","Instance",true,true,4,3]]"##,
    );
}

/// `this` and the functions in the frames of ours would lead to what V8 had there before, and so would
/// the first argument of a trap.
#[test]
fn nothing_leads_to_what_isotape_replaced() {
    run(&format!("{CALLS_AN_IMPORT}{}", "const seen = [];
         Error.prepareStackTrace = (_, frames) => {
           for (const f of frames) seen.push(f.getThis(), f.getFunction());
           return '';
         };
         for (const trap of Object.getOwnPropertyNames(Reflect)) {
           Object.prototype[trap] = function (target) { seen.push(target); return Reflect[trap](...arguments) };
         }
         const { Tag } = WebAssembly;
         // Runs in the middle of V8's constructor.
         const parameters = { get parameters() { new Error().stack; return ['i32'] } };
         const tag = new Tag(parameters);
         class Mine extends Tag {}
         new Mine(parameters);
         attempt(() => Tag());
         attempt(() => WebAssembly.validate({ get buffer() { new Error().stack } }));
         attempt(() => WebAssembly.validate(empty, { get builtins() { new Error().stack } }));
         const { Module, Instance } = WebAssembly;
         const text = Object.defineProperty({}, 'builtins', { get() { new Error().stack; return [] } });
         const starts = new Module(callsAnImport(true), text);
         // Runs in the middle of V8's constructor, too.
         const imports = { get a() { new Error().stack; return { b() { new Error().stack } } } };
         const made = new Instance(starts, imports);
         class MyInstance extends Instance {}
         new MyInstance(starts, imports);
         class MyModule extends Module {}
         new MyModule(empty, text);
         attempt(() => Module()); attempt(() => Instance());
         Module.name; Instance.name; Module.poison = Instance.poison = 1; Object.keys(Module); Object.keys(Instance);
         Tag.name; Tag.poison = 1; Object.getPrototypeOf(Tag); Object.keys(Tag);
         const known = [globalThis, parameters, tag, Tag, Mine, undefined, Module, Instance, starts, made, MyInstance, MyModule];
         [seen.length > 6, seen.filter((x) => typeof x === 'function' && /native code/.test(Function.prototype.toString.call(x))
             && !known.includes(x)).length,
          tag.constructor === Tag, starts.constructor === Module, made.constructor === Instance]"))
    .assert_value("[true,0,true,true,true]");
}

/// While V8 reads types it holds a lock that every isolate needs, and it reads a million of them in
/// one go. So it never sees such a module.
#[test]
fn many_types_are_refused_before_v8_reads_them() {
    let mut service = Service::new();
    let beside = service.start(&waits(
        "",
        "new WebAssembly.Instance(new WebAssembly.Module(empty)).exports.f()",
    ));
    let call = service.call_of(beside);
    for make in [
        "new WebAssembly.Module(wasm(section(1, leb(1e6), times(1e6, [0x60, 0, 0]))))",
        // One group: V8 looks at it as a whole.
        "new WebAssembly.Module(wasm(section(1, [1, 0x4e], leb(5e5), times(5e5, [0x5f, 0]))))",
    ] {
        service
            .run(&job(&format!("attempt(() => {make})")))
            .assert_value("\"RangeError: too many WebAssembly types: V8 keeps them for the whole process, so a program can define about 26,000, or 1,008 tags\"");
    }
    let tags = "const [made, error] = count(() => new WebAssembly.Tag({ parameters: ['i32'] }));
         [made, error.startsWith('RangeError: too many WebAssembly types')]";
    service.run(&job(tags)).assert_value("[1008,true]");
    service.answer(&call, &Model::Undefined);
    service.end_of(beside).assert_value("undefined");
    service.close().assert_quiet();
}

/// 18,000 types that no other `seed` has: structs of 6 fields, whose kinds spell a number.
fn types(seed: u32) -> String {
    format!(
        "const kinds = [0x7f, 0x7e, 0x7d, 0x7c, 0x7b, 0x78, 0x77, 0x70, 0x6f, 0x6e], entries = [];
         for (let i = 0; i < 18000; i++) {{
           const entry = [0x5f, 6];
           for (let n = {seed} * 18000 + i, k = 0; k < 6; k++, n = Math.floor(n / 10)) entry.push(kinds[n % 10], 0);
           entries.push(entry);
         }}
         const module = () => wasm(section(1, leb(entries.length), entries.flat()));"
    )
}

/// Inside WebAssembly V8 looks for the stop only after many instructions, however long each of them takes. So
/// the limit holds, but the process has to go. If one of these stops in time after an update of V8, say so in
/// `docs/api.md`.
#[test]
fn a_loop_of_long_instructions_costs_the_process() {
    for (name, body) in [
        // 32 MiB each time.
        (
            "fill",
            "0x41, 0, 0x41, 1, 0x41, 0x80, 0x80, 0x80, 0x10, 0xfc, 0x0b, 0",
        ),
        // One page more. V8 collects garbage each time before it gives up.
        ("grow", "0x41, 1, 0x40, 0, 0x1a"),
    ] {
        let job = Job {
            // Not wall time: on a busy machine that could be over before the loop begins.
            cpu_ms: 1000,
            ..job(&format!(
                "const code = [0, 3, 0x40, {body}, 0x0c, 0, 0x0b, 0x0b];
                 new WebAssembly.Instance(new WebAssembly.Module(wasm(section(1, [1, 0x60, 0, 0]), section(3, [1, 0]),
                   section(5, [1, 0, 0x80, 4]), section(7, [1, 1, 102, 0, 0]),
                   section(10, [1], leb(code.length), code)))).exports.f()"
            ))
        };
        let ended = lost_job(&job, DID_NOT_STOP);
        assert_eq!(ended.outcome, Outcome::Limit("cpu"), "{name}");
    }
}

/// V8 has room for two million types and never forgets one. No program is blamed for what those before
/// it used up: the process takes nothing new, and what runs in it goes on. It does not say that it lost
/// a program.
#[test]
fn a_process_whose_types_are_used_up_is_replaced_and_nobody_is_lost() {
    let mut service = Service::new();
    // The same types wear nothing out, however often they come.
    let same = script(&format!("{} WebAssembly.validate(module())", types(0)));
    for _ in 0..20 {
        service.run(&Job::script(&same)).assert_value("true");
    }
    let beside = service.start(&waits(&types(1), "WebAssembly.validate(module())"));
    let call = service.call_of(beside);
    let mut worn_out = None;
    for seed in 2..20 {
        let source = format!("{} WebAssembly.validate(module())", types(seed));
        // Five are those of tenant 5, more than are left for tenant 9. The one that runs beside them is of tenant 1.
        let tenant = if seed < 7 { 5 } else { 9 };
        let run = service.start(&Job {
            tenant,
            ..job(&source)
        });
        let mut ended = None;
        while ended.is_none() {
            match service.next() {
                Message::WornOut(by) => {
                    assert_eq!(tenant, 9, "the last bit was to be another one's");
                    worn_out = Some(by);
                }
                Message::Ended(id, end) if id == run => ended = Some(end),
                other => panic!("{other:?}"),
            }
        }
        // Also for the program that was the last straw.
        ended.unwrap().assert_value("true");
        if worn_out.is_some() {
            break;
        }
    }
    assert_eq!(worn_out, Some(5));
    let next = service.run(&Job::script(NEXT));
    assert_eq!(next.outcome, Outcome::NotBegun);
    service.answer(&call, &Model::Undefined);
    service.end_of(beside).assert_value("true");
    service.close().assert_quiet();
}

// What V8 takes to compile, and the code it makes.

/// See `set_late_flag` in `engine.rs` of the core: V8 would check the functions of a
/// module on several threads at once, where nobody is charged. The last function takes it 600 MiB, since
/// it remembers each of 2.4 million blocks inside each other. The others keep this thread busy.
#[test]
fn checking_functions_counts_however_many_there_are() {
    for _ in 0..3 {
        let job = Job {
            heap_mib: 512,
            buffers_mib: 512,
            ..job("const nested = (n) => {
                     const body = cat([0], times(n, [2, 0x40]), times(n, [0x0b]), [0x0b]);
                     return cat(leb(body.length), body);
                   };
                   WebAssembly.validate(wasm(T0, section(3, leb(9), times(9, [0])),
                     section(10, [9], ...Array(8).fill(nested(1e5)), nested(2.4e6))))")
        };
        lost_job(&job, FULL_OR_LATE).assert_limit("memory");
    }
}

/// V8 cannot be refused memory for machine code, so the program is stopped. Each function here has 200 KB, and
/// about 5 MB of machine code. Without that, all of them would fit.
#[test]
fn machine_code_counts() {
    run("const calls = times(4e4, [0x20, 0, 0x11, 0, 0]);
         // Returns at once if it gets 0. V8 has compiled all of it by then.
         const body = cat([0], [0x20, 0, 0x45, 4, 0x40, 0x0f, 0x0b], calls, [0x0b]);
         const bytes = wasm(section(1, [2, 0x60, 0, 0, 0x60, 1, 0x7f, 0]), section(3, [1, 1]),
           section(4, [1, 0x70, 0, 1]), E0, section(10, [1], leb(body.length), body));
         const kept = [];
         for (let i = 0; i < 90; i++) {
           const { f } = new WebAssembly.Instance(new WebAssembly.Module(bytes)).exports;
           f(0);
           kept.push(f);
         }
         kept.length")
    .assert_limit("memory");
}

/// A program that needs memory makes V8 collect all it can. That must not take the code of a neighbour, who
/// would compile it again and pay for it again: here 5 MB each time.
#[test]
fn nobody_pays_twice_for_code_because_of_a_neighbour() {
    let mut service = Service::new();
    let holds = script(
        "const body = cat([0], [0x20, 0, 0x45, 4, 0x40, 0x0f, 0x0b], times(400, [0x20, 0, 0x11, 0, 0]), [0x0b]);
         const all = cat([0], ...Array.from({ length: 100 }, (_, i) => [0x41, 0, 0x10, ...leb(i + 1)]), [0x0b]);
         new WebAssembly.Instance(new WebAssembly.Module(wasm(section(1, [2, 0x60, 0, 0, 0x60, 1, 0x7f, 0]),
           section(3, [101, 0], times(100, [1])), section(4, [1, 0x70, 0, 1]), E0,
           section(10, [101], leb(all.length), all, ...Array(100).fill(cat(leb(body.length), body)))))).exports.f",
    );
    let beside = service.start(&Job {
        tenant: 1,
        host: &["wait"],
        host_calls: 100,
        input: string(&holds),
        ..Job::new(
            "export default async (script, host) => {
               const f = (0, eval)(script);
               for (let i = 0; i < 80; i++) { f(); await host.wait() }
               return 'done';
             }",
        )
    });
    for _ in 0..80 {
        let call = service.call_of(beside);
        service
            .run(&Job {
                tenant: 2,
                ..job("attempt(() => new ArrayBuffer(65 << 20)).split(':')[0]")
            })
            .assert_value("\"RangeError\"");
        service.answer(&call, &Model::Undefined);
    }
    service.end_of(beside).assert_value("\"done\"");
    service.close().assert_quiet();
}

/// From outside a struct looks like an object without properties. What is in it must not be lost in silence.
#[test]
fn an_object_of_web_assembly_is_no_value() {
    for (kind, make) in [
        ("0x5f, 1, 0x7f, 1", "0x41, 7, 0xfb, 0, 0"),
        ("0x5e, 0x7f, 1", "0x41, 7, 0x41, 1, 0xfb, 6, 0"),
    ] {
        let code = format!(
            "const code = [0, {make}, 0x0b];
             const module = new WebAssembly.Module(wasm(section(1, [2, {kind}, 0x60, 0, 1, 0x6e]),
               section(3, [1, 1]), E0, section(10, [1, code.length], code)));
             ({{ inside: [Object.create(null), new WebAssembly.Instance(module).exports.f()] }})"
        );
        let ended = run(&code);
        let Outcome::Error(failure) = &ended.outcome else {
            panic!("{ended:?}");
        };
        assert!(
            failure.message.contains("a WebAssembly object"),
            "{failure:?}"
        );
    }
    run("[Object.create(null), Object.freeze({ __proto__: null, a: 1 })]")
        .assert_value("[{},{\"a\":1}]");
}

/// The optimizing compiler runs on the program's thread too. For this function of 30 KB it wants to
/// remember each of 1000 variables at each of 4000 loops inside each other.
#[test]
fn optimizing_counts() {
    let job = job(
        "const loops = 4000, add = (i) => [0x20, ...leb(i), 0x20, 0, 0x6a, 0x21, ...leb(i)];
         const variables = Array.from({ length: 1000 }, (_, i) => add(i + 1)).flat();
         const body = cat([1], leb(1000), [0x7f], times(loops, [3, 0x40]), variables,
           times(loops, [0x20, 0, 0x0d, 0, 0x0b]), [0x20, 1, 0x0b]);
         const module = new WebAssembly.Module(wasm(section(1, [1, 0x60, 1, 0x7f, 1, 0x7f]), F0, E0,
           section(10, [1], leb(body.length), body)));
         const { f } = new WebAssembly.Instance(module).exports;
         for (let i = 0; i < 10000; i++) f(0);
         'not optimized'",
    );
    lost_job(&job, FULL_OR_LATE).assert_limit("memory");
}

/// Bounds are checked in the code itself, not with a signal: a signal for a full stack is ours.
#[test]
fn an_access_out_of_bounds_is_an_error_and_a_full_stack_still_ends_only_its_program() {
    let load = "const module = new WebAssembly.Module(wasm(section(1, [1, 0x60, 1, 0x7f, 1, 0x7f]), F0,
           section(5, [1, 0, 1]), E0, section(10, [1, 7, 0, 0x20, 0, 0x28, 2, 0, 0x0b])));
         globalThis.load = new WebAssembly.Instance(module).exports.f;
         globalThis.result = () => [load(0), attempt(() => load(65533)), attempt(() => load(-1)), load(65532)];";
    let expected = r#"[0,"RuntimeError: memory access out of bounds","RuntimeError: memory access out of bounds",0]"#;
    let recursion = "const module = new WebAssembly.Module(wasm(T0, F0, E0, section(10, [1, 4, 0, 0x10, 0, 0x0b])));
         attempt(new WebAssembly.Instance(module).exports.f)";
    let mut service = Service::new();
    let beside = service.start(&waits(load, "result()"));
    let call = service.call_of(beside);
    service
        .run(&job(&format!("{load} result()")))
        .assert_value(expected);
    service
        .run(&job(recursion))
        .assert_value("\"RangeError: Maximum call stack size exceeded\"");
    // See `a_full_stack_loses_the_program_and_not_its_neighbours` in `hostile.rs`.
    let renames: String = (0..26_000)
        .map(|i| format!("export {{ x{} as x{i} }} from 'names';", i + 1))
        .collect::<String>()
        + "export let x26000";
    let full = service.start(&Job {
        modules: &[("names", &renames)],
        ..Job::new("import { x0 } from 'names'")
    });
    service.end_of(full).assert_limit("memory");
    service.leaving();
    service.answer(&call, &Model::Undefined);
    service.end_of(beside).assert_value(expected);
    assert_lost(&service.close(), 0, STACK_FULL);
}

#[test]
fn nothing_of_all_this_reaches_the_next_program() {
    let mut service = Service::new();
    service
        .run(&job(
            "WebAssembly.compile = WebAssembly.Module.prototype.poison = Object.prototype.maxByteLength = 1; 1",
        ))
        .assert_value("1");
    service
        .run(&job(
            "[typeof WebAssembly.compile, new WebAssembly.Module(empty).poison, new ArrayBuffer(8).resizable]",
        ))
        .assert_value(r#"["function",undefined,false]"#);
    service.run(&Job::script(NEXT)).assert_value(NEXT_RESULT);
    service.close().assert_quiet();
}

/// Real modules stay well below what is meant for hostile ones. They are too large to keep here:
///
/// ```sh
/// ISOTAPE_MODULES="pdfium.wasm pglite.wasm" cargo test -p isotape-worker --test wasm -- --ignored
/// ```
#[test]
#[ignore = "needs files that are not in the repository"]
fn real_modules_are_not_stopped() {
    let paths =
        std::env::var("ISOTAPE_MODULES").expect("ISOTAPE_MODULES: files, with spaces between");
    for path in paths.split(' ') {
        let mut service = Service::new();
        let ended = service.run(&Job {
            heap_mib: 256,
            buffers_mib: 256,
            value_bytes: 1 << 28,
            input: Model::Bytes(std::fs::read(path).unwrap()),
            ..Job::new(
                "export default (bytes) => {
                   const module = new WebAssembly.Module(bytes);
                   const make = {
                     function: () => () => 0,
                     memory: () => new WebAssembly.Memory({ initial: 2048, maximum: 32768 }),
                     table: () => new WebAssembly.Table({ initial: 10000, element: 'anyfunc' }),
                     global: () => 0,
                     tag: () => new WebAssembly.Tag({ parameters: ['i32'] }),
                   };
                   const imports = {};
                   for (const { module: from, name, kind } of WebAssembly.Module.imports(module)) {
                     (imports[from] ??= {})[name] = make[kind]();
                   }
                   let made = 'instance';
                   // Not every module takes these imports.
                   try { new WebAssembly.Instance(module, imports) } catch (error) { made = String(error) }
                   return WebAssembly.Module.exports(module).length + ' exports, ' + made;
                 }",
            )
        });
        match &ended.outcome {
            Outcome::Ok(value) => {
                println!("{path}: {}, {} ms", service::show(value), ended.wall_ms)
            }
            other => panic!("{path}: {other:?}"),
        }
        service.close().assert_quiet();
    }
}
