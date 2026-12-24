//! Objects of a message whose names come often are made in one call into V8. The program must not be able to tell.

mod common;

use std::sync::{Mutex, MutexGuard, PoisonError};

use common::model::{Model, Random, decode, encode, units};
use common::{Outcome, answered, input, program, state, try_run};
use isotape_core::counts;

/// Names that V8, a prototype, or our own way to make objects could treat in a way of their own.
const NAMES: &[&str] = &[
    "a",
    "b",
    "ab",
    "id",
    "price",
    "__proto__",
    "constructor",
    "toString",
    "valueOf",
    "",
    " ",
    "0",
    "7",
    "01",
    "-1",
    "1e3",
    "4294967294",
    "4294967295",
    "é",
    "ÿ",
    "я",
    "\"",
    "\\",
    "\0",
    "a\0",
];

/// The counts are those of the process, so the tests in this file take turns.
fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `check` throws for an object that is not as `{}` with properties that were assigned to it.
const CHECK: &str = "
    const { getPrototypeOf, getOwnPropertyDescriptor, isExtensible, prototype } = Object;
    const { ownKeys } = Reflect;
    const { isArray } = Array;
    const check = (value) => {
        if (typeof value !== 'object' || value === null || ArrayBuffer.isView(value) || value instanceof Date) return;
        if (isArray(value)) {
            for (let i = 0; i < value.length; i++) check(value[i]);
            return;
        }
        if (getPrototypeOf(value) !== prototype || !isExtensible(value)) throw new Error('no plain object');
        const keys = ownKeys(value);
        for (let i = 0; i < keys.length; i++) {
            const property = getOwnPropertyDescriptor(value, keys[i]);
            if (!(property.writable && property.enumerable && property.configurable)) throw new Error(keys[i]);
            check(property.value);
        }
    };
";

/// A list of objects with few lists of names, each often, and any values. A name may come twice.
fn objects(random: &mut Random) -> Model {
    let names: Vec<Vec<Vec<u16>>> = (0..1 + random.below(3))
        .map(|_| {
            let count = random.pick(&[2, 3, 8, 9, 20]);
            let mut names: Vec<_> = (0..count)
                .map(|at| match random.below(8) {
                    0 => vec![0xd800 + random.below(0x800) as u16],
                    1 => vec![b'x' as u16; random.pick(&[8, 16, 17, 300, 1100])],
                    2..=4 => units(random.pick(NAMES)),
                    _ => units(&format!("name{at}")),
                })
                .collect();
            if random.below(3) > 0 {
                let mut seen = Vec::new();
                names.retain(|name| {
                    !seen.contains(name) && {
                        seen.push(name.clone());
                        true
                    }
                });
            }
            names
        })
        .collect();
    let list = (0..200)
        .map(|_| {
            let of_one = random.pick(&names);
            let mut inside = |name| {
                // Often the same kind, so that V8 settles on one, and then another.
                let value = match random.below(4) {
                    0 => random.model(1),
                    1 => Model::Object(
                        random
                            .pick(&names)
                            .into_iter()
                            .map(|name| (name, Model::Null))
                            .collect(),
                    ),
                    _ => Model::Number(random.pick(&[1.0, 1.0, 1.0, 0.5, -0.0])),
                };
                (name, value)
            };
            Model::Object(of_one.into_iter().map(&mut inside).collect())
        })
        .collect();
    Model::Array(list)
}

fn on_arrival(value: &Model) -> Model {
    decode(&encode(value, u32::MAX).unwrap()).unwrap()
}

#[test]
fn a_program_gets_the_same_objects_however_they_are_made() {
    let _alone = alone();
    // A prepared environment that has changed what all objects inherit from. It sees nothing.
    let names = NAMES
        .iter()
        .map(|name| format!("{name:?}").replace("\\0", "\\x00"));
    let listens = state(&format!(
        "globalThis.calls = 0;
         const seen = {{ get() {{ calls++ }}, set() {{ calls++ }}, configurable: true }};
         for (const name of [{}]) Object.defineProperty(Object.prototype, name, seen);",
        names.collect::<Vec<_>>().join(",")
    ));
    let code = format!(
        "{CHECK}
         export default (all) => {{
             if (globalThis.calls) throw new Error('code has run');
             check(all);
             return all;
         }}"
    );
    let before = counts().objects_at_once;
    let mut random = Random(120);
    for round in 0..100 {
        let value = objects(&mut random);
        let mut program = program(&code).input(input(&value));
        if round % 2 == 0 {
            program = program.snapshot(&listens);
        }
        match try_run(program).unwrap().outcome {
            Outcome::Ok(back) => assert_eq!(back, on_arrival(&value), "round {round}"),
            other => panic!("round {round}: {other:?}"),
        }
    }
    let made = counts().objects_at_once - before;
    assert!(made > 1000, "only {made} were made at once");
}

/// V8 keeps the form of the objects a template has made, and the program has them in its hands.
#[test]
fn what_a_program_does_to_the_objects_does_not_change_the_next() {
    let _alone = alone();
    let code = format!(
        "{CHECK}
         const ways = [
             (it, key) => {{ delete it[key] }},
             (it, key) => {{ Object.defineProperty(it, key, {{ get() {{ throw new Error('a getter ran') }} }}) }},
             (it, key) => {{ Object.defineProperty(it, key, {{ value: 1, writable: false, enumerable: false }}) }},
             (it) => {{ Object.freeze(it) }},
             (it) => {{ Object.setPrototypeOf(it, null) }},
             (it) => {{ for (const key of ownKeys(it)) it[key] = it; }},
             (it) => {{ for (const key of ownKeys(it)) it[key] = 0.5; }},
             (it) => {{ it.more = 1; }},
         ];
         export default async (full, {{ get }}) => {{
             // For each number of names more kinds than V8 keeps track of: it then goes another way.
             globalThis.kinds = [];
             for (const count of full ? [2, 3, 8, 9, 20] : []) {{
                 for (let kind = 0; kind < 1600; kind++) {{
                     const members = Array.from({{ length: count }}, (_, at) => ['kind' + kind + ' ' + at, 0]);
                     kinds.push(JSON.parse(JSON.stringify(Object.fromEntries(members))));
                 }}
             }}
             for (let round = 0; ; round++) {{
                 const all = await get();
                 check(all);
                 if (round === ways.length) return all;
                 for (const it of all) if (ownKeys(it).length) ways[round](it, ownKeys(it).at(-1));
             }}
         }}"
    );
    let mut random = Random(121);
    for round in 0..40 {
        let value = objects(&mut random);
        let full = input(&Model::Bool(round % 2 == 0));
        let program = program(&code).input(full).host_function("get");
        match answered(program, &value, false).0.outcome {
            Outcome::Ok(back) => assert_eq!(back, on_arrival(&value), "round {round}"),
            other => panic!("round {round}: {other:?}"),
        }
    }
}

#[test]
fn objects_made_at_once_fill_the_heap_like_others() {
    let _alone = alone();
    let record = |id| (units("id"), Model::Number(f64::from(id) + 0.5));
    let all = (0..700_000)
        .map(|id| Model::Object(vec![record(id), (units("name"), Model::Null)]))
        .collect();
    let too_many = program("export default 1").input(input(&Model::Array(all)));
    assert_eq!(try_run(too_many).unwrap().outcome, Outcome::InputTooLarge);
}
