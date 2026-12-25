//! WebAssembly catches an exception, runs code that catches one of its own, and throws the first again. V8 keeps one
//! message for all exceptions. So the first comes to us without a message, or with that of the other.

mod common;

use std::sync::Once;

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
    HOOK.call_once(|| {
        let says = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            says(panic);
            std::process::abort();
        }));
    });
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
                    println!("{code}");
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
    let ended = run_with(&[], "\nexport default () => {\n  throw 'text' }");
    let stack = &ended.assert_error("text").stack;
    assert!(stack.starts_with("at default (main.js:"), "{stack}");
}

/// The code of a setup finds no `WebAssembly`. With it, what is thrown again would have to be looked for there too.
#[test]
fn a_setup_has_no_web_assembly() {
    common::prepare(Setup::new("throw typeof WebAssembly").limits(small()))
        .assert_error("undefined");
}
