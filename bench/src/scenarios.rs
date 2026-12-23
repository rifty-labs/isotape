//! What is measured. A scenario is plain data: it goes to every engine as one line of JSON, so
//! an engine may be written in any language.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Serialize, Deserialize)]
pub struct Scenario {
    /// A short name for the command line.
    pub id: String,
    /// The line a reader sees.
    pub title: String,
    pub measure: Measure,
    /// Trusted source. The engine runs it once, keeps the state as a startup snapshot, and
    /// starts every program from it.
    pub snapshot: Option<String>,
    /// The program calls `performance.now()`: milliseconds on a clock that never goes back.
    pub has_clock: bool,
    pub shared_bytes: Option<SharedBytes>,
    /// The JavaScript heap a program may use.
    pub heap_bytes: usize,
    pub program: Program,
}

/// The text of an ES module, the same for every engine, so that V8 does the same work in each. Its
/// default export is the result as a string of JSON, or `undefined`, which counts as `null`. With
/// [`SharedBytes`] it is a function that takes an array of them and returns that string. The
/// engine compares every result, outside the measured time. The source and the JSON are ASCII, so
/// that no engine needs more than one way to write or read them.
#[derive(Clone, Serialize, Deserialize)]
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
    /// The time of one operation among `count` in a run: a run of the program less a run of
    /// `without`, the same program that does none, divided by `count`.
    PerOperation { count: u32, without: Program },
    /// From starting the engine's process to holding the result of its first run.
    NewProcess,
}

/// The same `len` bytes, each of them 1, as often as a program wants them. Each time they are a
/// `Uint8Array` of its own that the program may write to.
#[derive(Clone, Serialize, Deserialize)]
pub struct SharedBytes {
    pub len: usize,
}

const NATIVE_CALLS: u32 = 100_000;
const SHARED_ARRAYS: u32 = 64;
/// Small enough that all arrays together stay under the 64 MiB of buffers at which V8 begins to
/// collect garbage because of them. The time to map does not depend on it.
const SHARED_BYTES: usize = 512 * 1024;

pub fn all() -> Vec<Scenario> {
    let run = |id: &str, title: &str, source: &str, result: &str| Scenario {
        id: id.into(),
        title: title.into(),
        measure: Measure::Run,
        snapshot: None,
        has_clock: false,
        shared_bytes: None,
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
    let read = |shared: u32| Program {
        source: "export default (shared) => \
                 JSON.stringify(shared.reduce((sum, bytes) => sum + bytes[0], 0))"
            .into(),
        result: shared.into(),
        shared,
    };

    vec![
        run("empty", "fresh isolate, empty program", "", "null"),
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
    ]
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
