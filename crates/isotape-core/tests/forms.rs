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
    fn worn_out(&self, _: u32) {
        panic!("the program leaves next to nothing");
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

/// A thread at work counts for its tenant, so whoever hears of the end has to know whether it goes on.
#[test]
fn a_run_after_which_forms_are_made_says_so_and_when_that_is_done() {
    #[derive(Debug, PartialEq)]
    enum Said {
        Ended { makes_forms: bool, made: u32 },
        Back { made: u32 },
    }
    struct Says(mpsc::Sender<Said>);
    impl Outlet for Says {
        fn call(&self, _: u32, _: &mut Vec<u8>) {
            unreachable!("the program has no host functions");
        }
        fn leaving(&self, _: Lost) {
            panic!("the program stops");
        }
        fn worn_out(&self, _: u32) {
            panic!("the program leaves next to nothing");
        }
        fn ended(&self, body: Vec<u8>) {
            // Before the three times.
            let makes_forms = body[body.len() - 25] == 8;
            let made = counts().forms_made;
            self.0.send(Said::Ended { makes_forms, made }).unwrap();
        }
        fn back(&self) {
            let made = counts().forms_made;
            self.0.send(Said::Back { made }).unwrap();
        }
        fn broken(&self, violation: Violation) -> ! {
            panic!("the program has no input: {violation}");
        }
    }
    let _alone = alone();
    let texts = [
        "import one from 'one'; export default one",
        "export default 1",
    ];
    let [code, module] = texts.map(KeptText::from);
    let run = || {
        let (says, said) = mpsc::channel();
        let program = Program::new(code.clone()).module("one", module.clone());
        drop(isotape_core::start(program.limits(small()), Says(says)).unwrap());
        said.iter().collect::<Vec<_>>()
    };
    let made = counts().forms_made;
    let end = |makes_forms, made| Said::Ended { makes_forms, made };
    assert_eq!(run(), [end(false, made)]);
    let back = Said::Back { made: made + 2 };
    assert_eq!(run(), [end(true, made), back]);
    assert_eq!(run(), [end(false, made + 2)]);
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

/// Object literals in each other, `depth` of them, and in the last one `functions`. V8 gives each function a name
/// made of all the literals around it.
fn names_of_many_parts(depth: usize, functions: usize) -> String {
    let (open, close) = ("a:{".repeat(depth), "}".repeat(depth));
    let functions = "b:()=>{},".repeat(functions);
    format!("const all = {{{open}{functions}{close}}}; export default 1")
}

/// V8's own names of these functions begin with `length` letters that they share, until the program takes
/// the names out of stack traces and uses them as keys: then V8 makes a copy of all letters for each.
fn long_names(length: usize, functions: usize) -> String {
    let name = "L".repeat(length);
    let functions: String = (0..functions)
        .map(|n| format!("a{n}:[function(){{return new Error().stack}}],"))
        .collect();
    format!(
        "const all = {{{name}:{{{functions}}}}}.{name}, keys = {{}};
         Error.prepareStackTrace = (_, calls) => calls[0].getFunctionName();
         for (const [one] of Object.values(all)) keys[one()] = 1;
         export default Object.keys(keys).length"
    )
}

/// V8 cannot be stopped while it makes a form, and no limit of the run holds it. What is on the heap does.
#[test]
fn a_program_with_much_on_its_heap_leaves_no_form() {
    let _alone = alone();
    let limits = Limits {
        heap_bytes: 256 << 20,
        ..Limits::default()
    };
    let made = |code: &str| {
        let (ends, made, _) = run(code, 3, |program| program.limits(limits.clone()));
        let is_ok = |end: &Ended| matches!(end.outcome, common::Outcome::Ok(_));
        assert!(ends.iter().all(is_ok), "{ends:?}");
        made
    };
    // It takes V8 many times as long as to run the program.
    assert_eq!(made(&names_of_many_parts(200, 3000)), 0);
    // A form of 40 MB. With names long enough V8 takes more from `malloc` for it than a process survives.
    assert_eq!(made(&long_names(1_000_000, 40)), 0);
    // The same with less is made.
    assert_eq!(made(&names_of_many_parts(20, 30)), 1);
    assert_eq!(made(&long_names(1000, 3)), 1);
}

/// What was there before the program was compiled counts too: its functions can get to it.
#[test]
fn a_program_with_a_large_input_leaves_no_form() {
    let _alone = alone();
    let limits = Limits {
        heap_bytes: 128 << 20,
        ..Limits::default()
    };
    for (length, expected) in [(1000, 1), (20 << 20, 0)] {
        let input = string(&"x".repeat(length));
        let code = "export default (input) => input.length";
        let with = |program: Program| program.limits(limits.clone()).input(common::input(&input));
        assert_eq!(run(code, 3, with).1, expected, "{length}");
    }
}

/// Or a short text could have a large form.
#[test]
fn what_a_program_compiles_itself_is_not_in_its_form() {
    let _alone = alone();
    let code = "const text = '[' + '()=>{},'.repeat(2000) + ']';
        const all = [...eval(text), ...new Function('return ' + text)()];
        for (const one of all) one();
        export default all.length";
    let (ends, made, used) = run(code, 4, |program| program);
    ends.iter().for_each(|end| end.assert_value("4000"));
    assert_eq!((made, used), (1, 2));
}

#[test]
fn a_text_with_two_names_came_once() {
    let _alone = alone();
    let module = KeptText::from("export default 1");
    let with = |program: Program| {
        program
            .module("a", module.clone())
            .module("b", module.clone())
    };
    let code = "import a from 'a'; import b from 'b'; export default a + b";
    assert_eq!(run(code, 1, with).1, 0);
    // The module came with another program, and now a second time. This program is new.
    assert_eq!(run(code, 1, with).1, 1);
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

/// Clones of a program share its text, whoever they are for.
#[test]
fn a_form_is_not_for_programs_of_another_tenant() {
    let _alone = alone();
    let program = Program::new("export default 1").limits(small());
    let used = |tenant| {
        let before = counts();
        common::try_run(program.clone().tenant(tenant)).unwrap();
        let after = counts();
        assert_eq!(after.forms_refused, before.forms_refused);
        after.forms_used - before.forms_used
    };
    assert_eq!([1, 1, 1, 2, 2, 2, 1].map(used), [0, 0, 1, 0, 0, 0, 1]);
}

/// Does `then` where the end of the run is said: before the forms are made.
struct Then<F>(mpsc::Sender<Vec<u8>>, Mutex<Option<F>>);

impl<F: FnOnce() + Send + 'static> Outlet for Then<F> {
    fn call(&self, _: u32, _: &mut Vec<u8>) {
        unreachable!("the program has no host functions");
    }
    fn leaving(&self, _: Lost) {
        panic!("the program stops");
    }
    fn worn_out(&self, _: u32) {
        panic!("the program leaves next to nothing");
    }
    fn ended(&self, body: Vec<u8>) {
        let then = self.1.lock().unwrap().take();
        then.expect("a run ends once")();
        self.0.send(body).expect("the test waits");
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("the program has no input: {violation}");
    }
}

/// All that one tenant can cost another by forms is one that is being made already. `docs/api.md` says so under
/// Placement.
#[test]
#[cfg(feature = "ptrcomp")]
fn no_form_is_made_while_a_neighbour_waits_for_the_heap() {
    let _alone = alone();
    let of = |tenant, heap_mib: usize, code: &KeptText| {
        let limits = Limits {
            heap_bytes: heap_mib << 20,
            ..Limits::default()
        };
        Program::new(code.clone()).tenant(tenant).limits(limits)
    };
    let texts = [
        "import one from 'one'; export default one",
        "export default 1",
    ];
    let [code, module] = texts.map(KeptText::from);
    // No more than half of the heap, so forms are made after the second run.
    let first = || of(1, 1700, &code).module("one", module.clone());
    common::try_run(first()).unwrap();
    let before = counts().forms_made;
    let (sender, end) = mpsc::channel();
    let (started, neighbour) = mpsc::channel();
    let other = of(2, 1900, &KeptText::from("export default 2"));
    let then = move || {
        assert_eq!(counts().forms_made, before);
        started.send(common::start(other).unwrap()).unwrap();
    };
    let outlet = Then(sender, Mutex::new(Some(then)));
    let run = isotape_core::start(first(), outlet).unwrap();
    // There is no room for it before the isolate of the other is gone.
    let neighbour = neighbour.recv().unwrap();
    neighbour.end().assert_value("2");
    assert_eq!(counts().forms_made, before);
    neighbour.gone();
    assert!(end.recv().is_ok());
    drop(run);
    // Nobody waits now, so the next run makes them. And the one after it none.
    for _ in 0..2 {
        common::try_run(first()).unwrap();
        assert_eq!(counts().forms_made, before + 2);
    }
}

/// Modules can share what makes their forms large, so the bound of the heap does not hold for all of them together.
#[test]
fn forms_that_are_large_together_are_made_in_several_runs() {
    let _alone = alone();
    // Each has the same 3 MB of names on the heap, and in its form.
    let text = long_names(100_000, 30);
    let modules: Vec<KeptText> = (0..12).map(|_| text.as_str().into()).collect();
    let code: String = (0..modules.len())
        .map(|n| format!("import 'm{n}';"))
        .collect();
    let code = KeptText::from(format!("{code} export default 1"));
    let limits = Limits {
        heap_bytes: 256 << 20,
        cpu_time: std::time::Duration::from_secs(20),
        wall_time: std::time::Duration::from_secs(60),
        ..Limits::default()
    };
    let made = || {
        let before = counts().forms_made;
        let mut program = Program::new(code.clone()).limits(limits.clone());
        for (n, module) in modules.iter().enumerate() {
            program = program.module(format!("m{n}"), module.clone());
        }
        common::try_run(program).unwrap().assert_value("1");
        counts().forms_made - before
    };
    assert_eq!(made(), 0);
    let second = made();
    assert!((5..=8).contains(&second), "{second}");
    let rest = (0..4).map(|_| made()).sum::<u32>();
    assert_eq!(second + rest, 13);
}
