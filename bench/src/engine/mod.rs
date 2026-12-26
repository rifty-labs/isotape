//! The measured process: one side, one scenario. It reads the scenario as the first line of
//! stdin and then one command per line, and answers each with one line of JSON:
//!
//! - a number `n`: runs the program `n` times and gives the nanoseconds of each run;
//! - `without n`: the same with the other program of [`Measure::PerOperation`];
//! - `identity`: says which V8 this process runs;
//! - `ended`: says when the time of the last run ended, on [the clock of the system](crate::sys::now). What came
//!   after it, such as taking the isolate down and this answer, is no part of a first run.
//!
//! `client.ts` is one of its own: isotape as a service uses it, from Node. It times a first run itself and has no
//! `ended`.

mod bare;
mod isotape_core;

pub use isotape_core::{End, Said, prepare};

use std::hint::black_box;
use std::io::{self, BufRead, Write};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::scenarios::{Measure, Program, Scenario};
use crate::sys;

/// One way to run programs.
trait Side: Sized {
    /// What it starts V8 with.
    const FLAGS: &'static [&'static str];

    type Program;

    /// Everything a consumer does once, not per run. Nothing here is measured, except in the
    /// scenario of a new process.
    fn start(scenario: &Scenario) -> Self;

    fn program(&self, scenario: &Scenario, program: &Program) -> Self::Program;

    /// The measured part. The isolate of this run is gone when it returns the result as JSON, `None` for
    /// `undefined`. If the time of the side ends sooner, it gives that moment of [`sys::now`], too.
    fn run(&mut self, program: &Self::Program) -> (Option<String>, Option<Duration>);
}

/// Which V8 a process runs, asked of V8 itself.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub version: String,
    /// The flags the engine has set. Two engines that say the same must have the same
    /// `cache_tag`.
    pub flags: Vec<String>,
    /// What V8 stamps a code cache with. It changes with the version, with pointer
    /// compression and with most flags, but not with all.
    pub cache_tag: u32,
    /// What V8 grants when asked for a heap of 16 GiB: about 4 GiB with pointer compression.
    #[serde(rename = "heap_ceiling_bytes")]
    pub heap_ceiling: usize,
}

pub fn serve(side: &str) -> Result<(), String> {
    match side {
        "bare" => serve_as::<bare::Bare>(),
        "bare-result" => serve_as::<bare::UntilResult>(),
        "bare-default-flags" => serve_as::<bare::DefaultFlags>(),
        "isotape-core" => serve_as::<isotape_core::IsotapeCore>(),
        _ => Err(format!("there is no engine {side}")),
    }
}

fn serve_as<S: Side>() -> Result<(), String> {
    let broken = |error: io::Error| format!("the driver is gone: {error}");
    let mut lines = io::stdin().lock().lines();
    let first = lines
        .next()
        .ok_or("no scenario on stdin")?
        .map_err(broken)?;
    let scenario: Scenario = serde_json::from_str(&first).map_err(|error| error.to_string())?;

    let mut side = S::start(&scenario);
    let mut sampler = Sampler::new(&side, &scenario);
    for line in lines {
        let line = line.map_err(broken)?;
        let answer = if line == "identity" {
            serde_json::to_string(&identity(S::FLAGS))
        } else if line == "ended" {
            let ended = sampler.ended.ok_or("nothing has run yet")?;
            serde_json::to_string(&ended)
        } else {
            let (count, program) = match line.strip_prefix("without ") {
                Some(count) => (count, sampler.without.as_ref()),
                None => (line.as_str(), Some(&sampler.program)),
            };
            let (Ok(count), Some(program)) = (count.parse::<usize>(), program) else {
                return Err(format!("no command: {line}"));
            };
            let times: Vec<f64> = (0..count)
                .map(|_| time(&mut side, program, &mut sampler.ended))
                .collect();
            serde_json::to_string(&times)
        };
        let answer = answer.map_err(|error| error.to_string())?;
        writeln!(io::stdout(), "{answer}").map_err(broken)?;
    }
    Ok(())
}

struct Sampler<S: Side> {
    program: (S::Program, Value),
    without: Option<(S::Program, Value)>,
    /// When the time of the last run ended, by [`sys::now`].
    ended: Option<Duration>,
}

impl<S: Side> Sampler<S> {
    fn new(side: &S, scenario: &Scenario) -> Self {
        let make = |program: &Program| {
            let made = side.program(scenario, program);
            (made, program.result.clone())
        };
        Self {
            program: make(&scenario.program),
            without: match &scenario.measure {
                Measure::PerOperation { without, .. } => Some(make(without)),
                Measure::Run
                | Measure::RunAfterPause
                | Measure::NewProcess
                | Measure::NewTenant
                | Measure::NewTenantAfterPause => None,
            },
            ended: None,
        }
    }
}

/// Nanoseconds for one run. The result is checked after the clock has stopped, so neither side
/// can leave out work or fail unseen.
fn time<S: Side>(
    side: &mut S,
    (program, expected): &(S::Program, Value),
    last: &mut Option<Duration>,
) -> f64 {
    let started = sys::now();
    let (result, ended) = black_box(side.run(black_box(program)));
    let ended = ended.unwrap_or_else(sys::now);
    *last = Some(ended);
    let elapsed = ended - started;

    let value: Value = result.as_deref().map_or(Value::Null, |json| {
        serde_json::from_str(json).expect("a result is JSON")
    });
    assert_eq!(&value, expected, "the program gave another result");
    elapsed.as_nanos() as f64
}

/// The driver asks after a run, so the side has started V8 with its own flags by then.
fn identity(flags: &[&str]) -> Identity {
    let v8 = ::isotape_core::v8_identity();
    Identity {
        version: v8.version.into(),
        flags: flags.iter().map(|&flag| flag.into()).collect(),
        cache_tag: v8.cache_tag,
        heap_ceiling: v8.heap_ceiling_bytes,
    }
}
