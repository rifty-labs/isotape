//! isotape's core, called from Rust as a consumer would.

use std::time::Duration;

use isotape_core::{Limits, Outcome, Program, SharedBytes, Snapshot, Worker};

use super::Side;
use crate::scenarios::Scenario;

pub struct IsotapeCore {
    worker: Worker,
    snapshot: Option<Snapshot>,
    shared: Vec<(String, SharedBytes)>,
}

impl Side for IsotapeCore {
    const FLAGS: &'static [&'static str] = isotape_core::V8_FLAGS;

    type Program = Program;

    fn start(scenario: &Scenario) -> Self {
        let snapshot = scenario
            .snapshot
            .as_ref()
            .map(|source| Snapshot::build(source).expect("the snapshot can be built"));
        let shared = scenario.shared_bytes.as_ref().map(|shared| {
            let bytes = SharedBytes::new(&vec![1; shared.len]).expect("the bytes can be shared");
            let names = 0..shared.names;
            names.map(|n| (format!("b{n}"), bytes.clone())).collect()
        });
        Self {
            worker: Worker::new(),
            snapshot,
            shared: shared.unwrap_or_default(),
        }
    }

    fn program(&self, scenario: &Scenario, source: &str) -> Program {
        let mut program = Program::new(source).limits(Limits {
            heap_bytes: scenario.heap_bytes,
            // The limit is on, and far enough away for a debug build on a busy machine.
            wall_time: Duration::from_secs(60),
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
        let report = self.worker.run(program).expect("the program can start");
        match report.outcome {
            Outcome::Value(json) => json,
            other => panic!("the program did not finish: {other:?}"),
        }
    }
}
