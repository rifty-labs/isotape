//! Long bytes that a program gets where they lie in the message: it cannot tell them from others.
//! `counts.rs` holds which ones those are.

mod common;

use common::{Outcome, input_in_place, model::Model, program, small, try_run};
use isotape_core::Limits;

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

#[test]
fn a_program_that_lets_go_of_them_gets_room_for_more() {
    let run = |code: &str| {
        let program = program(code).host_function("get").limits(limits(3 * MIB));
        common::answered(program, &bytes(MIB), true).0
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

/// What fits, and what is refused, is the same to the byte as if each answer were copied into a buffer of V8's.
#[test]
fn they_fill_the_limit_exactly() {
    // It keeps all it gets, beside `own` bytes of its own.
    let keeps_all = |own: usize| {
        format!(
            "const own = new Uint8Array({own});
            export default async (_, host) => {{
                const all = [];
                try {{ for (;;) all.push(await host.get()); }}
                catch (error) {{ return [all.length, error.name, own.length]; }}
            }}"
        )
    };
    let check = |size: usize, limit: usize, own: usize, expected: usize| {
        let answer = bytes(size);
        for in_place in [true, false] {
            let program = program(&keeps_all(own)).host_function("get");
            let program = program.limits(limits(limit));
            let (ended, _) = common::answered(program, &answer, in_place);
            ended.assert_value(&format!("[{expected},\"RangeError\",{own}]"));
        }
    };
    check(MIB, 4 * MIB, 0, 4);
    check(MIB, 4 * MIB, 1, 3);
    check(MIB, 4 * MIB + 1, 1, 4);
    check(MIB + 1, 4 * MIB, 0, 3);
    check(MIB + 1, 4 * MIB + 4, 0, 4);
    check(64 * 1024, 4 * MIB, 0, 64);
    check(4 * MIB, 4 * MIB, 0, 1);
    check(4 * MIB, 4 * MIB, 1, 0);
    // The room of one program is none of the others'.
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| (0..5).for_each(|_| check(MIB, 8 * MIB, 0, 8)));
        }
    });
}
