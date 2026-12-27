//! What is measured. A scenario is plain data: it goes to every engine as one line of JSON, so
//! an engine may be written in any language.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `bench/compare` writes it as JSON, so a field that is not there or not known is an error. For an `Option` serde
/// takes `None` where nothing stands, unless it is told how to read it.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    /// A short name for the command line.
    pub id: String,
    /// The line a reader sees.
    pub title: String,
    pub measure: Measure,
    /// Trusted source. The engine runs it once, keeps the state as a startup snapshot, and
    /// starts every program from it.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub snapshot: Option<String>,
    /// The program calls `performance.now()`: milliseconds on a clock that never goes back.
    pub has_clock: bool,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub shared_bytes: Option<SharedBytes>,
    /// The program is a function that is called with nothing and with an object of host functions, and gives a promise of
    /// its result. The one host function there is, `nothing`, does nothing, and the program waits for its answer.
    pub calls_host: bool,
    /// Every run is one of the same text, and the engine may start from what V8 compiled in the runs before. If
    /// not, V8 compiles the text in each run, as in the first of a program.
    pub is_known: bool,
    /// The JavaScript heap a program may use.
    pub heap_bytes: usize,
    pub program: Program,
}

/// The text of an ES module, the same for every engine, so that V8 does the same work in each. Its
/// default export is the result as a string of JSON, or `undefined`, which counts as `null`. With
/// [`SharedBytes`] it is a function that takes an array of them and returns that string, and so it is if it
/// [calls the host](Scenario::calls_host). The
/// engine compares every result, outside the measured time. The source and the JSON are ASCII, so
/// that no engine needs more than one way to write or read them.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Program {
    pub source: String,
    pub result: Value,
    /// How many [`SharedBytes`] it is called with.
    pub shared: u32,
}

/// How one sample is taken.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Measure {
    /// One run in an engine that has run before: from handing over the program to holding its
    /// result, with the isolate made, and gone again.
    Run,
    /// The same after a [`PAUSE`], in which an engine may make the isolate for it. The harness waits, not the engine.
    RunAfterPause,
    /// The time of one operation among `count` in a run: a run of the program less a run of
    /// `without`, the same program that does none, divided by `count`. Each of the two comes after a [`PAUSE`], so that
    /// both or none find an isolate ready.
    PerOperation { count: u32, without: Program },
    /// From starting the engine's process to holding the result of its first run.
    NewProcess,
    /// The first run of a tenant, right after the first one of another. isotape starts a process for it. An engine that knows
    /// no tenants does the same as in [`Run`](Self::Run).
    NewTenant,
    /// The same when isotape has the process for it ready, after a [`PAUSE`]. An engine that knows no tenants does the same as in
    /// [`RunAfterPause`](Self::RunAfterPause).
    NewTenantAfterPause,
}

impl Measure {
    /// Whether there is a [`PAUSE`] before each run that counts.
    pub fn has_pauses(&self) -> bool {
        matches!(
            self,
            Self::RunAfterPause | Self::PerOperation { .. } | Self::NewTenantAfterPause
        )
    }
}

/// Long enough for what an engine still does when a run has ended: taking its isolate down, and making the next one.
pub const PAUSE: Duration = Duration::from_millis(10);

/// Stored once per process, `len` bytes for each `Uint8Array` a program finds: those of the first are
/// all 1, of the second 2, and so on. The program may write to them, and no other run sees that.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedBytes {
    pub len: usize,
}

impl Scenario {
    /// What `store` makes of the bytes for each array of the program.
    pub fn each_shared<T>(&self, store: impl Fn(&[u8]) -> T) -> Vec<T> {
        let Some(SharedBytes { len }) = self.shared_bytes else {
            return Vec::new();
        };
        let value = |nth| u8::try_from(nth).expect("no scenario has more");
        (1..=self.program.shared)
            .map(|nth| store(&vec![value(nth); len]))
            .collect()
    }
}

const NATIVE_CALLS: u32 = 100_000;
/// So many that what a run differs from the next by, mostly in making its heap, is little for each.
const HOST_CALLS: u32 = 10_000;
/// Arrays of 1000 numbers, 8 bytes each with and without pointer compression: about 80 MiB. V8 has them on a few hundred
/// pages, like what most programs keep, and not each on a page of its own.
const KEPT_ARRAYS: u32 = 10_500;
const SHARED_ARRAYS: u32 = 64;
/// Small enough that all arrays together stay under the 64 MiB of buffers at which V8 with its default
/// flags begins to collect garbage because of them. The time to map does not depend on it.
const SHARED_BYTES: usize = 512 * 1024;

/// Those measured by default.
pub fn all() -> Vec<Scenario> {
    every()
        .into_iter()
        .filter(|one| !is_on_request(one))
        .collect()
}

/// Measured by name with `only` or `try`. The default run would take far longer with them.
pub fn is_on_request(scenario: &Scenario) -> bool {
    scenario.calls_host
}

/// Those on request too.
pub fn every() -> Vec<Scenario> {
    let run = |id: &str, title: &str, source: &str, result: &str| Scenario {
        id: id.into(),
        title: title.into(),
        measure: Measure::Run,
        snapshot: None,
        has_clock: false,
        shared_bytes: None,
        calls_host: false,
        is_known: false,
        heap_bytes: 128 * 1024 * 1024,
        program: program(source, result),
    };
    let function = format!(
        "({})({})",
        include_str!("../scenarios/price-order.js"),
        include_str!("../scenarios/order.json"),
    );
    let calls = |count: u32| {
        format!(
            "(() => {{
               let last = 0, back = 0;
               for (let i = 0; i < {count}; i++) {{
                 const now = performance.now();
                 if (now < last) back++;
                 last = now;
               }}
               return [last > 0, back];
             }})()"
        )
    };
    // The sum is another one if an engine makes one array serve for several.
    let read = |shared: u32| Program {
        source: "export default (shared) => \
                 JSON.stringify(shared.reduce((sum, bytes) => sum + bytes[0], 0))"
            .into(),
        result: (1..=shared).sum::<u32>().into(),
        shared,
    };

    let host_calls = |id: &str, title: &str, kept: u32| {
        let calls = |count: u32| Program {
            source: format!(
                "export default async (_, host) => {{
                   const numbers = new Array(1000).fill(0.5), kept = [];
                   for (let i = 0; i < {kept}; i++) kept.push(numbers.slice());
                   let answers = 0;
                   for (let i = 0; i < {count}; i++) {{
                     if (await host.nothing() === undefined) answers++;
                   }}
                   return JSON.stringify([kept.length, answers]);
                 }}"
            ),
            result: vec![kept, count].into(),
            shared: 0,
        };
        Scenario {
            calls_host: true,
            measure: Measure::PerOperation {
                count: HOST_CALLS,
                without: calls(0),
            },
            program: calls(HOST_CALLS),
            ..run(id, title, "", "null")
        }
    };

    let mut all = vec![
        run("empty", "fresh isolate, empty program", "", "null"),
        after_pause(run(
            "empty-after-pause",
            "fresh isolate, empty program",
            "",
            "null",
        )),
        Scenario {
            snapshot: Some(include_str!("../scenarios/runtime.js").into()),
            ..run(
                "snapshot",
                "fresh isolate from a startup snapshot, program reads one global",
                "runtime.check",
                "3421780262",
            )
        },
        run(
            "function",
            "small customer function on an input",
            &function,
            include_str!("../scenarios/price-order.result.json"),
        ),
        after_pause(run(
            "function-after-pause",
            "small customer function on an input",
            &function,
            include_str!("../scenarios/price-order.result.json"),
        )),
        after_pause(Scenario {
            snapshot: Some(include_str!("../scenarios/runtime.js").into()),
            shared_bytes: Some(SharedBytes { len: SHARED_BYTES }),
            program: Program {
                source: include_str!("../scenarios/agent-turn.js").into(),
                // The prepared log entry, then CRC-32 of 64 ones and 64 twos, in order.
                result: serde_json::json!({ "log": ["AQID", 198011567, 2299359236_u32], "mark": 0 }),
                shared: 2,
            },
            ..run(
                "agent-turn-after-pause",
                "one agent turn, new program with prepared helpers and two shared inputs",
                "",
                "null",
            )
        }),
        Scenario {
            is_known: true,
            ..run(
                "function-again",
                "the same function, called many times before",
                &function,
                include_str!("../scenarios/price-order.result.json"),
            )
        },
        run(
            "hot-functions",
            "program that runs until V8 compiles its hot functions",
            include_str!("../scenarios/sales-report.js"),
            include_str!("../scenarios/sales-report.result.json"),
        ),
        Scenario {
            has_clock: true,
            measure: Measure::PerOperation {
                count: NATIVE_CALLS,
                without: program(&calls(0), "[false, 0]"),
            },
            ..run(
                "native-call",
                "one call into a native operation (the clock)",
                &calls(NATIVE_CALLS),
                "[true, 0]",
            )
        },
        Scenario {
            shared_bytes: Some(SharedBytes { len: SHARED_BYTES }),
            measure: Measure::PerOperation {
                count: SHARED_ARRAYS,
                without: read(0),
            },
            program: read(SHARED_ARRAYS),
            ..run(
                "shared-bytes",
                "512 KiB of shared bytes made visible, one byte read",
                "",
                "null",
            )
        },
        Scenario {
            measure: Measure::NewProcess,
            ..run("first-run", "first run in a new process", "1 + 1", "2")
        },
        Scenario {
            measure: Measure::NewTenant,
            ..run(
                "new-tenant",
                "first run of a new tenant, right after that of another",
                "1 + 1",
                "2",
            )
        },
        Scenario {
            measure: Measure::NewTenantAfterPause,
            ..run(
                "new-tenant-ready",
                "first run of a new tenant, a while after that of another",
                "1 + 1",
                "2",
            )
        },
        host_calls(
            "host-call",
            "waiting for a host function that does nothing",
            0,
        ),
        host_calls(
            "host-call-full-heap",
            "the same with about 80 MiB kept on the heap",
            KEPT_ARRAYS,
        ),
    ];
    for scenario in &mut all {
        scenario.title += &who_is_ready(scenario);
    }
    all
}

fn after_pause(run: Scenario) -> Scenario {
    Scenario {
        measure: Measure::RunAfterPause,
        ..run
    }
}

/// Who has an isolate ready when a run comes. isotape's worker makes one ahead, and the table is read without the README.
fn who_is_ready(scenario: &Scenario) -> String {
    match scenario.measure {
        Measure::RunAfterPause | Measure::PerOperation { .. } => format!(
            "; before each run a pause of {} ms, in which \"to its result\" and \"from Node\" make their isolate",
            PAUSE.as_millis()
        ),
        // It makes none before the first run.
        Measure::NewProcess => String::new(),
        Measure::NewTenant => "; \"from Node\" starts a process for it, all others only make an isolate".into(),
        Measure::NewTenantAfterPause => {
            "; \"from Node\" has a process ready for it, and \"to its result\" an isolate".into()
        }
        Measure::Run => "; \"from Node\" finds its isolate ready in some runs, so its overhead can come out too small".into(),
    }
}

/// Of an expression. An empty one stands for a program that does nothing.
fn program(expression: &str, result: &str) -> Program {
    Program {
        source: match expression {
            "" => "export default undefined".into(),
            _ => format!("export default JSON.stringify({expression})"),
        },
        result: serde_json::from_str(result).expect("the results above are JSON"),
        shared: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Reusing compiled code or skipping the pause would give the same answer.
    #[test]
    fn each_agent_turn_compiles_a_new_program_after_a_pause() {
        let turn = all()
            .into_iter()
            .find(|one| one.id == "agent-turn-after-pause")
            .unwrap();
        assert!(!turn.is_known);
        assert!(matches!(turn.measure, Measure::RunAfterPause));
    }

    #[test]
    fn a_scenario_is_read_with_all_of_its_fields_and_no_others() {
        for scenario in every() {
            let whole = serde_json::to_value(&scenario).unwrap();
            assert!(serde_json::from_value::<Scenario>(whole.clone()).is_ok());
            for field in whole.as_object().unwrap().keys() {
                let mut less = whole.clone();
                less.as_object_mut().unwrap().remove(field);
                let read = serde_json::from_value::<Scenario>(less);
                assert!(read.is_err(), "read without {field}");
            }
            let mut more = whole;
            more["new"] = Value::Null;
            assert!(serde_json::from_value::<Scenario>(more).is_err());
        }
    }
}
