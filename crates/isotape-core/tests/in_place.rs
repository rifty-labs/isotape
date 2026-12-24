//! Long bytes that a program gets where they lie in the message: it cannot tell them from others.
//! `counts.rs` holds which ones those are.

mod common;

use std::sync::mpsc;

use common::{
    Ended, Outcome, input_in_its_message, input_in_place, model::Model, program, small, try_run,
};
use isotape_core::{Answer, Limits, Lost, Outlet, Program};
use isotape_protocol::Violation;

const MIB: usize = 1 << 20;

fn bytes(len: usize) -> Model {
    Model::Bytes((0..len).map(|i| i as u8).collect())
}

fn limits(array_buffer_bytes: usize) -> Limits {
    Limits {
        array_buffer_bytes,
        ..small()
    }
}

#[test]
fn a_program_does_with_them_what_it_does_with_others() {
    let code = "
        export default ([first, x]) => {
            const all = (step) => { let sum = 0; for (let i = 0; i < x.length; i += step) sum += x[i]; return sum; };
            const before = [first, x.length, x.byteOffset, x.buffer.byteLength, all(1)];
            // As the widest elements there are, and with operations that need them aligned.
            const wide = new BigInt64Array(x.buffer);
            Atomics.add(wide, 1, 1n);
            const doubles = new Float64Array(x.buffer);
            doubles[doubles.length - 1] = 0.5;
            const after = [x[8], new DataView(x.buffer).getFloat64(x.length - 8, true)];
            const moved = x.buffer.transfer();
            const gone = [x.length, moved.byteLength, new Uint8Array(moved)[8]];
            const shorter = moved.transfer(16);
            return [before, after, gone, shorter.byteLength, new Uint8Array(shorter)[8]];
        }";
    // At every offset in the message.
    for before in 0..8 {
        let first = Model::String(vec![b'a'.into(); before]);
        let input = Model::Array(vec![first, bytes(MIB)]);
        let text = "a".repeat(before);
        let sum = (0..256).sum::<usize>() * MIB / 256;
        try_run(program(code).input(input_in_place(&input)))
            .unwrap()
            .assert_value(&format!(
                "[[{text:?},1048576,0,1048576,{sum}],[9,0.5],[0,1048576,9],16,9]"
            ));
    }
}

#[test]
fn they_count_toward_the_limit() {
    let value = bytes(MIB);
    let run = |code: &str, limit| {
        let program = program(code)
            .input(input_in_place(&value))
            .limits(limits(limit));
        try_run(program).unwrap()
    };
    assert_eq!(
        run("export default 1", MIB - 1).outcome,
        Outcome::InputTooLarge
    );
    run("export default (x) => x.length", MIB).assert_value("1048576");
    let more = "export default (x) => new Uint8Array(2 ** 20).length + x.length";
    run(more, 2 * MIB - 1).assert_error("RangeError: Array buffer allocation failed");
    run(more, 2 * MIB).assert_value("2097152");
}

/// Answers each call with 1 MiB.
struct Service(mpsc::Sender<Said>);

enum Said {
    Call(u32),
    Ended(Ended),
}

impl Outlet for Service {
    fn call(&self, call: u32, _: &mut Vec<u8>) {
        self.0.send(Said::Call(call)).unwrap();
    }
    fn leaving(&self, _: Lost) {
        eprintln!("a program did not stop");
        std::process::abort();
    }
    fn ended(&self, body: Vec<u8>) {
        self.0.send(Said::Ended(Ended::read(&body))).unwrap();
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}")
    }
}

fn answered_with_1_mib(program: Program) -> Ended {
    answered_with_1_mib_each(program).0
}

/// How it ended, and the most messages that were in memory at once.
fn answered_with_1_mib_each(program: Program) -> (Ended, usize) {
    let value = bytes(MIB);
    let (mut messages, mut most) = (Vec::new(), 0);
    let (says, hears) = mpsc::channel();
    let run = isotape_core::start(program, Service(says)).unwrap();
    let ended = loop {
        match hears.recv().unwrap() {
            Said::Call(call) => {
                let (input, message) = input_in_its_message(&value);
                messages.push(message);
                messages.retain(|message| message.strong_count() > 0);
                most = most.max(messages.len());
                run.answer(call, Answer::Value(input));
            }
            Said::Ended(ended) => break ended,
        }
    };
    drop(run);
    // Until the isolate is gone.
    assert!(hears.recv().is_err());
    (ended, most)
}

#[test]
fn a_program_that_lets_go_of_them_gets_room_for_more() {
    let run = |code: &str| {
        let program = program(code).host_function("get").limits(limits(3 * MIB));
        answered_with_1_mib(program)
    };
    let dropped = "
        export default async (_, host) => {
            let sum = 0;
            for (let i = 0; i < 50; i++) sum += (await host.get()).length;
            return sum;
        }";
    run(dropped).assert_value("52428800");
    // One that does not is told so by the call, as with a copy.
    let kept = "
        export default async (_, host) => {
            const all = [];
            try { for (;;) all.push(await host.get()); }
            catch (error) { return [all.length, error.name, all.every((x) => x[255] === 255)]; }
        }";
    run(kept).assert_value("[3,\"RangeError\",true]");
}

#[test]
fn a_program_that_keeps_none_of_them_does_not_fill_its_limit() {
    let code = "
        export default async (_, host) => {
            let sum = 0;
            for (let i = 0; i < 300; i++) sum += (await host.get()).length;
            return sum;
        }";
    let program = program(code).host_function("get").limits(limits(1 << 30));
    let (ended, most) = answered_with_1_mib_each(program);
    ended.assert_value("314572800");
    // V8 collects them when they come to about 64 MiB, as it does with a program's own.
    assert!(most < 150, "{most} at once");
}
