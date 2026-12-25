//! What an isolate that is made ahead saves, and what it costs: isotape's core with and without it, under more and more
//! load. Apart from the scenarios, because there only one run is at work at a time.
//!
//! The times are never a valid result: nothing here looks at whether the machine is quiet. The counts are exact.

use std::path::Path;
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::Duration;

use isotape_core::{Counts, KeptText, Limits, Program, Text, counts, has_spare};
use serde::{Deserialize, Serialize};

use crate::engine::{End, Said, prepare};
use crate::machine::command;
use crate::scenarios;
use crate::stats::median;
use crate::sys;

/// Each is a process of its own, with and without in turns.
const LAUNCHES: usize = 5;
const WARM_UP: usize = 50;
const RUNS: usize = 400;

/// Their programs have to fit into one process.
const MOST_CALLERS: usize = 60;

#[derive(Clone, Copy)]
struct Load {
    title: &'static str,
    /// For each processor. 0 stands for a single one.
    callers_each: usize,
    /// Each caller waits before its next run until all of the last one is gone, and the spare isolate is there.
    pauses: bool,
}

const LOADS: [Load; 4] = [
    Load {
        title: "one caller, with a pause after each run",
        callers_each: 0,
        pauses: true,
    },
    Load {
        title: "one caller, one run right after the other",
        callers_each: 0,
        pauses: false,
    },
    Load {
        title: "a caller for each processor",
        callers_each: 1,
        pauses: false,
    },
    Load {
        title: "four callers for each processor, 60 at most",
        callers_each: 4,
        pauses: false,
    },
];

/// Of one process.
#[derive(Serialize, Deserialize)]
struct Measured {
    /// The median, from handing over the program to its result, in nanoseconds.
    to_result: f64,
    /// All runs together.
    runs_a_second: f64,
    /// Of 100 runs, those that had to make their isolate.
    made_on_the_way: f64,
    /// Isolates that were made ahead and went without a run, for 100 runs.
    dropped: f64,
}

pub fn report() -> Result<(), String> {
    let harness = std::env::current_exe().map_err(|error| error.to_string())?;
    let processors = thread::available_parallelism()
        .map_err(|error| error.to_string())?
        .get();
    let build = if cfg!(debug_assertions) {
        ", a debug build: use --release"
    } else {
        ""
    };
    println!("isolates made ahead, isotape-core with and without, {processors} processors{build}");
    println!("[NOT VALID] is behind every time: nobody looked whether the machine was quiet\n");
    for id in ["empty", "function", "snapshot"] {
        for load in LOADS {
            let callers = (processors * load.callers_each).clamp(1, MOST_CALLERS);
            let mut sides = [Vec::new(), Vec::new()];
            for launch in 0..LAUNCHES {
                for side in [launch % 2, 1 - launch % 2] {
                    sides[side].push(launch_one(&harness, id, side == 1, callers, load.pauses)?);
                }
            }
            let [without, with] = &sides;
            println!("  {id}: {}, {callers} at a time", load.title);
            for (name, side) in [("without", without), ("with", with)] {
                println!(
                    "    {name:<8} to the result {:>8.3} ms  {:>8.0} runs/s [NOT VALID]   of 100 runs {:>3.0} made \
                     their isolate, {:.0} made ahead for nothing",
                    of(side, |it| it.to_result) / 1e6,
                    of(side, |it| it.runs_a_second),
                    of(side, |it| it.made_on_the_way),
                    of(side, |it| it.dropped),
                );
            }
            println!(
                "    with/without: time {:.2}, runs/s {:.2} [NOT VALID]\n",
                of(with, |it| it.to_result) / of(without, |it| it.to_result),
                of(with, |it| it.runs_a_second) / of(without, |it| it.runs_a_second),
            );
        }
    }
    Ok(())
}

/// No times: with a pause after each run, every one finds its isolate, and none is made for nothing.
/// `harness`: this program as it was built last. The one that runs may have been replaced by that.
pub fn check(harness: &Path) -> Result<(), String> {
    for id in ["empty", "snapshot"] {
        let Measured {
            made_on_the_way,
            dropped,
            ..
        } = launch_one(harness, id, true, 1, true)?;
        if (made_on_the_way, dropped) != (0.0, 0.0) {
            return Err(format!(
                "{id}: of 100 runs {made_on_the_way} made their isolate, and {dropped} were made for nothing"
            ));
        }
    }
    Ok(())
}

fn of(side: &[Measured], what: fn(&Measured) -> f64) -> f64 {
    median(&side.iter().map(what).collect::<Vec<_>>())
}

fn launch_one(
    harness: &Path,
    id: &str,
    is_on: bool,
    callers: usize,
    pauses: bool,
) -> Result<Measured, String> {
    let on = if is_on { "with" } else { "without" };
    let pauses = if pauses { "pauses" } else { "none" };
    let output = command(harness)
        .args(["spare-engine", id, on, &callers.to_string(), pauses])
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "a measured process ended with {}: {said}",
            output.status
        ));
    }
    serde_json::from_slice(&output.stdout).map_err(|error| error.to_string())
}

/// The measured process.
pub fn serve(id: &str, on: &str, callers: &str, pauses: &str) -> Result<(), String> {
    #[cfg(not(feature = "ptrcomp"))]
    isotape_core::allow_uncounted_malloc();
    let scenario = scenarios::all().into_iter().find(|one| one.id == id);
    let scenario = scenario.ok_or("no such scenario")?;
    let text = Text::from(scenario.program.source.as_str());
    let snapshot = scenario.snapshot.as_deref().map(prepare);
    let callers: usize = callers.parse().map_err(|_| "no number of callers")?;
    let pauses = pauses == "pauses";
    if on == "with" {
        isotape_core::keep_a_spare(|_| std::process::abort());
    }
    let program = || {
        // Each has the text for itself, so no run leaves the next what V8 compiled.
        let program = Program::new(KeptText::from(text.clone())).limits(Limits {
            // So that all callers fit into one process.
            heap_bytes: Limits::MIN_HEAP_BYTES,
            wall_time: Duration::from_secs(60),
            cpu_time: Duration::from_secs(60),
            ..Limits::default()
        });
        match &snapshot {
            Some(snapshot) => program.snapshot(snapshot),
            None => program,
        }
    };
    let one = || {
        let (end, ended) = mpsc::channel();
        let program = program();
        let started = sys::now();
        drop(isotape_core::start(program, End(end)).expect("the program can start"));
        let Ok(Said::Ended(body)) = ended.recv() else {
            panic!("the program calls nothing, and every run has an end");
        };
        let took = sys::now() - started;
        assert_eq!(
            body[0],
            0,
            "the program did not finish: {}",
            body.escape_ascii()
        );
        if pauses {
            ended.recv().expect_err("a run has one end");
            has_spare();
        }
        took.as_nanos() as f64
    };
    let begin = Arc::new(Barrier::new(callers + 1));
    let (times, before, started) = thread::scope(|threads| {
        let calling: Vec<_> = (0..callers)
            .map(|_| {
                threads.spawn(|| {
                    (0..WARM_UP).for_each(|_| _ = one());
                    begin.wait();
                    begin.wait();
                    (0..RUNS).map(|_| one()).collect::<Vec<_>>()
                })
            })
            .collect();
        begin.wait();
        let before = counts();
        let started = sys::now();
        begin.wait();
        let times = calling
            .into_iter()
            .flat_map(|caller| caller.join().expect("it called"));
        (times.collect::<Vec<_>>(), before, started)
    });
    let took = sys::now() - started;
    has_spare();
    let after = counts();
    // Each has one context. The isolates that only make V8 give back memory have none.
    let on_the_way = |counts: Counts| counts.contexts - counts.contexts_ahead;
    let runs = times.len() as f64;
    let measured = Measured {
        to_result: median(&times),
        runs_a_second: runs / took.as_secs_f64(),
        made_on_the_way: f64::from(on_the_way(after) - on_the_way(before)) * 100.0 / runs,
        dropped: f64::from(after.spares_dropped - before.spares_dropped) * 100.0 / runs,
    };
    println!(
        "{}",
        serde_json::to_string(&measured).map_err(|error| error.to_string())?
    );
    Ok(())
}
