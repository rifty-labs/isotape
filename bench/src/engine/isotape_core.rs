//! isotape's core, called from Rust as a consumer would.

use std::sync::{Arc, mpsc};
use std::time::Duration;

use isotape_core::{Limits, Outlet, Program, Setup, SharedBytes, Snapshot};
use isotape_protocol::Violation;

use super::Side;
use crate::scenarios::Scenario;

pub struct IsotapeCore {
    snapshot: Option<Snapshot>,
    shared: Vec<(String, SharedBytes)>,
}

/// Gone when nothing of the run is left, its isolate included.
struct End(mpsc::Sender<Vec<u8>>);

impl Outlet for End {
    fn call(&self, _: u32, _: &mut Vec<u8>) {
        unreachable!("no scenario has host functions");
    }
    fn leaving(&self) {
        panic!("a program does not stop");
    }
    fn ended(&self, body: Vec<u8>) {
        self.0.send(body).expect("`run` waits");
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("no scenario has an input: {violation}");
    }
}

impl Side for IsotapeCore {
    const FLAGS: &'static [&'static str] = isotape_core::V8_FLAGS;

    type Program = Program;

    fn start(scenario: &Scenario) -> Self {
        let snapshot = scenario.snapshot.as_ref().map(|source| prepare(source));
        let shared = scenario.shared_bytes.as_ref().map(|shared| {
            let bytes = SharedBytes::new(&vec![1; shared.len]).expect("the bytes can be shared");
            let names = 0..shared.names;
            names.map(|n| (format!("b{n}"), bytes.clone())).collect()
        });
        Self {
            snapshot,
            shared: shared.unwrap_or_default(),
        }
    }

    /// A program is a module here. Its result leaves as JSON text, like that of the baseline.
    fn program(&self, scenario: &Scenario, source: &str) -> Program {
        let module = match source {
            "" => "export default undefined".into(),
            expression => format!("export default JSON.stringify({expression})"),
        };
        let mut program = Program::new(module).limits(Limits {
            heap_bytes: scenario.heap_bytes,
            // The limits are on, and far enough away for a debug build on a busy machine.
            wall_time: Duration::from_secs(60),
            cpu_time: Duration::from_secs(60),
            ..Limits::default()
        });
        if let Some(snapshot) = &self.snapshot {
            program = program.snapshot(snapshot);
        }
        for (name, bytes) in &self.shared {
            program = program.shared_bytes(name.as_str(), bytes);
        }
        program
    }

    fn run(&mut self, program: &Program) -> Option<String> {
        let (end, ended) = mpsc::channel();
        drop(isotape_core::start(program.clone(), End(end)).expect("the program can start"));
        let body = ended.recv().expect("every run has an end");
        // The end comes before the isolate goes, and that counts too.
        ended.recv().expect_err("a run has one end");
        json(&body)
    }
}

/// Takes the state from the message `ended` and hands it back in, as the service does.
fn prepare(source: &str) -> Snapshot {
    let (end, ended) = mpsc::channel();
    drop(isotape_core::prepare(Setup::new(source), End(end)).expect("the setup can start"));
    let body = ended.recv().expect("every setup has an end");
    let [6, rest @ ..] = &body[..] else {
        panic!("the setup failed: {}", body.escape_ascii());
    };
    let (length, rest) = varint(rest);
    // SAFETY: `prepare` has just stored it, in this process.
    let snapshot = unsafe { Snapshot::from_state(Arc::new(rest[..length].to_vec())) };
    snapshot.expect("the state is of this build")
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
