//! WebAssembly catches an exception, runs code that catches one of its own, and throws the first again. V8 keeps one
//! message for all exceptions. So the first comes to us without a message, or with that of the other.

mod common;

use std::collections::HashMap;
use std::io::Write as _;
use std::sync::{Mutex, Once};
use std::thread::{self, ThreadId};

use common::{Ended, program, small, try_run};
use isotape_core::Setup;

/// `again(thrown, between, how)` throws `thrown`, catches it, calls `between` and throws `thrown` again.
const AGAIN: &str = "
    // One function without parameters and results, which may call two others: `m.t` and `m.c`.
    const wasm = (...code) => new WebAssembly.Module(Uint8Array.of(0, 97, 115, 109, 1, 0, 0, 0,
      1, 4, 1, 96, 0, 0,  2, 13, 2, 1, 109, 1, 116, 0, 0, 1, 109, 1, 99, 0, 0,  3, 2, 1, 0,  7, 5, 1, 1, 102, 0, 2,
      10, code.length + 4, 1, code.length + 2, 0, ...code, 11));
    const bind = (module, t, c = () => {}) => new WebAssembly.Instance(module, { m: { t, c } }).exports.f;
    // try (call $t) catch_all (call $c) (rethrow 0) end
    const rethrow = wasm(6, 64, 16, 0, 25, 16, 1, 9, 0, 11);
    // (block $caught (result exnref) (try_table (catch_all_ref $caught) (call $t)) (return)) (call $c) (throw_ref)
    const throwRef = wasm(2, 105, 31, 64, 1, 3, 0, 16, 0, 11, 15, 11, 16, 1, 10);
    // try (call $t) catch_all end
    const swallow = wasm(6, 64, 16, 0, 25, 11);
    const other = () => { throw 'other' };
    const inJavaScript = () => { try { other() } catch {} };
    const inWebAssembly = bind(swallow, other);
    const again = (thrown, between = inJavaScript, how = rethrow) => bind(how, () => { throw thrown }, between)();
";

fn run_with(modules: &[(&str, &str)], code: &str) -> Ended {
    // What the worker does. Without it a test would wait for ever for the end of a run whose thread is gone.
    static HOOK: Once = Once::new();
    /// What each test runs now.
    static CODE: Mutex<Option<HashMap<ThreadId, String>>> = Mutex::new(None);
    HOOK.call_once(|| {
        std::panic::set_hook(Box::new(|panic| {
            // Not `eprintln`: the test harness keeps that, and it goes with the process.
            let code = CODE.lock();
            _ = writeln!(std::io::stderr(), "{panic}\nOne of these: {code:#?}");
            std::process::abort();
        }));
    });
    let here = thread::current().id();
    let mut now = CODE.lock().unwrap();
    now.get_or_insert_default().insert(here, code.to_owned());
    drop(now);
    let mut program = program(&format!("{AGAIN} {code}"));
    for (name, code) in modules {
        program = program.module(*name, format!("{AGAIN} {code}").as_str());
    }
    try_run(program).unwrap()
}

/// Wherever the program can throw.
#[test]
fn what_is_thrown_again_ends_the_run_with_its_own_text() {
    let places = [
        "THROW; export default 1",
        "export default () => { THROW }",
        "export default async () => { THROW }",
        "setTimeout(() => { THROW }, 0); export default new Promise(() => {})",
        "isotape.onUnhandledRejection(() => { THROW }); Promise.reject('rejected'); export default 1",
        "queueMicrotask(() => { THROW }); export default 1",
        "const promise = Promise.resolve(1), boom = () => { THROW };
         promise.constructor = { [Symbol.species]: function (give) { give(boom, boom) } };
         promise.then(() => 1);
         export default 1",
        "isotape.onMissingImport(() => { THROW }); await import('missing'); export default 1",
    ];
    for place in places {
        for how in ["rethrow", "throwRef"] {
            for between in ["() => {}", "inJavaScript", "inWebAssembly"] {
                for (thrown, expected) in [
                    ("1", "1"),
                    ("undefined", "undefined"),
                    ("{}", "#<Object>"),
                    ("new RangeError('mine')", "RangeError: mine"),
                ] {
                    let throw = format!("again({thrown}, {between}, {how})");
                    let code = place.replace("THROW", &throw);
                    run_with(&[], &code).assert_error(expected);
                }
            }
        }
    }
}

#[test]
fn what_an_imported_module_throws_again_is_its_error() {
    let modules = [("bad", "again(1)")];
    run_with(&modules, "import 'bad'; export default 1").assert_error("1");
    run_with(&modules, "await import('bad'); export default 1").assert_error("1");
    run_with(
        &modules,
        "export default await import('bad').catch((error) => ['caught', error])",
    )
    .assert_value(r#"["caught",1]"#);
}

#[test]
fn a_program_can_catch_what_is_thrown_again() {
    run_with(
        &[],
        "const seen = [];
         for (const between of [inJavaScript, inWebAssembly]) {
           for (const how of [rethrow, throwRef]) try { again(1, between, how) } catch (error) { seen.push(error) }
         }
         export default seen",
    )
    .assert_value("[1,1,1,1]");
}

/// V8 knows where something was thrown that is no error, if it was thrown last.
#[test]
fn the_place_of_the_last_throw_stays() {
    // The second is as long as V8 can make them, two bytes for each letter.
    for (thrown, text) in [
        ("'text'", "text"),
        ("'\\u0100'.repeat(2 ** 29 - 24)", "\u{100}\u{100}"),
    ] {
        let ended = run_with(
            &[],
            &format!("\nexport default () => {{\n  throw {thrown} }}"),
        );
        let stack = &ended.assert_error(text).stack;
        assert!(stack.starts_with("at default (main.js:"), "{stack}");
    }
}

/// It would take 1 GiB on the heap.
#[test]
fn the_text_of_the_other_is_not_asked_for() {
    for how in ["rethrow", "throwRef"] {
        let code = format!(
            "const long = '\\u0100'.repeat(2 ** 29 - 33);
             export default () => again(1, bind(swallow, () => {{ throw long }}), {how})"
        );
        run_with(&[], &code).assert_error("1");
    }
}

/// The code of a setup finds no `WebAssembly`. With it, what is thrown again would have to be looked for there too.
#[test]
fn a_setup_has_no_web_assembly() {
    common::prepare(Setup::new("throw typeof WebAssembly").limits(small()))
        .assert_error("undefined");
}

/// With the message that V8 made for it, with none, and with that of another.
const THROWS: [&str; 3] = [
    "throw thrown",
    "again(thrown, inJavaScript)",
    "again(thrown, inWebAssembly)",
];

#[test]
fn a_program_is_asked_nothing_about_what_it_throws() {
    let asked = "
        const says = (name) => () => { console.log('asked', String(name)) };
        Error.prepareStackTrace = says('prepareStackTrace');
        const traps = new Proxy({}, { get: (_, name) => says(name)() });
        const getters = (object) => {
          for (const name of ['toString', 'valueOf', 'constructor', 'name', 'message', 'stack', 'cause', 'toJSON',
                              Symbol.toPrimitive, Symbol.toStringTag, Symbol.hasInstance])
            Object.defineProperty(object, name, { get: says(name) });
          return object;
        };
        class Mine {}
        getters(Mine.prototype);
        class Other {}
        Object.defineProperty(Other, 'name', { get: says('name of the class') });
        Object.defineProperty(Other, Symbol.hasInstance, { get: says('hasInstance of the class') });";
    for thrown in [
        "new Proxy({}, traps)",
        "new Proxy(() => {}, traps)",
        "new Proxy([], traps)",
        "new Proxy(new Error('inside'), traps)",
        "getters({})",
        "getters([])",
        "getters(() => {})",
        "new Mine()",
        "new Other()",
        "Object.create(new Proxy({}, traps))",
        "Object.create(new Mine())",
    ] {
        for throws in THROWS {
            let ended = run_with(
                &[],
                &format!("{asked} export default () => {{ const thrown = {thrown}; {throws} }}"),
            );
            ended.assert_error("");
            let said = String::from_utf8_lossy(&ended.stdout);
            assert_eq!(said, "", "{thrown}, {throws}");
        }
    }
}

/// Its message has a word before it, and for that V8 makes the whole in one piece. There is no room for that.
#[test]
fn a_long_text_that_is_thrown_is_never_made_whole() {
    for (thrown, begins) in [
        ("'ab'.repeat(6 << 20)", "abab"),
        // In one piece.
        (
            "(() => { const text = 'ab'.repeat(13 << 18); text.indexOf('c'); return text })()",
            "abab",
        ),
        // As long as V8 can make them. It has no room for its word there, and would say `<error>`.
        ("'a'.repeat(2 ** 29 - 24)", "aaaa"),
        // With its word it is just as long as that, and takes 1 GiB in one piece.
        ("'\\u0100'.repeat(2 ** 29 - 33)", "\u{100}\u{100}"),
        // An error has its text as a string of its own.
        (
            "new Error('\\u0100'.repeat(2 ** 28))",
            "Error: \u{100}\u{100}",
        ),
        // Deep on one side, and on the other.
        (
            "(() => { let text = 'begin'.repeat(4); for (let i = 0; i < 100_000; i++) text += 'x'; return text })()",
            "beginbegin",
        ),
        (
            "(() => { let text = 'end'.repeat(8); for (let i = 0; i < 100_000; i++) text = 'x' + text; return text })()",
            "xxxx",
        ),
        // No error, but V8 takes the whole of its message. Of most other objects it says little.
        (
            "Object.assign(Object.create(Error.prototype), { message: '\\u0100'.repeat(2 ** 29 - 50) })",
            "Error: \u{100}\u{100}",
        ),
        (
            "new Proxy(new Error('\\u0100'.repeat(2 ** 29 - 50)), {})",
            "Error: \u{100}\u{100}",
        ),
    ] {
        for throws in THROWS {
            let ended = run_with(
                &[],
                &format!("export default () => {{ const thrown = {thrown}; {throws} }}"),
            );
            let message = &ended.assert_error(begins).message;
            let units = message.encode_utf16().count();
            assert!(units <= 8192, "{units}");
        }
    }
}
