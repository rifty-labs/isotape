//! isotape's core, called from Rust as a consumer would.

use std::sync::{Arc, mpsc};
use std::time::Duration;

use isotape_core::{
    Answer, Input, KeptText, Limits, Lost, Outlet, Program, Setup, SharedBytes, SharedBytesById,
    Snapshot, Text,
};
use isotape_protocol::Violation;

use super::Side;
use crate::scenarios::{self, Scenario};

pub struct IsotapeCore {
    snapshot: Option<Snapshot>,
    /// None if the scenario has no shared bytes.
    shared: Vec<SharedBytes>,
    /// `undefined`, what the host function gives.
    nothing: Input,
}

/// What a run says to the thread that waits for it.
#[derive(Debug)]
pub enum Said {
    /// Its program calls the host function. The id of the call.
    Call(u32),
    Ended(Vec<u8>),
}

/// Gone when nothing of the run is left, its isolate included.
pub struct End(pub mpsc::Sender<Said>);

impl Outlet for End {
    fn call(&self, call: u32, _: &mut Vec<u8>) {
        self.0.send(Said::Call(call)).expect("`run` waits");
    }
    fn leaving(&self, why: Lost) {
        // A panic would end only the thread that reports, and `run` would wait for ever.
        eprintln!("{}", why.reason());
        std::process::abort();
    }
    fn worn_out(&self, _: u32) {
        eprintln!("the programs leave too much behind to go on in this process");
        std::process::abort();
    }
    fn ended(&self, body: Vec<u8>) {
        self.0.send(Said::Ended(body)).expect("`run` waits");
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("the input or an answer: {violation}");
    }
}

impl Side for IsotapeCore {
    const FLAGS: &'static [&'static str] = isotape_core::V8_FLAGS;

    /// Gives the program of the next run.
    type Program = Box<dyn Fn() -> Program>;

    fn start(scenario: &Scenario) -> Self {
        // One of the builds has nothing to count with. The report says so.
        #[cfg(not(feature = "ptrcomp"))]
        isotape_core::allow_uncounted_malloc();
        let snapshot = scenario.snapshot.as_ref().map(|source| prepare(source));
        let shared =
            scenario.each_shared(|bytes| SharedBytes::new(bytes).expect("the bytes can be shared"));
        const UNDEFINED: u8 = 0;
        let nothing = Input::in_message(&Arc::new(vec![UNDEFINED]), 0);
        Self {
            snapshot,
            shared,
            nothing,
        }
    }

    /// Shared bytes come as its input.
    fn program(&self, scenario: &Scenario, program: &scenarios::Program) -> Self::Program {
        let limits = Limits {
            heap_bytes: scenario.heap_bytes,
            // The limits are on, and far enough away for a debug build on a busy machine.
            wall_time: Duration::from_secs(60),
            cpu_time: Duration::from_secs(60),
            ..Limits::default()
        };
        let snapshot = self.snapshot.clone();
        let input = (!self.shared.is_empty()).then(|| {
            let mut by_id = SharedBytesById::default();
            for (id, bytes) in (0..program.shared).zip(&self.shared) {
                by_id.insert(id, bytes.clone());
            }
            array_of_shared(program.shared).shared_bytes(&by_id)
        });
        let calls_host = scenario.calls_host;
        let of = move |code: KeptText| {
            let mut program = Program::new(code).limits(limits.clone());
            if let Some(snapshot) = &snapshot {
                program = program.snapshot(snapshot);
            }
            if let Some(input) = &input {
                program = program.input(input.clone());
            }
            if calls_host {
                program = program.host_function("nothing");
            }
            program
        };
        let text = Text::from(program.source.as_str());
        if scenario.is_known {
            let program = of(text.into());
            Box::new(move || program.clone())
        } else {
            // Each has the text for itself, so no run leaves the next what V8 compiled.
            Box::new(move || of(text.clone().into()))
        }
    }

    fn run(&mut self, program: &Self::Program) -> (Option<String>, Option<Duration>) {
        let (end, ended) = mpsc::channel();
        let run = isotape_core::start(program(), End(end)).expect("the program can start");
        let body = loop {
            match ended.recv().expect("every run has an end") {
                Said::Call(call) => run.answer(call, Answer::Value(self.nothing.clone())),
                Said::Ended(body) => break body,
            }
        };
        drop(run);
        // The end comes before the isolate goes, and that counts too.
        ended.recv().expect_err("a run has one end");
        (json(&body), None)
    }
}

/// Takes the state from the message `ended` and hands it back in, as the service does.
pub fn prepare(source: &str) -> Snapshot {
    let (end, ended) = mpsc::channel();
    drop(isotape_core::prepare(Setup::new(source), End(end)).expect("the setup can start"));
    let Ok(Said::Ended(body)) = ended.recv() else {
        panic!("a setup calls nothing and has an end");
    };
    let [6, rest @ ..] = &body[..] else {
        panic!("the setup failed: {}", body.escape_ascii());
    };
    let (length, rest) = varint(rest);
    // SAFETY: `prepare` has just stored it, in this process.
    let snapshot = unsafe { Snapshot::from_state(Arc::new(rest[..length].to_vec())) };
    snapshot.expect("the state is of this build")
}

/// An array of the shared bytes 0, 1 and so on. See docs/protocol.md.
fn array_of_shared(count: u32) -> Input {
    const ARRAY: u8 = 10;
    const SHARED: u8 = 12;
    let below_128 = |number: u32| u8::try_from(number).ok().filter(|&byte| byte < 128);
    let one_byte = |number| below_128(number).expect("no scenario has more");
    let mut value = vec![ARRAY, one_byte(count)];
    value.extend((0..count).flat_map(|id| [SHARED, one_byte(id)]));
    Input::in_message(&Arc::new(value), 0)
}

/// The value in a message `ended`: a string, or `undefined`. See docs/protocol.md.
fn json(body: &[u8]) -> Option<String> {
    let [0, value @ ..] = body else {
        panic!("the program did not finish: {}", body.escape_ascii());
    };
    match value {
        [0, ..] => None,
        [7, rest @ ..] => {
            let (head, text) = varint(rest);
            assert!(head % 2 == 0, "the results are plain text");
            Some(String::from_utf8(text[..head / 2].to_vec()).expect("the results are ASCII"))
        }
        _ => panic!("not a string: {}", body.escape_ascii()),
    }
}

fn varint(bytes: &[u8]) -> (usize, &[u8]) {
    let digits = 1 + bytes.iter().take_while(|&&byte| byte >= 0x80).count();
    let number = (bytes[..digits].iter().rev())
        .fold(0, |number, byte| number << 7 | usize::from(byte & 0x7f));
    (number, &bytes[digits..])
}
