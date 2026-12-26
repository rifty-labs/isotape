//! Bytes that programs share: what a program can do with them and what stays of them.

mod common;

use std::sync::{Arc, mpsc};

use common::{
    Ended,
    model::{self, Model},
    small, try_run,
};
use isotape_core::{
    Answer, Error, Input, Limits, Lost, Outlet, Program, Run, SharedBytes, SharedBytesById,
};
use isotape_protocol::Violation;

#[track_caller]
fn assert_value(program: &Program, expected: &str) {
    try_run(program.clone()).unwrap().assert_value(expected);
}

/// An array of shared bytes with these ids, as a message has it.
fn array_of(ids: &[u8], by_id: &SharedBytesById) -> Input {
    let mut message = vec![10, ids.len() as u8];
    message.extend(ids.iter().flat_map(|&id| [12, id]));
    Input::in_message(&Arc::new(message), 0).shared_bytes(by_id)
}

fn by_id<const N: usize>(all: [(u32, &SharedBytes); N]) -> SharedBytesById {
    let mut by_id = SharedBytesById::default();
    for (id, bytes) in all {
        by_id.insert(id, bytes.clone());
    }
    by_id
}

enum Said {
    Call(u32),
    Ended(Ended),
    Broken(Violation),
}

/// Says what the run says, and when it goes, all of the run is gone.
struct Line(mpsc::Sender<Said>);

impl Outlet for Line {
    fn call(&self, call: u32, _: &mut Vec<u8>) {
        self.0.send(Said::Call(call)).unwrap();
    }
    fn leaving(&self, _: Lost) {
        panic!("a program did not stop");
    }
    fn worn_out(&self, _: u32) {
        panic!("nothing was left behind");
    }
    fn ended(&self, body: Vec<u8>) {
        self.0.send(Said::Ended(Ended::read(&body))).unwrap();
    }
    fn broken(&self, violation: Violation) -> ! {
        self.0.send(Said::Broken(violation)).unwrap();
        loop {
            std::thread::park();
        }
    }
}

struct Going(Run, mpsc::Receiver<Said>);

impl Going {
    fn start(program: Program) -> Self {
        let (says, hears) = mpsc::channel();
        Self(isotape_core::start(program, Line(says)).unwrap(), hears)
    }

    fn call(&self) -> u32 {
        match self.1.recv().unwrap() {
            Said::Call(call) => call,
            Said::Ended(ended) => panic!("no call: {ended:?}"),
            Said::Broken(violation) => panic!("no call: {violation}"),
        }
    }

    fn end(&self) -> Ended {
        match self.1.recv().unwrap() {
            Said::Ended(ended) => ended,
            Said::Call(_) => panic!("a call and no end"),
            Said::Broken(violation) => panic!("no end: {violation}"),
        }
    }

    /// Waits until its isolate is gone, and all that belonged to it.
    fn gone(self) {
        let Self(run, hears) = self;
        drop(run);
        assert!(hears.recv().is_err());
    }
}

#[test]
fn writes_to_shared_bytes_stay_in_the_run() {
    // Three pages of 16 KiB, as macOS has them, the last one not full.
    let bytes = SharedBytes::new(&[7; 40_000]).unwrap();
    let program = Program::new(
        "export default ([b, again]) => {
           const before = [b.every((x) => x === 7), b.length];
           b[39999] = 1;
           const onePage = [b[0], b[39999]];
           b.fill(1);
           return [before, onePage, b[0], again === b];
         }",
    )
    .input(array_of(&[5, 5], &by_id([(5, &bytes)])));
    std::thread::scope(|threads| {
        for _ in 0..4 {
            threads.spawn(|| {
                for _ in 0..5 {
                    assert_value(&program, "[[true,40000],[7,1],1,true]");
                }
            });
        }
    });
}

#[test]
fn shared_bytes_may_be_empty_and_outlive_their_handle() {
    let program = {
        let some = SharedBytes::new(b"abc").unwrap();
        let none = SharedBytes::new(b"").unwrap();
        Program::new("export default ([some, none]) => [some[2], none.length]")
            .input(array_of(&[1, 2], &by_id([(1, &some), (2, &none)])))
    };
    assert_value(&program, "[99,0]");
}

#[test]
fn every_way_to_the_same_bytes_gives_the_same_array() {
    let (some, none) = (
        SharedBytes::new(b"abc").unwrap(),
        SharedBytes::new(b"").unwrap(),
    );
    // Equal bytes are not the same bytes.
    let twin = SharedBytes::new(b"abc").unwrap();
    let by_id = by_id([(1, &some), (2, &none), (3, &twin)]);
    let program = Program::new(
        "export default async (input, host) => {
           const [a, again, none, noneAgain, twin] = input;
           a[0] = 0;
           const [later] = await host.get();
           return [a === again, a === later, a, twin, none === noneAgain, none.length,
                   Object.getPrototypeOf(a) === Uint8Array.prototype];
         }",
    )
    .limits(small())
    .host_function("get")
    .input(array_of(&[1, 1, 2, 2, 3], &by_id));
    for _ in 0..2 {
        let run = Going::start(program.clone());
        run.0
            .answer(run.call(), Answer::Value(array_of(&[1], &by_id)));
        run.end()
            .assert_value("[true,true,bytes[0, 98, 99],bytes[97, 98, 99],true,0,true]");
        run.gone();
    }
}

#[test]
fn an_id_means_what_it_named_when_the_message_came() {
    let (old, new) = (
        SharedBytes::new(b"old").unwrap(),
        SharedBytes::new(b"new").unwrap(),
    );
    let mut by_id = by_id([(1, &old)]);
    let before = array_of(&[1], &by_id);
    by_id.remove(1);
    assert!(by_id.is_empty());
    by_id.insert(1, new);
    let program = |input| {
        Program::new("export default ([a]) => a")
            .limits(small())
            .input(input)
    };
    assert_value(&program(before), "bytes[111, 108, 100]");
    assert_value(&program(array_of(&[1], &by_id)), "bytes[110, 101, 119]");
}

#[test]
fn an_id_nobody_sent_is_a_mistake_of_the_service() {
    let bytes = SharedBytes::new(b"abc").unwrap();
    let known = by_id([(1, &bytes)]);
    for by_id in [SharedBytesById::default(), known] {
        let program = Program::new("export default 1").limits(small());
        let run = Going::start(program.input(array_of(&[2], &by_id)));
        let said = run.1.recv().unwrap();
        assert!(matches!(said, Said::Broken(Violation::UnknownObject)));
    }
}

/// A large module is what they are for. What the program changes, it changes for itself.
#[test]
fn a_webassembly_module_can_be_shared_bytes() {
    // `(func (export "f") (result i32) i32.const 7)`; the 7 is the last byte but one.
    let module = b"\0asm\x01\0\0\0\x01\x05\x01\x60\0\x01\x7f\x03\x02\x01\0\x07\x05\x01\x01f\0\0\x0a\x06\x01\x04\0\x41\x07\x0b";
    let bytes = SharedBytes::new(module).unwrap();
    let program = Program::new(
        "export default ([b]) => {
           const f = () => new WebAssembly.Instance(new WebAssembly.Module(b)).exports.f();
           const first = f();
           b[b.length - 2] = 8;
           return [first, f()];
         }",
    )
    .input(array_of(&[1], &by_id([(1, &bytes)])));
    for _ in 0..2 {
        assert_value(&program, "[7,8]");
    }
}

/// None of this takes more memory than the limits and the bytes themselves.
#[test]
fn what_a_program_makes_of_shared_bytes_counts() {
    let bytes = SharedBytes::new(&[7; 4 << 20]).unwrap();
    let program = |body: &str| {
        Program::new(format!(
            "const tried = (body) => {{ try {{ return body(); }} catch (error) {{ return error.name; }} }};
             export default ([b]) => {body}"
        ))
        .limits(Limits {
            array_buffer_bytes: 1 << 20,
            ..small()
        })
        .input(array_of(&[1], &by_id([(1, &bytes)])))
    };
    for (body, expected) in [
        (
            "[b.buffer.resizable, b.buffer.maxByteLength, b.length]",
            "[false,4194304,4194304]",
        ),
        (
            "[tried(() => b.slice()), b.length]",
            "[\"RangeError\",4194304]",
        ),
        (
            "[tried(() => b.buffer.transfer(2 ** 21)), b.length]",
            "[\"RangeError\",4194304]",
        ),
        (
            "[tried(() => b.buffer.transfer(2 ** 23)), b.length]",
            "[\"RangeError\",4194304]",
        ),
        (
            "[tried(() => b.buffer.transferToFixedLength(2 ** 23)), b.length]",
            "[\"RangeError\",4194304]",
        ),
        ("tried(() => b.buffer.resize(2 ** 23))", "\"TypeError\""),
        (
            "tried(() => Array.from({ length: 4 }, () => b.slice(0, 2 ** 19)).length)",
            "\"RangeError\"",
        ),
        // Within the limit.
        ("b.slice(0, 2 ** 19).length", "524288"),
    ] {
        assert_value(&program(body), expected);
    }
}

#[test]
fn bytes_a_program_has_moved_away_are_gone_for_this_run_only() {
    let bytes = SharedBytes::new(&[7; 100_000]).unwrap();
    let by_id = by_id([(1, &bytes)]);
    let program = Program::new(
        "export default async ([b], host) => {
           const before = b[0];
           let moved = b.buffer.transfer().transferToFixedLength();
           new Uint8Array(moved).fill(1);
           const [again] = await host.get();
           const all = [before, b.length, again === b, new Uint8Array(moved)[99999]];
           // Nobody holds the memory now, and V8 collects.
           moved = undefined;
           for (let i = 0; i < 200; i++) new Uint8Array(2 ** 20);
           return all;
         }",
    )
    .limits(small())
    .host_function("get")
    .input(array_of(&[1], &by_id));
    for _ in 0..2 {
        let run = Going::start(program.clone());
        run.0
            .answer(run.call(), Answer::Value(array_of(&[1], &by_id)));
        run.end().assert_value("[7,0,true,1]");
        run.gone();
    }
}

/// How many mappings of shared bytes of exactly this many pages there are. Each test has a size of its
/// own: the others run beside it.
#[cfg(target_os = "linux")]
fn mappings(pages: usize) -> usize {
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    let is_ours = |line: &&str| {
        let range = line.split(' ').next().unwrap();
        let (start, end) = range.split_once('-').unwrap();
        let address = |text| usize::from_str_radix(text, 16).unwrap();
        line.contains("isotape-shared") && address(end) - address(start) == pages * 4096
    };
    maps.lines().filter(is_ours).count()
}

/// Files of shared bytes this process has open.
#[cfg(target_os = "linux")]
fn is_open(bytes: usize) -> bool {
    let files = std::fs::read_dir("/proc/self/fd").unwrap();
    files.flatten().any(|file| {
        let is_ours = std::fs::read_link(file.path())
            .is_ok_and(|name| name.to_string_lossy().contains("isotape-shared"));
        is_ours && std::fs::metadata(file.path()).is_ok_and(|file| file.len() == bytes as u64)
    })
}

/// The hot path: one mapping for each of the bytes that a run is given, none for others, and none is
/// left. Whatever holds on to the memory, it goes with the isolate.
#[cfg(target_os = "linux")]
#[test]
fn a_run_maps_what_it_is_given_once_and_nothing_stays() {
    const PAGES: usize = 77;
    let bytes = SharedBytes::new(&[7; PAGES * 4096]).unwrap();
    let other = SharedBytes::new(&[7; PAGES * 4096]).unwrap();
    let by_id = by_id([(1, &bytes), (2, &other)]);
    let holds = [
        "",
        "globalThis.kept = b;",
        "globalThis.kept = b.buffer.transfer();",
        "let moved = b.buffer.transfer(); moved = undefined; for (let i = 0; i < 200; i++) new Uint8Array(2 ** 20);",
        "globalThis.kept = Promise.reject(Object.assign(new Error('x'), { b })); kept.catch(() => {});",
        "globalThis.kept = new WeakRef(b); new FinalizationRegistry(() => {}).register(b, 1);",
        "setTimeout(() => b[0], 1e9);",
    ];
    for hold in holds {
        for end in [
            "return 1",
            "return b",
            "throw Object.assign(new Error('x'), { b })",
            "while (true);",
        ] {
            let program = Program::new(format!(
                "export default async ([b], host) => {{
                   {hold}
                   await host.get();
                   {end}
                 }}"
            ))
            .limits(small())
            .host_function("get");
            let run = Going::start(program.input(array_of(&[1, 1], &by_id)));
            let call = run.call();
            assert_eq!(mappings(PAGES), 1, "{hold}");
            run.0.answer(call, Answer::Value(array_of(&[1], &by_id)));
            if end == "while (true);" {
                run.0.cancel();
            }
            run.end();
            run.gone();
            assert_eq!(mappings(PAGES), 0, "{hold} {end}");
        }
    }
}

/// `release` frees the bytes also while a run goes on that came later or that never had them.
#[cfg(target_os = "linux")]
#[test]
fn a_run_holds_no_bytes_but_its_own() {
    const PAGES: usize = 78;
    let bytes = SharedBytes::new(&[7; PAGES * 4096]).unwrap();
    let mut by_id = by_id([(1, &bytes)]);
    drop(bytes);
    let run = Going::start(
        Program::new("export default (_, host) => host.get()")
            .limits(small())
            .host_function("get")
            .input(array_of(&[], &by_id)),
    );
    let call = run.call();
    assert_eq!(mappings(PAGES), 0);
    assert!(is_open(PAGES * 4096));
    by_id.remove(1);
    assert!(!is_open(PAGES * 4096));
    run.0.answer(call, Answer::Failed);
    run.end();
}

/// From now on the kernel refuses each mapping of a file in this process, as it does when there are too
/// many. Others go on: a bound on all memory would hit V8 at any place, and V8 ends the process then.
#[cfg(target_os = "linux")]
fn refuse_to_map_files() {
    use std::mem::offset_of;
    let step = |code: u32, jump_if: u8, jump_else: u8, value: u32| libc::sock_filter {
        code: code as u16,
        jt: jump_if,
        jf: jump_else,
        k: value,
    };
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let equal = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let descriptor = offset_of!(libc::seccomp_data, args) + 4 * size_of::<u64>();
    let steps = [
        step(load, 0, 0, offset_of!(libc::seccomp_data, nr) as u32),
        step(equal, 0, 3, libc::SYS_mmap as u32),
        // The lower half: these systems are little-endian.
        step(load, 0, 0, descriptor as u32),
        step(equal, 1, 0, -1_i32 as u32),
        step(
            libc::BPF_RET,
            0,
            0,
            libc::SECCOMP_RET_ERRNO | libc::ENOMEM as u32,
        ),
        step(libc::BPF_RET, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    let filter = libc::sock_fprog {
        len: steps.len() as u16,
        filter: steps.as_ptr().cast_mut(),
    };
    // SAFETY: the filter and its steps are there for the calls, and the kernel only reads them.
    unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
        let all_threads = libc::SECCOMP_FILTER_FLAG_TSYNC;
        let mode = libc::SECCOMP_SET_MODE_FILTER;
        assert_eq!(
            libc::syscall(libc::SYS_seccomp, mode, all_threads, &filter),
            0
        );
    }
}

/// The system has a bound on mappings. That is an error with a name, and other runs go on.
#[cfg(target_os = "linux")]
#[test]
fn bytes_the_system_cannot_map_are_an_error_that_says_so() {
    // In a process of its own, for which the kernel refuses them.
    const ALONE: &str = "ISOTAPE_TEST_ALONE";
    if std::env::var_os(ALONE).is_none() {
        let name = "bytes_the_system_cannot_map_are_an_error_that_says_so";
        let ended = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(ALONE, "1")
            .output()
            .unwrap();
        assert!(ended.status.success(), "{ended:?}");
        return;
    }
    let bytes = SharedBytes::new(b"abc").unwrap();
    let by_id = by_id([(1, &bytes)]);
    let program = |body: &str| {
        Program::new(format!("export default async (input, host) => {body}"))
            .limits(small())
            .host_function("get")
    };
    let waits = Going::start(program(
        "{ try { return await host.get(); } catch (error) { return [error.code, error.message]; } }",
    ));
    let call = waits.call();
    refuse_to_map_files();
    waits.0.answer(call, Answer::Value(array_of(&[1], &by_id)));
    waits.end().assert_value(
        "[\"HOST_FUNCTION_FAILED\",\"The system could not give the program the shared bytes in the answer of \
         the host function \\\"get\\\": Cannot allocate memory (os error 12). Too many of them may be in use \
         at once.\"]",
    );
    // The second has 20 MiB of text before them, which is on the heap by then: so its place is not free at once.
    let mut much = vec![10, 2];
    let text = Model::String(vec![b'a'.into(); 20 << 20]);
    much.extend(model::encode(&text, u32::MAX).unwrap());
    much.extend([12, 1]);
    let much = Input::in_message(&Arc::new(much), 0).shared_bytes(&by_id);
    for (input, clears_up) in [(array_of(&[1], &by_id), false), (much, true)] {
        let limits = Limits {
            heap_bytes: 64 << 20,
            ..small()
        };
        let refused = Going::start(program("1").limits(limits).input(input));
        let ended = refused.end();
        ended.assert_error(
            "Error: The system could not give the program the shared bytes in the input: ",
        );
        assert_eq!(ended.clears_up, clears_up);
        refused.gone();
    }
    assert_value(&program("1"), "1");
}

#[test]
fn bytes_that_come_in_parts_are_copied_as_they_come() -> Result<(), Error> {
    use isotape_core::SharedBytesInParts;
    let parts = SharedBytesInParts::new(5)?.append(b"he")?.append(b"")?;
    let bytes = parts.append(b"llo")?.finish()?;
    assert_eq!(bytes.len(), 5);
    let program = Program::new("export default ([b]) => b").limits(small());
    assert_value(
        &program.input(array_of(&[1], &by_id([(1, &bytes)]))),
        "bytes[104, 101, 108, 108, 111]",
    );
    assert!(SharedBytesInParts::new(0)?.finish()?.is_empty());
    Ok(())
}
