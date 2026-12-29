//! What ordinary programs give back.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::model::{Model, object};
use common::{Outcome, input, program, run, small, string, try_run};
use isotape_core::{Error, Input, Limits, Program};

#[test]
fn the_default_export_is_the_result_or_gives_it() {
    for (code, value) in [
        ("export default 6 * 7", "42"),
        ("export default undefined", "undefined"),
        ("export default () => 'text'", "\"text\""),
        ("export default async () => { await 0; return 7 }", "7"),
        ("export default Promise.resolve(7)", "7"),
        (
            "const x = await Promise.resolve(2); export default x + 1",
            "3",
        ),
        ("export { a as default }; const a = 5", "5"),
        (
            "export default function () { return this === undefined }",
            "true",
        ),
        ("let a = 1; export { a as default }; await 0; a = 2", "2"),
    ] {
        run(code).assert_value(value);
    }
}

#[test]
fn a_program_without_a_default_export_says_so() {
    run("export const a = 1").assert_error("SyntaxError: The program has no default export.");
}

/// V8 gives a resizable buffer whole pages, and we do not hear of it when it takes them back.
#[test]
fn a_resizable_buffer_counts_in_pages_and_for_the_most_it_held() {
    // More than a page on any machine we run on.
    const LIMIT: usize = 64 * 1024;
    let tries = |code: &str| {
        let code = format!(
            "const fits = (len) => {{ try {{ new ArrayBuffer(len); return true }} catch {{ return false }} }};
             const max = {{ maxByteLength: {LIMIT} }};
             export default (() => {{ {code} }})()"
        );
        let limits = Limits {
            array_buffer_bytes: LIMIT,
            ..small()
        };
        try_run(program(&code).limits(limits)).unwrap()
    };
    tries(&format!(
        "const small = new ArrayBuffer(1, max); return [fits({LIMIT} - 1), fits(1000), small.byteLength]"
    ))
    .assert_value("[false,true,1]");
    tries(&format!(
        "const large = new ArrayBuffer({LIMIT}, max); large.resize(0); return [fits(1), large.byteLength]"
    ))
    .assert_value("[false,0]");
}

#[test]
fn values_come_back_as_they_are() {
    run("export default { a: [1, 'é', null, undefined, -0, 2n, 1.5], ['__proto__']: true,
         d: new Date(5), b: new Uint8Array([1, 2]), 7: 'x' }")
    .assert_value(
        r#"{"7":"x","a":[1,"é",null,undefined,-0,2n,1.5],"__proto__":true,"d":Date(5),"b":bytes[1, 2]}"#,
    );
    // Half of a surrogate pair survives.
    let half = run(r"export default '\ud800'").outcome;
    assert_eq!(half, Outcome::Ok(Model::String(vec![0xd800])));
}

#[test]
fn the_input_is_the_first_argument() {
    let value = object(vec![
        ("wide", string("Ж€")),
        (
            "list",
            Model::Array(vec![Model::Number(1.0), Model::Undefined]),
        ),
        ("bytes", Model::Bytes(vec![1, 2, 255])),
        ("__proto__", Model::BigInt(true, vec![7])),
    ]);
    let runs = program("export default (input) => input").input(input(&value));
    assert_eq!(try_run(runs).unwrap().outcome, Outcome::Ok(value));
    // Real objects of the program's own world.
    let kinds = "export default (i) => [i.list instanceof Array, i.bytes instanceof Uint8Array,
        i.constructor === Object, i.bytes.buffer.byteLength]";
    let value = object(vec![
        ("list", Model::Array(vec![])),
        ("bytes", Model::Bytes(vec![1, 2, 255])),
    ]);
    let runs = program(kinds).input(input(&value));
    try_run(runs).unwrap().assert_value("[true,true,true,3]");
}

#[test]
fn an_input_without_room_is_not_the_programs_fault() {
    let limits = Limits {
        heap_bytes: Limits::MIN_HEAP_BYTES,
        array_buffer_bytes: 1000,
        ..small()
    };
    let small = Model::Array((0..300_000).map(|i| Model::Date(i.into())).collect());
    // V8 itself would let a single string through.
    let large = Model::String(vec![b'a'.into(); limits.heap_bytes + 1]);
    for value in [Model::Bytes(vec![0; 1001]), small, large] {
        let runs = program("export default 1")
            .input(input(&value))
            .limits(limits.clone());
        let ended = try_run(runs).unwrap();
        assert_eq!(ended.outcome, Outcome::InputTooLarge);
        assert!(!ended.clears_up);
    }
    // What was there before it was too much takes its time to go, as with a program.
    let texts = vec![Model::String(vec![b'a'.into(); 1 << 20]); 60];
    let runs = program("export default 1")
        .input(input(&Model::Array(texts)))
        .limits(Limits {
            heap_bytes: 40 << 20,
            ..limits
        });
    let ended = try_run(runs).unwrap();
    assert_eq!(ended.outcome, Outcome::InputTooLarge);
    assert!(ended.clears_up);
}

/// A client may send any text in the wide form. V8 keeps it in half of that if it can.
#[test]
fn a_wide_text_counts_with_what_v8_makes_of_it() {
    const UNITS: usize = 18 << 20;
    let length = UNITS * 2 + 1;
    for (last, expected) in [(0, Some("18874368")), (1, None)] {
        // The tag of a string, its length in groups of 7 bits, and a zero for an even start.
        let mut text = vec![7];
        text.extend((0..4).map(|group| (length >> (7 * group)) as u8 | 0x80));
        *text.last_mut().unwrap() &= 0x7f;
        text.push(0);
        text.extend([b'a', 0].repeat(UNITS));
        *text.last_mut().unwrap() = last;
        let runs = program("export default (text) => text.length")
            .input(Input::in_message(&Arc::new(text), 0))
            .limits(Limits {
                heap_bytes: 32 << 20,
                ..small()
            });
        let ended = try_run(runs).unwrap();
        match expected {
            Some(expected) => ended.assert_value(expected),
            None => assert_eq!(ended.outcome, Outcome::InputTooLarge),
        }
    }
}

/// The heap has room for these lists, but not we for what we need to fill them. The longest one took the
/// process with it. The first is too much only when V8 makes the array of it.
#[test]
fn a_list_too_long_is_not_the_programs_fault() {
    const NULL: &[u8] = &[1];
    const ONE: &[u8] = &[4, 2];
    let lists = [
        (32u32 << 20, NULL),
        (100_000_000, NULL),
        (25_000_000, ONE),
        (32 << 20, ONE),
    ];
    for (length, element) in lists {
        // The tag of a list, its length in groups of 7 bits, and the elements.
        let mut list = vec![10];
        list.extend((0..4).map(|group| (length >> (7 * group)) as u8 | 0x80));
        // The last group has no mark that more follow.
        *list.last_mut().unwrap() &= 0x7f;
        list.extend(element.repeat(length as usize));
        let runs = program("export default (list) => list.length")
            .input(Input::in_message(&Arc::new(list), 0))
            .limits(Limits {
                heap_bytes: 1 << 30,
                ..small()
            });
        let outcome = try_run(runs).unwrap().outcome;
        assert_eq!(outcome, Outcome::InputTooLarge, "{length} of {element:?}");
    }
}

#[test]
fn modules_are_found_by_their_exact_name() {
    let with = |code: &str| {
        program(code)
            .module(
                "math",
                "import { one } from './Ж'; export const two = one + one",
            )
            .module(
                "./Ж",
                "globalThis.count = (globalThis.count ?? 0) + 1; export const one = 1",
            )
            .module("bad", "import 'nothing'")
            .module("broken", "export default ][")
            .module("throws", "throw new RangeError('at the top')")
    };
    let run = |code| try_run(with(code)).unwrap();
    run("import { two } from 'math'; export default two").assert_value("2");
    run("export default (await import('math')).two").assert_value("2");
    run(
        "import 'math'; import './Ж'; const again = await import('./Ж');
         export default [count, again.one]",
    )
    .assert_value("[1,1]");
    let error = run("\nimport 'Math'");
    let error = error.assert_error("Error: Cannot find the module \"Math\".");
    assert_eq!(error.stack, "at main.js:2:8");
    let error = run("import 'bad'");
    let error = error.assert_error("Error: Cannot find the module \"nothing\".");
    assert_eq!(error.stack, "at bad:1:8");
    let error = run("import 'broken'");
    let error = error.assert_error("SyntaxError: Unexpected token ']'");
    assert_eq!(error.stack, "at <anonymous> (broken:1:16)");
    run("import 'throws'; export default 1").assert_error("RangeError: at the top");
    // `import()` rejects, and the program goes on.
    run("const out = [];
         for (const name of ['nothing', 'bad', 'broken', 'throws', 'math'])
           await import(name).then(() => out.push('ok'), (e) => out.push(e.name));
         export default out")
    .assert_value(r#"["Error","Error","SyntaxError","RangeError","ok"]"#);
    let error = run("const it = import('broken'); export default await it");
    let error = error.assert_error("SyntaxError: Unexpected token ']'");
    assert_eq!(
        error.stack,
        "at <anonymous> (broken:1:16)\nat <anonymous> (main.js:1:12)"
    );
}

/// First the place in the module, then the call of `import()`.
#[test]
fn an_error_of_import_says_where_in_the_modules_it_is() {
    for (text, place) in [
        ("1;\nvar a 2", "at <anonymous> (NAME:2:7)"),
        ("import 'nothing'", "at NAME:1:8"),
        ("import x from 'b' with { type: 'json' }", "at NAME:1:15"),
        ("\nimport 'deeper'", "at <anonymous> (deeper:1:16)"),
    ] {
        for name in ["lib", "main.js"] {
            for (code, call) in [
                ("await import('NAME')", "at <anonymous> (main.js:1:1)"),
                (
                    "await eval(\"import('NAME')\")",
                    "at eval (<anonymous>:1:1)",
                ),
                (
                    "try { await import('NAME') } catch (e) { await 0; throw e }",
                    "at <anonymous> (main.js:1:7)",
                ),
            ] {
                let program = program(&code.replace("NAME", name))
                    .module(name, text)
                    .module("b", "")
                    .module("deeper", "export default ][");
                let ended = try_run(program).unwrap();
                let Outcome::Error(error) = &ended.outcome else {
                    panic!("{ended:?}");
                };
                let mut lines = error.stack.lines();
                assert_eq!(lines.next(), Some(&*place.replace("NAME", name)), "{code}");
                assert_eq!(lines.next(), Some(call), "{code}");
            }
        }
    }
    // The program sees nothing of it.
    let seen = "const e = await import('lib').catch((e) => e);
                export default [Reflect.ownKeys(e).join(), e.stack.includes('lib')]";
    try_run(program(seen).module("lib", "import 'nothing'"))
        .unwrap()
        .assert_value(r#"["stack,message",false]"#);
}

/// V8 cannot find the place of a call while the stack is full, and would say line 1, column 1.
#[test]
fn a_call_whose_place_v8_does_not_know_has_none() {
    let stack = |source: &str| {
        let ended = run(source);
        let Outcome::Error(error) = ended.outcome else {
            panic!("{source}: {ended:?}");
        };
        error.stack
    };
    for (source, name) in [
        ("// one\nfunction f() { return f() + 1 }\nexport default f()", "f"),
        ("// one\nclass A { constructor() { new A() } }\nnew A(); export default 1", "A"),
        (
            "// one\nconst twice = (call) => call(call) + 1;\nexport default twice((call) => call(call) + 1)",
            "<anonymous>",
        ),
        // An error the program made at that moment.
        (
            "// one\nlet first; function f() { try { return f() + 1 } catch { throw first ??= new Error('mine') } }
             export default f()",
            "f",
        ),
        (
            "eval(`// one\nlet first; function f() { try { return f() + 1 } catch { throw first ??= new Error('mine') } } f()`)",
            "f",
        ),
    ] {
        let stack = stack(source);
        let mut lines = stack.lines();
        let script = if source.starts_with("eval") { "<anonymous>" } else { "main.js" };
        assert!(lines.next().unwrap().starts_with(&format!("at <anonymous> ({script}:")), "{stack}");
        assert_eq!(lines.next(), Some(&*format!("at {name} ({script})")), "{stack}");
        assert!(!stack.contains(":1:1)"), "{stack}");
    }
    // The stack ends in a function of ours most of the time, and the line of that is left out.
    for (source, name) in [
        (
            "// one\nclass A { toJSON() { return JSON.stringify(this) } }\nexport default JSON.stringify(new A())",
            "toJSON",
        ),
        (
            "// one\nconst again = () => JSON.parse('1', again);\nexport default again()",
            "again",
        ),
    ] {
        let stack = stack(source);
        let call = format!("at {name} (main.js)");
        assert!(stack.lines().any(|line| line == call), "{stack}");
        assert!(!stack.contains("isotape/"), "{stack}");
    }
    // Printed while the stack is still full. The first of these calls have no room for `console.log` itself.
    for printed in ["error", "new Error('mine')"] {
        let ended = run(&format!(
            "// one\nlet count = 0;
             function f() {{ try {{ return f() + 1 }} catch (error) {{ if (count++ < 20) console.log({printed}); throw error }} }}
             try {{ f() }} catch {{}}
             export default 1"
        ));
        ended.assert_value("1");
        let said = String::from_utf8(ended.stdout).unwrap();
        assert!(said.contains("at f (main.js)"), "{said}");
        assert!(!said.contains(":1:1)"), "{said}");
    }
}

/// V8 ends the process if it is asked to run a module that is running.
#[test]
fn a_module_may_import_one_that_is_running() {
    let run = |code: &str, a: &str, b: &str| {
        try_run(program(code).module("a", a).module("b", b)).unwrap()
    };
    for (a, b) in [
        ("import('a'); export default 1", ""),
        ("import('b'); export default 1", "import 'a'"),
        ("import 'b'; export default 1", "import 'a'; import('a')"),
        ("await 0; import('a'); export default 1", ""),
    ] {
        run("import v from 'a'; export default v", a, b).assert_value("1");
        run("export default (await import('a')).default", a, b).assert_value("1");
    }
    run(
        "globalThis.load = () => import('a'); export default (await load()).default",
        "export const again = load(); export default 1",
        "",
    )
    .assert_value("1");
    run(
        "globalThis.seen = []; const b = import('b'); seen.push('after'); await b; export default seen",
        "",
        "seen.push('b')",
    )
    .assert_value(r#"["after","b"]"#);
}

/// Functions of ours stand in front of these. A program sees them in `error.stack`.
#[test]
fn an_error_from_webassembly_or_json_shows_no_line_of_ours() {
    for (call, text) in [
        ("new WebAssembly.Module(Uint8Array.of(1))", "CompileError: "),
        ("new WebAssembly.Module(1)", "TypeError: "),
        (
            "new WebAssembly.Module(empty, { get builtins() { throw new Error('no') } })",
            "Error: no",
        ),
        ("new WebAssembly.Instance(1)", "TypeError: "),
        (
            "new WebAssembly.Instance(new WebAssembly.Module(needs))",
            "TypeError: ",
        ),
        ("new WebAssembly.Tag(1)", "TypeError: "),
        ("JSON.parse('{')", "SyntaxError: "),
    ] {
        let begin = "const empty = Uint8Array.of(0, 97, 115, 109, 1, 0, 0, 0);
             const needs = Uint8Array.of(...empty, 1, 4, 1, 0x60, 0, 0, 2, 7, 1, 1, 97, 1, 98, 0, 0);";
        let ended = run(&format!(
            "{begin}\nfunction f() {{ {call} }}\nexport default f()"
        ));
        let stack = &ended.assert_error(text).stack;
        assert!(!stack.contains("isotape"), "{call}: {stack}");
        assert!(stack.contains("at f (main.js:3:"), "{call}: {stack}");
        run(&format!(
            "{begin}\nlet all; try {{ {call} }} catch (error) {{ all = error.stack }}
             export default /isotape\\/(WebAssembly|JSON):/.test(all)"
        ))
        .assert_value("true");
    }
}

/// They would mean something else than the import they look like.
#[test]
fn only_plain_imports_work() {
    let with = |code: &str| try_run(program(code).module("m", "export default 1")).unwrap();
    for code in [
        "import m from 'm' with { type: 'json' }; export default m",
        "import defer * as m from 'm'; export default m",
        "import source m from 'm'; export default m",
        "export default (await import('m', { with: { type: 'json' } })).default",
    ] {
        with(code).assert_error("SyntaxError: ");
    }
}

#[test]
fn errors_say_where_they_come_from() {
    let error = run("function f() {\n  throw new TypeError('no') }\nexport default f()");
    let error = error.assert_error("TypeError: no");
    assert_eq!(
        error.stack,
        "at f (main.js:2:9)\nat <anonymous> (main.js:3:16)"
    );
    let error = run("1;\nvar a 2");
    let error = error.assert_error("SyntaxError: Unexpected number");
    assert_eq!(error.stack, "at <anonymous> (main.js:2:7)");
    // The mistake is in a text that the program compiles: first its place there, then the calls.
    for (code, call) in [
        ("(0, eval)(text)", "at <anonymous> (main.js:2:10)"),
        ("new Function(text)", "at <anonymous> (main.js:2:1)"),
    ] {
        let error = run(&format!("const text = '1;\\nvar a 2';\n{code}"));
        let error = error.assert_error("SyntaxError: Unexpected number");
        // V8 puts the text into a function of its own, two lines further down.
        let line = if code.starts_with("new") { 4 } else { 2 };
        let expected = format!("at <anonymous> (<anonymous>:{line}:7)\n{call}");
        assert_eq!(error.stack, expected, "{code}");
    }
    let error = run("JSON.parse('[1,')")
        .assert_error("SyntaxError: ")
        .stack
        .clone();
    assert_eq!(
        error,
        "at <anonymous> (<anonymous>:1:4)\nat <anonymous> (main.js:1:6)"
    );
    // Nor does it name the function of ours that is around V8's own.
    for (code, expected) in [
        ("JSON.stringify(1n)", "TypeError: "),
        ("JSON.parse(Symbol())", "TypeError: "),
    ] {
        let error = run(code);
        let stack = &error.assert_error(expected).stack;
        assert_eq!(stack, "at <anonymous> (main.js:1:6)", "{code}");
    }
    // Thrown again, by a function that we call.
    for (code, place) in [
        (
            "(0, eval)('1;\\nvar a 2')",
            "at <anonymous> (<anonymous>:2:7)\n",
        ),
        (
            "new Function('1;\\nvar a 2')",
            "at <anonymous> (<anonymous>:4:7)\n",
        ),
        ("JSON.parse('[1,')", "at <anonymous> (<anonymous>:1:4)\n"),
        ("null.x", ""),
    ] {
        let error = run(&format!(
            "export default function price() {{\ntry {{ {code} }} catch (e) {{ throw e }} }}"
        ));
        let stack = &error.assert_error("").stack;
        let calls = stack
            .strip_prefix(place)
            .unwrap_or_else(|| panic!("{code}: {stack}"));
        assert!(calls.starts_with("at price (main.js:2:"), "{code}: {stack}");
    }
    let error = run("export default function price() { throw new RangeError('no') }");
    let error = error.assert_error("RangeError: no");
    assert_eq!(error.stack, "at price (main.js:1:41)");
    let error = run("export default () => {\n  throw new Error('fn') }");
    let error = error.assert_error("Error: fn");
    assert_eq!(error.stack, "at default (main.js:2:9)");
    let error = run("throw 'text'");
    assert_eq!(error.assert_error("text").name, "");
}

#[test]
fn an_error_keeps_its_parts_apart() {
    for (code, expected) in [
        ("'E_MINE'", string("E_MINE")),
        ("7", Model::Number(7.0)),
        ("{}", Model::Undefined),
        ("undefined", Model::Undefined),
    ] {
        let code = format!(
            "class MyError extends Error {{ name = 'MyError' }}
             throw Object.assign(new MyError('mine'), {{ code: {code} }})"
        );
        let ended = run(&code);
        let error = ended.assert_error("MyError: mine");
        assert_eq!(error.code, expected);
    }
}

#[test]
fn rejections_keep_the_original_error() {
    let error = run("async function f() { throw new RangeError('far') } export default f");
    let error = error.assert_error("RangeError: far");
    assert!(error.stack.starts_with("at f (main.js:1:28)"), "{error:?}");
    run("Promise.reject(new RangeError('lost')); export default 1")
        .assert_error("RangeError: lost");
    // From a timer, while the result is still pending.
    run("export default new Promise(() =>
           setTimeout(() => { Promise.reject(new Error('late')) }, 0))")
    .assert_error("Error: late");
    run("export default new Promise(() =>
           setTimeout(() => { throw new Error('timer') }, 0))")
    .assert_error("Error: timer");
}

#[test]
fn a_rejection_handled_in_the_same_turn_is_no_error() {
    run("const p = Promise.reject(1); p.catch(() => {}); export default 7").assert_value("7");
    run(
        "const p = Promise.reject(1); Promise.resolve().then(() => p.catch(() => {}));
         export default 7",
    )
    .assert_value("7");
}

#[test]
fn a_promise_nothing_can_settle_ends_the_run() {
    for code in [
        "export default new Promise(() => {})",
        "await new Promise(() => {})",
        "export default () => new Promise(() => {})",
    ] {
        run(code).assert_error("Error: The program waits for a promise that nothing can settle");
    }
}

#[test]
fn what_cannot_cross_is_refused_with_its_place() {
    for (value, message) in [
        (
            "{ orders: [1, { total: new Map() }] }",
            "`orders[1].total` is a Map.",
        ),
        ("[, 1]", "`[0]` "),
        ("() => () => 1", "The value is a function."),
        ("() => Symbol()", "The value is a symbol."),
        (
            "new (class Thing {})()",
            "The value is an instance of Thing.",
        ),
        (
            "new (class extends Array {})()",
            "The value is an instance of ",
        ),
        (
            "new Float64Array(1)",
            "The value is an instance of Float64Array.",
        ),
        ("[Promise.resolve()]", "`[0]` is a Promise."),
        ("new Proxy({}, {})", "The value is a Proxy."),
        ("{ get a() { return 1 } }", "`a` is a getter or setter."),
        ("{ set a(to) {} }", "`a` is a getter or setter."),
        (
            "Object.defineProperty([1, 2], 1, { set(to) {} })",
            "`[1]` is a getter or setter.",
        ),
        ("[1, , 3]", "`[1]` is a hole in an array."),
        (
            "(Array.prototype[1] = 2, [1, , 3])",
            "`[1]` is a hole in an array.",
        ),
        (
            "(Object.prototype[1] = 2, [1, , 3])",
            "`[1]` is a hole in an array.",
        ),
        ("Object.defineProperty({}, 'a', { value: 1 })", "`a` "),
        ("{ [Symbol.iterator]: 1 }", ""),
        ("new Error('e')", "The value is an instance of Error."),
        (
            "{ __proto__: { a: 1 } }",
            "The value is an instance of Object.",
        ),
    ] {
        run(&format!("export default {value}")).assert_error(&format!("TypeError: {message}"));
    }
    run("const a = []; a.push(a); export default a").assert_error("TypeError: ");
    run("Array.prototype[1] = 2; export default [[1, undefined, 3], { a: undefined }]")
        .assert_value(r#"[[1,undefined,3],{"a":undefined}]"#);
    // Long enough that not each element is asked for any more.
    run("Array.prototype[1] = 2; export default [Array.from({ length: 20 }, () => 0), [1, , 3]]")
        .assert_error("TypeError: `[1][1]` is a hole in an array.");
    // Of an element nobody asks this.
    run("export default Object.defineProperty([1, 2], 1, { enumerable: false })")
        .assert_value("[1,2]");
}

/// V8 has getters of its own, which are no JavaScript: that of `stack` and those of WebAssembly run also where no code of the
/// program may. A program can put them under any name. So it takes every function it can reach, also those behind getters and setters.
#[test]
fn no_function_a_program_can_reach_crosses_as_a_getter() {
    let code = r#"
        const found = new Map(), seen = new Set();
        const look = (it, path) => {
            if (Object(it) !== it || seen.has(it)) return;
            seen.add(it);
            if (typeof it === "function") found.set(it, path);
            look(Reflect.getPrototypeOf(it), `${path}.__proto__`);
            for (const key of Reflect.ownKeys(it)) {
                const { value, get, set } = Reflect.getOwnPropertyDescriptor(it, key);
                for (const more of [value, get, set]) look(more, `${path}.${String(key)}`);
            }
        };
        export default async (_, host) => {
            const captured = (it, stack) => {
                Error.captureStackTrace(it);
                if (stack !== undefined) it.stack = stack;
                delete it.stack;
                return it;
            };
            look(globalThis, "globalThis");
            look(new Error("e"), "error");
            look(host, "host");
            look([][Symbol.iterator](), "iterator");
            look((async function* () {})(), "generator");
            // Each passes for a plain object then, and V8 still knows what it is.
            const wasm = [
                new WebAssembly.Table({ initial: 3, element: "anyfunc" }),
                new WebAssembly.Global({ value: "i32" }, 42),
                new WebAssembly.Memory({ initial: 1 }),
            ].map((it) => Object.setPrototypeOf(it, Object.prototype));
            const crossed = [];
            const send = async (it, path) => {
                try {
                    await host.get(it);
                    crossed.push(path);
                } catch (error) {
                    if (!error.message.includes("is a getter or setter")) crossed.push(`${path}: ${error.message}`);
                }
            };
            // V8's getter looks at the object itself. Did it look at prototypes too, it would find this one everywhere.
            captured(Object.prototype);
            for (const [get, path] of found) {
                for (const it of wasm) {
                    await send(Object.defineProperty(it, "a", { get, enumerable: true, configurable: true }), `wasm ${path}`);
                }
                for (const stack of [undefined, 1]) {
                    const as = (it, key) => Object.defineProperty(captured(it, stack), key, { get, enumerable: true });
                    await send(as({ a: 1 }, "a"), path);
                    await send(as([1, 2], 1), `[${path}]`);
                    // An array without a stack comes first, and more elements than are looked at one by one.
                    await send([[1], as([1, 2], 0)], `[[${path}]]`);
                    await send({ a: Array.from({ length: 30 }, () => as({ b: 1 }, "b")) }, `30 of ${path}`);
                }
            }
            return [found.size > 500, crossed];
        };"#;
    let program = program(code).host_function("get").limits(Limits {
        wall_time: Duration::from_secs(60),
        cpu_time: Duration::from_secs(60),
        ..small()
    });
    let ended = common::answered(program, &Model::Null, false).0;
    ended.assert_value("[true,[]]");
}

/// The setter of a stack is V8's own too, and takes the stack away from its `this`. As a getter it shows whether it ran, and on
/// what.
#[test]
fn no_getter_runs_on_what_is_read() {
    let code = r#"
        const { set } = Object.getOwnPropertyDescriptor(new Error(), "stack");
        let calls = 0;
        const ours = () => ++calls;
        export default async (_, host) => {
            const seen = [];
            // Fewer elements than have the words tried, and more.
            for (const count of [2, 40]) {
                for (const make of [() => Array(count).fill(1), () => ({ 0: 1, 1: 1 })]) {
                    for (const get of [set, ours]) {
                        const it = make();
                        Error.captureStackTrace(it);
                        const { get: stackOf } = Object.getOwnPropertyDescriptor(it, "stack");
                        delete it.stack;
                        Object.defineProperty(it, 1, { get, enumerable: true });
                        const refused = await host.get(it).then(() => "crossed", (error) => error.message);
                        seen.push(refused.includes("is a getter or setter") && typeof stackOf.call(it) === "string");
                    }
                }
            }
            return [seen, calls];
        };"#;
    let ended = common::answered(program(code).host_function("get"), &Model::Null, false).0;
    ended.assert_value("[[true,true,true,true,true,true,true,true],0]");
}

/// It is a getter of V8's own.
#[test]
fn the_stack_that_a_program_asked_for_is_a_getter() {
    let captured = |then: &str| {
        run(&format!(
            "const it = {{ a: 1 }}; Error.captureStackTrace(it); {then}; export default it"
        ))
    };
    let visible = "Object.defineProperty(it, 'stack', { enumerable: true })";
    let refused = "TypeError: `stack` is a getter or setter.";
    captured(visible).assert_error(refused);
    captured("").assert_error(refused);
    captured(&format!("it.stack = 1; {visible}")).assert_error(refused);
    // Whoever wants the text of it, asks for that.
    captured("Object.defineProperty(it, 'stack', { value: 'here', enumerable: true })")
        .assert_value(r#"{"a":1,"stack":"here"}"#);
    // An array crosses with its elements only.
    run("const it = [1, , 2]; it[1] = 3; Error.captureStackTrace(it); export default [it, it]")
        .assert_value("[[1,3,2],[1,3,2]]");
    // V8 keeps this one as it does an array with a getter.
    run("const it = [1, 2]; Object.defineProperty(it, 1, { writable: false }); export default it")
        .assert_value("[1,2]");
    // To show the stack V8 would call this function of the program. It does not run, and only the getter is refused.
    let shown = "Error.prepareStackTrace = () => { throw new Error('it ran') };
        const it = [1, 2]; Error.captureStackTrace(it);
        const { get } = Object.getOwnPropertyDescriptor(it, 'stack');";
    run(&format!("{shown} export default it")).assert_value("[1,2]");
    run(&format!(
        "{shown} Object.defineProperty(it, 1, {{ get, enumerable: true }}); export default it"
    ))
    .assert_error("TypeError: `[1]` is a getter or setter.");
}

#[test]
fn timers_run_in_the_order_they_are_due() {
    run("const seen = [];
         export default new Promise((done) => {
           setTimeout(() => seen.push('first'), 0);
           setTimeout(() => { seen.push('second'); Promise.resolve().then(() => seen.push('job')) }, 0);
           clearTimeout(setTimeout(() => seen.push('cleared'), 0));
           let left = 3;
           const id = setInterval(() => {
             seen.push(left);
             if (--left === 0) { clearInterval(id); done(seen) }
           }, 0);
         })")
    .assert_value(r#"["first","second","job",3,2,1]"#);
}

#[test]
fn timers_nobody_waits_for_are_dropped() {
    run("setTimeout(() => { throw 1 }, 1e6); export default 'done'").assert_value(r#""done""#);
}

#[test]
fn clocks_and_random_numbers_are_real() {
    run(
        "const a = performance.now(), b = performance.now(), random = new Uint8Array(64);
         crypto.getRandomValues(random);
         export default [a >= 0, b >= a, performance.timeOrigin > 1.7e12, new Set(random).size > 8]",
    )
    .assert_value("[true,true,true,true]");
}

#[test]
fn random_numbers_differ_between_runs() {
    let random = || run("export default Math.random()").outcome;
    assert_ne!(random(), random());
}

#[test]
fn output_keeps_its_bytes_and_streams_apart() {
    let ended = run(
        "isotape.write('stdout', 'a\\u00e9'); isotape.write('stderr', 'e');
         isotape.write('stdout', new Uint8Array([0, 255, 1]).subarray(1)); export default 1",
    );
    assert_eq!(ended.stdout, b"a\xc3\xa9\xff\x01");
    assert_eq!(ended.stderr, b"e");
    assert!(!ended.truncated);
}

#[test]
fn what_is_kept_of_the_output_is_its_beginning() {
    // The é does not fit any more. What comes after it must not take its place.
    let code =
        "isotape.write('stdout', 'a\\u00e9'); isotape.write('stdout', 'b'); export default 1";
    let runs = program(code).limits(Limits {
        output_bytes: 2,
        ..small()
    });
    let ended = try_run(runs).unwrap();
    assert_eq!((ended.stdout, ended.truncated), (b"a".to_vec(), true));
}

/// It keeps about 97% of what the limit leaves for objects that stay, and goes on working. V8's
/// own rule on time spent collecting garbage, which `engine.rs` turns off, ends it in nearly
/// every run.
#[test]
fn a_program_that_just_fits_its_heap_is_not_ended() {
    // Without pointer compression each object takes twice the room.
    let groups = if cfg!(feature = "ptrcomp") {
        114600
    } else {
        57100
    };
    let source = format!("const groups = {groups};")
        + "const kept = [];
         for (let i = 0; i < groups; i++) {
           const part = [];
           for (let j = 0; j < 32; j++) part.push({ a: i, b: j, c: null });
           kept.push(part);
         }
         let sum = 0;
         for (let round = 0; round < 100; round++) {
           const passing = [];
           for (let i = 0; i < 20000; i++) passing.push({ value: i });
           for (const { value } of passing) sum += value;
         }
         export default sum";
    let long = Duration::from_secs(120);
    let program = Program::new(source).limits(Limits {
        // It cannot need that much, so a slow machine does not change the outcome.
        wall_time: long,
        cpu_time: long,
        ..Limits::default()
    });
    try_run(program).unwrap().assert_value("19999000000");
}

#[test]
fn a_program_without_any_time_is_stopped() {
    for (wall_time, cpu_time, limit) in [
        (Duration::ZERO, Duration::MAX, "wall"),
        (Duration::MAX, Duration::ZERO, "cpu"),
    ] {
        let runs = program("while (true) {}").limits(Limits {
            wall_time,
            cpu_time,
            ..small()
        });
        try_run(runs).unwrap().assert_limit(limit);
    }
}

#[test]
fn the_end_says_what_the_program_took() {
    let ended = run("export default 1");
    assert!(ended.wall_ms > 0.0 && ended.cpu_ms > 0.0, "{ended:?}");
}

#[test]
fn limits_no_program_can_run_with_are_refused() {
    let with = |limits| try_run(program("export default 1").limits(limits));
    for heap_bytes in [0, Limits::MIN_HEAP_BYTES - 1, Limits::MAX_HEAP_BYTES + 1] {
        let refused = with(Limits {
            heap_bytes,
            ..small()
        });
        assert!(matches!(refused, Err(Error::HeapLimit(asked)) if asked == heap_bytes));
    }
    let refused = with(Limits {
        host_calls: 0,
        ..small()
    });
    assert!(matches!(refused, Err(Error::NoHostCalls)));
    // The largest is tried in `heap_share.rs`: here other tests hold a part of the heap.
    let smallest = with(Limits {
        heap_bytes: Limits::MIN_HEAP_BYTES,
        ..small()
    });
    smallest.unwrap().assert_value("1");
}
