//! What a run costs in the steps that are dear, as exact numbers. A change that raises one says why.
//!
//! One test: the counts are of the whole process.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use common::{Ended, model::Model, program, state, string};
use isotape_core::{BytesFile, Counts, Input, KeptText, Limits, Program, counts};

/// Counts all requests for memory and, separately, those of at least [`LARGE`] bytes.
struct Counting;

const LARGE: usize = 1 << 20;
static PIECES: AtomicU32 = AtomicU32::new(0);
static LARGE_PIECES: AtomicU32 = AtomicU32::new(0);

fn note(size: usize) {
    PIECES.fetch_add(1, Relaxed);
    if size >= LARGE {
        LARGE_PIECES.fetch_add(1, Relaxed);
    }
}

// SAFETY: every call goes to `System` unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        // SAFETY: the caller keeps the contract of `alloc`, which is the same here.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        // SAFETY: as above.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        // SAFETY: `at` came from `System`, by the methods here.
        unsafe { System.dealloc(at, layout) }
    }
    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        note(size);
        // SAFETY: `at` came from `System`, by the methods here.
        unsafe { System.realloc(at, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Without a range that all heaps share there is nothing to count.
const IS_COUNTED: u32 = cfg!(feature = "ptrcomp") as u32;

/// What one run of `program` costs, and the large pieces of memory it took from Rust's allocator.
#[track_caller]
fn cost(program: Program, result: &str) -> (Counts, u32) {
    let (before, pieces) = (counts(), LARGE_PIECES.load(Relaxed));
    let running = common::start(program).unwrap();
    let body = running.body();
    running.gone();
    let (after, pieces) = (counts(), LARGE_PIECES.load(Relaxed) - pieces);
    // Only now: this takes memory of its own.
    Ended::read(&body).assert_value(result);
    let cost = Counts {
        isolates: after.isolates - before.isolates,
        isolates_from_a_state: after.isolates_from_a_state - before.isolates_from_a_state,
        isolates_ahead: after.isolates_ahead - before.isolates_ahead,
        contexts: after.contexts - before.contexts,
        contexts_from_a_state: after.contexts_from_a_state - before.contexts_from_a_state,
        contexts_ahead: after.contexts_ahead - before.contexts_ahead,
        spares_dropped: after.spares_dropped - before.spares_dropped,
        caches_emptied: after.caches_emptied - before.caches_emptied,
        compiles: after.compiles - before.compiles,
        forms_used: after.forms_used - before.forms_used,
        forms_refused: after.forms_refused - before.forms_refused,
        forms_made: after.forms_made - before.forms_made,
        own_forms_used: after.own_forms_used - before.own_forms_used,
        own_forms_refused: after.own_forms_refused - before.own_forms_refused,
        own_forms_made: after.own_forms_made - before.own_forms_made,
        answers_handed: after.answers_handed - before.answers_handed,
        long_copies: after.long_copies - before.long_copies,
        waits_in_vain: after.waits_in_vain - before.waits_in_vain,
        waits_for_code: after.waits_for_code - before.waits_for_code,
        waits_to_stop: after.waits_to_stop - before.waits_to_stop,
        known_names: after.known_names - before.known_names,
        collected_when_asked: after.collected_when_asked - before.collected_when_asked,
        objects_at_once: after.objects_at_once - before.objects_at_once,
        heaps_counted: after.heaps_counted - before.heaps_counted,
    };
    (cost, pieces)
}

#[test]
fn a_run_costs_what_is_written_here() {
    objects_that_were_made_alike_are_asked_for_their_names_once();
    objects_with_names_that_come_often_are_made_in_one_call();
    quoting_a_string_takes_no_piece_per_escape();

    let plain = Counts {
        isolates: 1,
        contexts: 1,
        // The script that prepares `WebAssembly`, and the program.
        compiles: 2,
        // When it begins.
        heaps_counted: IS_COUNTED,
        ..Counts::default()
    };
    let small = || program("export default (x) => x").input(common::input(&Model::Number(1.0)));
    assert_eq!(cost(small(), "1"), (plain, 0));
    // Nothing is kept from the run before.
    assert_eq!(cost(small(), "1"), (plain, 0));

    let with_module = program("import { one } from 'one'; export default one");
    let with_module = with_module.module("one", "export const one = 1");
    let one_more = Counts {
        compiles: 3,
        ..plain
    };
    assert_eq!(cost(with_module, "1"), (one_more, 0));

    // `JSON.parse` and `JSON.stringify` are made when a program first asks for them, each once.
    for (code, made) in [
        ("export default JSON.parse('1')", 1),
        ("export default JSON.parse('1') * JSON.parse('1')", 1),
        ("export default JSON.parse(JSON.stringify(1))", 2),
    ] {
        let made = Counts {
            compiles: 2 + made,
            ..plain
        };
        assert_eq!(cost(program(code), "1"), (made, 0), "{code}");
    }

    let state = state("globalThis.one = 1");
    let from_a_state = Counts {
        isolates: 1,
        isolates_from_a_state: 1,
        contexts: 1,
        contexts_from_a_state: 1,
        // The state has the script's work in it.
        compiles: 1,
        heaps_counted: IS_COUNTED,
        ..Counts::default()
    };
    let run = || program("export default one").snapshot(&state);
    assert_eq!(cost(run(), "1"), (from_a_state, 0));
    // Those of `JSON` too.
    let run = || program("export default JSON.parse(JSON.stringify(one))").snapshot(&state);
    assert_eq!(cost(run(), "1"), (from_a_state, 0));

    // And once each time it sleeps.
    for sleeps in [1, 5] {
        let code = format!(
            "export default async (_, {{ get }}) => {{
                for (let i = 0; i < {sleeps}; i++) await get();
            }}"
        );
        let program = program(&code).host_function("get");
        let before = counts();
        common::answered(program, &Model::Number(1.0), false);
        let after = counts();
        assert_eq!(after.answers_handed - before.answers_handed, sleeps);
        let counted = after.heaps_counted - before.heaps_counted;
        assert_eq!(counted, IS_COUNTED * (1 + sleeps));
    }

    // Texts that come again: `cost` waits for what is done after the end, too.
    let texts = [
        "import { one } from 'one'; export default one",
        "export const one = 1",
    ];
    let texts = texts.map(KeptText::from);
    let again = || {
        let [code, module] = texts.clone();
        Program::new(code)
            .limits(common::small())
            .module("one", module)
    };
    assert_eq!(cost(again(), "1"), (one_more, 0));
    let makes = Counts {
        forms_made: 2,
        ..one_more
    };
    assert_eq!(cost(again(), "1"), (makes, 0));
    let uses = Counts {
        // The script of ours.
        compiles: 1,
        forms_used: 2,
        ..plain
    };
    assert_eq!(cost(again(), "1"), (uses, 0));
    assert_eq!(cost(again(), "1"), (uses, 0));
    // V8 takes no form from another state, so none is offered. This one came for the first time.
    let from_another = Counts {
        compiles: 2,
        ..from_a_state
    };
    assert_eq!(cost(again().snapshot(&state), "1"), (from_another, 0));

    // The value goes straight from the message into V8.
    let large = string(&"x".repeat(LARGE + 1));
    let takes = |code: &str| program(code).input(common::input(&large));
    let (_, pieces) = cost(takes("export default (x) => x.length"), "1048577");
    assert_eq!(pieces, 0, "reading an input");

    // Long bytes stay where they came, if they are nearly all of the message.
    let bytes = |len: usize| Model::Bytes(vec![7; len]);
    let copies = |input: Input, result: &str| {
        let code = "export default (x) => [x].flat().map((x) => x.length).join()";
        cost(program(code).input(input), &format!("{result:?}"))
            .0
            .long_copies
    };
    for len in [LARGE, 64 * 1024] {
        let small = Model::Number(1.0);
        let nearly_all = Model::Array(vec![bytes(len), bytes(len / 32), small]);
        let lengths = format!("{len},{},", len / 32);
        assert_eq!(copies(common::input_in_place(&nearly_all), &lengths), 0);
        // Else the program could keep more than it is charged for.
        let not_all = Model::Array(vec![bytes(len), bytes(len / 8)]);
        let lengths = format!("{len},{}", len / 8);
        let expected = 1 + u32::from(len / 8 >= 64 * 1024);
        assert_eq!(copies(common::input_in_place(&not_all), &lengths), expected);
        // And whoever cannot promise that nobody else uses the message gets a copy.
        assert_eq!(copies(common::input(&bytes(len)), &len.to_string()), 1);
    }
    // From a file it is one copy, straight into the memory that V8 has made for the array.
    let path = std::env::temp_dir().join(format!("isotape-counts-{}", std::process::id()));
    std::fs::write(&path, vec![7; 4 * LARGE]).unwrap();
    let file = BytesFile::map(std::fs::File::open(&path).unwrap().as_fd()).unwrap();
    std::fs::remove_file(path).unwrap();
    for len in [LARGE, 4 * LARGE] {
        let mut message = Vec::new();
        common::put_places(&mut message, &[(0, len as u32)]);
        // SAFETY: the place is inside the file, which nobody changes.
        let input = unsafe { Input::in_message(&Arc::new(message), 0).file(&file) };
        let code = "export default ([x]) => x.length";
        let (counts, pieces) = cost(program(code).input(input), &len.to_string());
        assert_eq!((counts.long_copies, pieces), (1, 0));
    }
    // The rest of the message may be a sixteenth, and not a byte more. Here it is a list of two, the bytes with
    // 4 of head and up to 7 of padding, and a string that takes what is left.
    for (more, expected) in [(0, 0), (1, 1)] {
        let rest = |filler: usize| {
            let value = Model::Array(vec![bytes(LARGE), string(&"x".repeat(filler))]);
            (
                common::model::encode(&value, u32::MAX).unwrap().len() - LARGE,
                value,
            )
        };
        let filler = LARGE / 16 - (rest(LARGE / 32).0 - LARGE / 32) + more;
        let (rest, value) = rest(filler);
        assert_eq!(rest, LARGE / 16 + more);
        let lengths = format!("{LARGE},{filler}");
        assert_eq!(copies(common::input_in_place(&value), &lengths), expected);
    }
    // One that fits into a frame is copied as ever, and that is not counted.
    assert_eq!(
        copies(common::input_in_place(&bytes(64 * 1024 - 1)), "65535"),
        0
    );

    // Answers the same, however many and however full the limit is. V8 makes room for them as for a program's own: it
    // collects those that are not kept when they come to about 64 MiB, and not only when the limit is full.
    let answers = |size: usize, limit: usize, times: u32, body: &str| {
        let code = format!(
            "export default async (_, {{ get }}) => {{
                let last, sum = 0;
                const all = [];
                for (let i = 0; i < {times}; i++) {{ {body} }}
                return sum;
            }}"
        );
        let limits = Limits {
            array_buffer_bytes: limit * LARGE,
            ..common::small()
        };
        let program = program(&code).host_function("get").limits(limits);
        let before = counts().long_copies;
        let (ended, most) = common::answered(program, &bytes(size * LARGE), true);
        ended.assert_value(&(times as usize * size * LARGE).to_string());
        let what = format!("{times} of {size} MiB, limit {limit}: {body}");
        assert_eq!(counts().long_copies, before, "{what}");
        most
    };
    let drops = "sum += (await get()).length";
    let keeps_last = "last = await get(); sum += last.length";
    let keeps_all = "all.push(await get()); sum += all.at(-1).length";
    let most = answers(1, 1024, 300, drops);
    assert!(most < 150, "{most} at once");
    answers(64, 64, 4, drops);
    answers(32, 128, 12, keeps_last);
    answers(48, 128, 8, keeps_last);
    answers(64, 128, 5, keeps_last);
    answers(64, 128, 2, keeps_all);
    answers(1, 128, 128, keeps_all);

    // And into the message that the service gets, which is the one large piece.
    let text = "export default 'x'.repeat(2 ** 20 + 1)";
    let (_, pieces) = cost(program(text), &format!("{:?}", "x".repeat(LARGE + 1)));
    assert_eq!(pieces, 1, "writing a result");

    // Byte arrays the same.
    let large = Model::Bytes(vec![0; LARGE + 1]);
    let bytes = common::show(&large);
    let takes = |code: &str| program(code).input(common::input(&large));
    let (_, pieces) = cost(takes("export default (x) => x.length"), "1048577");
    assert_eq!(pieces, 0, "reading bytes");
    let code = "export default new Uint8Array(2 ** 20 + 1)";
    let (_, pieces) = cost(program(code), &bytes);
    assert_eq!(pieces, 1, "writing bytes");
}

fn quoting_a_string_takes_no_piece_per_escape() {
    let before = PIECES.load(Relaxed);
    let ended = common::run(r#"console.log(["'\\\t\n\r\u009f".repeat(1600)]); export default 1"#);
    let pieces = PIECES.load(Relaxed) - before;
    eprintln!("{pieces} allocations for 9600 escapes");
    ended.assert_value("1");
    assert_eq!(ended.stdout.len(), 7 + 1600 * 16);
    // Including the whole run, well below even one of the six kinds of escape.
    assert!(pieces < 1000, "{pieces} allocations for 9600 escapes");
}

/// However a program makes them. All in one test: the counts are those of the process.
fn objects_that_were_made_alike_are_asked_for_their_names_once() {
    // Until the 16th object of a message nobody looks. The list is the first. From there on four of a kind are read as if
    // there were no others, and from the fifth we learn the names.
    const NO_LOOK: u32 = 14;
    const FIRST: u32 = 5;
    let known = |make: &str| {
        let code = format!(
            "const all = Array.from({{ length: 1000 }}, (_, i) => ({make})); export default async (_, {{ get }}) => {{ \
             await get(all); await get(all); return 1; }}"
        );
        let before = counts().known_names;
        let program = program(&code).host_function("get").limits(Limits {
            value_bytes: 64 << 20,
            ..common::small()
        });
        common::answered(program, &Model::Null, false)
            .0
            .assert_value("1");
        counts().known_names - before
    };
    // What is known is dropped after each message.
    let two = |objects: u32| 2 * objects;
    assert_eq!(
        known("{ id: i, name: 'x', open: true }"),
        two(1000 - NO_LOOK - FIRST)
    );
    // The names of the inner ones are others, and known as well. Here four of the first 15 are lists.
    let inner = "{ id: i / 2, all: [{ a: 1 }, { a: 1.5 }], of: { id: i, name: '' } }";
    assert_eq!(known(inner), two(4000 - 11 - 3 * FIRST));
    // Names that are not Latin-1, more than a hundred, or more than 1 KiB of them.
    assert_eq!(known("{ я: 1 }"), 0);
    let many = |names: u32, tail: &str| {
        known(&format!(
            "Object.fromEntries(Array.from({{ length: {names} }}, (_, i) => ['n' + i + '{tail}', 1]))"
        ))
    };
    assert_eq!(many(100, ""), two(1000 - NO_LOOK - FIRST));
    assert_eq!(many(101, ""), 0);
    assert_eq!(many(10, &"x".repeat(101)), 0);
    // Names that are not in the hidden class: numbers, and those V8 keeps in a table.
    assert_eq!(known("{ a: 1, 0: 1 }"), 0);
    assert_eq!(
        known("(() => { const it = { a: 1, b: 2 }; delete it.a; return it; })()"),
        0
    );
    // There is room for 64 kinds, but those that would lie too close together share it.
    let kinds = known("{ ['a' + i % 40]: 1, b: 2 }");
    assert!(kinds > two(600), "{kinds}");
}

/// Which objects are made at once, whoever chooses the names. The small calls around that are not counted. All in one test:
/// the counts are those of the process.
fn objects_with_names_that_come_often_are_made_in_one_call() {
    let object = |names: &[&str]| {
        let entries = names.iter().map(|name| (*name, Model::Null));
        common::model::object(entries.collect())
    };
    let made = |all: Vec<Model>| {
        let count = all.len().to_string();
        let program =
            program("export default (all) => all.length").input(common::input(&Model::Array(all)));
        cost(program, &count).0.objects_at_once
    };
    let often = |names: &[&str]| made(vec![object(names); 1000]);
    // The first show that the names come again.
    const FIRST: u32 = 2;
    assert_eq!(often(&["id", "name", "price", "open"]), 1000 - FIRST);
    // Also those inside others, however short their own list is.
    let items = Model::Array(vec![object(&["article", "count"]); 3]);
    let order = common::model::object(vec![
        ("id", Model::Null),
        ("customer", object(&["name", "city"])),
        ("items", items),
    ]);
    let expected = (64 - FIRST) + (64 - FIRST) + (192 - FIRST);
    assert_eq!(made(vec![order.clone(); 64]), expected);
    // In a shorter list nobody even looks at the names, nor at a single one: it would not pay.
    assert_eq!((made(vec![order; 63]), often(&["id"])), (0, 0));

    // What V8 does not guard itself, so we have to. It ends the process for a name that is an index, and what only looks
    // like one is not worth a second look.
    for index in ["0", "7", "4294967294", "4294967295", "01", "1e3"] {
        assert_eq!(often(&["id", index]), 0, "{index}");
    }
    // Neither does it take a name that comes twice.
    assert_eq!(often(&["id", "name", "id"]), 0);
    assert_eq!(often(&["", ""]), 0);
    // It takes for granted that they are ASCII.
    for name in ["é", "я"] {
        assert_eq!(often(&["id", name]), 0, "{name}");
    }
    let alone = Model::Object(vec![
        (vec![0xd800], Model::Null),
        (vec![0xdc00], Model::Null),
    ]);
    assert_eq!(made(vec![alone; 1000]), 0);
    // And these are names like any other. `shapes.rs` looks at what comes out.
    for name in ["-0", "-1", " 7", "", "__proto__", "constructor"] {
        assert_eq!(often(&["id", name]), 1000 - FIRST, "{name}");
    }
    // We keep the names, so there is an end to them.
    let long = "x".repeat(1023);
    assert_eq!(
        (often(&[&long, "y"]), often(&[&long, "yy"])),
        (1000 - FIRST, 0)
    );
    let many: Vec<String> = (0..101).map(|at| format!("n{at}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    assert_eq!((often(&many[..100]), often(&many)), (1000 - FIRST, 0));

    // Lists of many kinds: each as often as `times` says, and `then` 1000 of one more.
    let kinds = |kinds: usize, times: usize, then: usize| {
        let names = |at: usize| [format!("id{at}"), format!("name{at}")];
        let all = (0..times * kinds).map(|at| at % kinds);
        let all = all.chain(std::iter::repeat_n(kinds, then));
        let all = all.map(|kind| object(&names(kind).each_ref().map(String::as_str)));
        made(all.collect())
    };
    assert_eq!(kinds(30, 100, 0), 30 * (100 - FIRST));
    // After 256 in vain nobody looks at the names of this message any more.
    assert_eq!(kinds(10_000, 1, 0), 0);
    assert_eq!(kinds(200, 1, 1000), 1000 - FIRST);
    assert_eq!(kinds(300, 1, 1000), 0);
    // But one made at once makes up for one in vain: here 400 were, and never 256 more than at once.
    let new = |at: usize| object(&[&format!("a{at}"), "b"]);
    let known = object(&["id", "name"]);
    let by_turns = (0..400).flat_map(|at| [known.clone(), new(at)]);
    assert_eq!(made(by_turns.collect()), 400 - FIRST);
    // There is room for 128 kinds, however many a message has. Each comes 40 times in a row, so none is given up early.
    let in_a_row = (0..1000 * 40).map(|at| new(at / 40));
    let many = made(in_a_row.collect());
    assert!((1..=128 * (40 - FIRST)).contains(&many), "{many}");

    // What is known stays so for the answers of host functions, and what was looked at in vain counts for its own message.
    let asks = program(
        "export default async (_, { get }) => { for (let i = 0; i < 3; i++) await get(); return 1; }",
    );
    let in_vain = (0..300)
        .map(|at| object(&[&format!("a{at}"), "b"]))
        .collect();
    let asks = asks.input(common::input(&Model::Array(in_vain)));
    let before = counts().objects_at_once;
    let some = Model::Array(vec![object(&["id", "name"]); 64]);
    common::answered(asks.host_function("get"), &some, false)
        .0
        .assert_value("1");
    assert_eq!(counts().objects_at_once - before, 3 * 64 - FIRST);
}
