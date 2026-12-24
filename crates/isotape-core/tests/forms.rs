//! Runs that start from what an earlier one compiled do the same as any other.

mod common;

use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};

use common::{Ended, model::Model, small, string};
use isotape_core::{KeptText, Limits, Lost, Outlet, Program, counts};
use isotape_protocol::Violation;

/// The counts are of the whole process, so these tests take turns.
static ALONE: Mutex<()> = Mutex::new(());

fn alone() -> MutexGuard<'static, ()> {
    ALONE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The ends of `runs` runs, how many forms were made after them, and how many used.
fn run(code: &str, runs: usize, with: impl Fn(Program) -> Program) -> (Vec<Ended>, u32, u32) {
    let code = KeptText::from(code);
    let before = counts();
    let once = |_| common::try_run(with(Program::new(code.clone()).limits(small()))).unwrap();
    let ends = (0..runs).map(once).collect();
    let after = counts();
    assert_eq!(after.forms_refused, before.forms_refused);
    let made = after.forms_made - before.forms_made;
    (ends, made, after.forms_used - before.forms_used)
}

#[test]
fn a_run_finds_nothing_that_an_earlier_one_changed() {
    let _alone = alone();
    // Everything here is made of constants that the form has.
    let code = r#"
        const seen = [];
        const literal = () => [1, 2, [3]], object = () => ({ a: 1, b: { c: 2 } }), pattern = () => /a/g;
        const template = (parts) => parts;
        class Counter { static made = 0; #n = 0; constructor() { Counter.made++; } next() { return ++this.#n; } }
        function named() { return named.calls = (named.calls ?? 0) + 1; }
        for (let i = 0; i < 2; i++) {
            const list = literal(), thing = object(), regular = pattern();
            seen.push(JSON.stringify([list, thing, regular.lastIndex, new Counter().next(), named()]));
            list[2].push(4); list.length = 1; thing.b.c = 5; regular.test("a");
            const parts = template`x${i}y`;
            seen.push(parts.join(), Object.isFrozen(parts), globalThis.left ?? "nothing");
        }
        globalThis.left = seen;
        literal.left = object.left = pattern.left = Counter.left = seen;
        Object.prototype.left = 1;
        seen.push(Counter.made, literal.toString(), named.name);
        export default seen;
    "#;
    let (ends, made, used) = run(code, 5, |program| program);
    assert_eq!((made, used), (1, 3));
    for end in &ends {
        assert!(matches!(end.outcome, common::Outcome::Ok(_)), "{end:?}");
        assert_eq!(end.outcome, ends[0].outcome);
    }
}

#[test]
fn an_error_has_the_same_place() {
    let _alone = alone();
    let code =
        "export default (fails) => {\n  if (fails) throw new RangeError('one');\n  return 1;\n}";
    let code = KeptText::from(code);
    let end = |fails: bool| {
        let program = Program::new(code.clone()).limits(small());
        let input = common::input(&Model::Bool(fails));
        common::try_run(program.input(input)).unwrap()
    };
    let without = end(true);
    without.assert_error("RangeError: one");
    end(false);
    end(false);
    let before = counts().forms_used;
    assert_eq!(end(true).outcome, without.outcome);
    assert_eq!(counts().forms_used, before + 1);
}

#[test]
fn only_a_program_that_came_to_a_result_leaves_a_form() {
    let _alone = alone();
    for code in ["throw 1", "export default 1 +", "for (;;);"] {
        let limits = Limits {
            cpu_time: std::time::Duration::from_millis(20),
            ..small()
        };
        let (_, made, used) = run(code, 4, |program| program.limits(limits.clone()));
        assert_eq!((made, used), (0, 0), "{code}");
    }
}

/// Says how many forms were made when the end of the run was said.
struct MadeAtTheEnd(mpsc::Sender<u32>);

impl Outlet for MadeAtTheEnd {
    fn call(&self, _: u32, _: &mut Vec<u8>) {
        unreachable!("the program has no host functions");
    }
    fn leaving(&self, _: Lost) {
        panic!("the program stops");
    }
    fn ended(&self, _: Vec<u8>) {
        self.0.send(counts().forms_made).expect("the test waits");
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("the program has no input: {violation}");
    }
}

#[test]
fn nobody_waits_for_a_form_who_waits_for_the_result() {
    let _alone = alone();
    let code = KeptText::from("export default 1");
    let before = counts().forms_made;
    for made in [0, 1] {
        let (sender, ended) = mpsc::channel();
        let program = Program::new(code.clone()).limits(small());
        drop(isotape_core::start(program, MadeAtTheEnd(sender)).unwrap());
        assert_eq!(ended.recv().unwrap(), before);
        // Nothing of the run is left.
        assert!(ended.recv().is_err());
        assert_eq!(counts().forms_made, before + made);
    }
}

/// It costs V8 most: 20 bytes and more for each byte of the text.
#[test]
fn a_text_of_tiny_functions_is_tried_once() {
    let _alone = alone();
    let code = format!(
        "const all = [{}]; for (const one of all) one(); export default all.length",
        "()=>{},".repeat(2000)
    );
    let (ends, made, used) = run(&code, 5, |program| program);
    ends.iter().for_each(|end| end.assert_value("2000"));
    assert_eq!((made, used), (1, 0));
}

/// Making a form is not bounded by the limits of the run, but by what the run took.
#[test]
fn a_long_run_leaves_no_form() {
    let _alone = alone();
    let code = "let n = 0; for (let i = 0; i < 1e9; i++) n = (n + i) | 0; export default typeof n";
    let limits = Limits {
        cpu_time: std::time::Duration::from_secs(60),
        wall_time: std::time::Duration::from_secs(120),
        ..small()
    };
    let (ends, made, _) = run(code, 2, |program| program.limits(limits.clone()));
    ends.iter().for_each(|end| end.assert_value("\"number\""));
    assert_eq!(made, 0);
}

#[test]
fn a_program_with_a_form_reaches_its_limits_as_before() {
    let _alone = alone();
    let code = KeptText::from(
        "export default (what) => { const kept = []; while (what === 'heap') kept.push([1, 2]); \
         while (what === 'time'); return 1; }",
    );
    let end = |what: &str| {
        let limits = Limits {
            cpu_time: std::time::Duration::from_millis(500),
            ..small()
        };
        let limits = match what {
            "heap" => small(),
            _ => limits,
        };
        let program = Program::new(code.clone()).limits(limits);
        common::try_run(program.input(common::input(&string(what)))).unwrap()
    };
    end("").assert_value("1");
    end("").assert_value("1");
    let before = counts().forms_used;
    end("heap").assert_limit("memory");
    end("time").assert_limit("cpu");
    end("").assert_value("1");
    assert_eq!(counts().forms_used, before + 3);
}

/// Or a run of anybody could wait for the heap until the form is made.
#[test]
#[cfg(feature = "ptrcomp")]
fn no_form_is_made_while_the_heap_is_more_than_half_taken() {
    let _alone = alone();
    let waits = "await new Promise((resolve) => setTimeout(resolve, 1e6)); export default 1";
    let limits = Limits {
        heap_bytes: 1800 << 20,
        wall_time: std::time::Duration::from_secs(120),
        ..Limits::default()
    };
    let isolates = counts().isolates;
    let neighbour = common::start(Program::new(waits).limits(limits)).unwrap();
    let code = KeptText::from("export default 7");
    let run = || {
        let before = counts().forms_made;
        let program = Program::new(code.clone()).limits(small());
        common::try_run(program).unwrap().assert_value("7");
        counts().forms_made - before
    };
    // Its isolate has to be there: its share is taken before.
    while counts().isolates == isolates {
        std::thread::yield_now();
    }
    assert_eq!([run(), run(), run()], [0, 0, 0]);
    neighbour.cancel();
    neighbour.end();
    neighbour.gone();
    assert_eq!([run(), run(), run()], [0, 1, 0]);
}
