//! THROWAWAY, never merged: what each protection costs. The same scenarios with one of them switched off at a time, see
//! `isotape_core::without`, next to isotape as it is. All sides take turns in the same minute on the same machine.
//!
//! It runs on any machine and never gives a valid result: how busy the machine was stands beside the figures.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::thread;
use std::time::Duration;

use serde::Serialize;

use crate::driver::{CLIENT, Engine, verify};
use crate::machine::{Load, Others, ask, ask_all};
use crate::programs::Programs;
use crate::scenarios::{self, Measure, Program, Scenario};
use crate::stats::{Comparison, median};
use crate::{BUILDS, build, sys};

const LAUNCHES: usize = 12;
const WARM_UP: usize = 30;
/// Each is all sides forwards and then all backwards, and begins with another side.
const ROUNDS: usize = 6;
const PER_TURN: usize = 10;
/// Programs that wait at the same time in one process.
const WAITING: usize = 32;
/// After which nothing goes on in an idle worker that this would see.
const SETTLED: Duration = Duration::from_millis(1500);

#[derive(Clone)]
struct Side {
    name: String,
    engine: &'static str,
    settings: Vec<(&'static str, String)>,
    /// What it is compared with.
    base: usize,
    /// In the table of memory.
    has_memory: bool,
}

fn sides() -> Vec<Side> {
    let mut sides = Vec::new();
    let mut add = |name: &str, engine, settings: &[(&'static str, &str)], base, has_memory| {
        sides.push(Side {
            name: name.into(),
            engine,
            settings: settings
                .iter()
                .map(|&(name, value)| (name, value.into()))
                .collect(),
            base,
            has_memory,
        });
        sides.len() - 1
    };
    const WITHOUT: &str = "ISOTAPE_WITHOUT";
    let unpatched = |name| std::env::var(name).ok();

    let core = add("isotape-core, as it is", "isotape-core", &[], 0, false);
    add("the same again", "isotape-core", &[], core, false);
    for (name, variable) in [
        ("unpatched main", "PRICE_UNPATCHED_HARNESS"),
        ("unpatched main before #219", "PRICE_BEFORE_HARNESS"),
    ] {
        if let Some(harness) = unpatched(variable) {
            add(
                name,
                "isotape-core",
                &[("BENCH_HARNESS", &harness)],
                core,
                false,
            );
        }
    }
    for (name, parts) in [
        ("without malloc's count", "malloc"),
        ("without heap shares", "heap"),
        ("without the count of pages", "pages"),
        ("without the count of machine code", "code"),
        ("without all counts of memory", "malloc,heap,pages,code"),
        ("without JSON/WebAssembly wrappers", "wrappers"),
        ("without the watchdog", "watchdog"),
        (
            "without all of these",
            "malloc,heap,pages,code,wrappers,watchdog",
        ),
    ] {
        add(name, "isotape-core", &[(WITHOUT, parts)], core, false);
    }
    let bare = add("bare V8, isotape's flags", "bare", &[], core, false);
    add(
        "bare V8, default flags",
        "bare-default-flags",
        &[],
        bare,
        false,
    );
    add(
        "bare V8, one isolate for all runs",
        "bare-one-isolate",
        &[],
        bare,
        false,
    );

    let node = add("isotape from Node, as it is", CLIENT, &[], 0, true);
    let workers = [
        ("unpatched main", unpatched("PRICE_UNPATCHED_WORKER")),
        (
            "unpatched main before #219",
            unpatched("PRICE_BEFORE_WORKER"),
        ),
    ];
    sides_base(&mut add, node, workers);
    add("bare V8 to its result", "bare-result", &[], node, false);
    add(
        "isotape-core for the same run",
        "isotape-core",
        &[],
        node,
        false,
    );
    sides[node].base = node;
    // All protections show there, and it is half the time.
    if std::env::var_os("PRICE_FROM_NODE").is_some() {
        sides.drain(..node);
        for side in &mut sides {
            side.base = 0;
        }
    }
    match std::env::var("PRICE_SIDES") {
        Ok(wanted) => only(&sides, &wanted.split(',').collect::<Vec<_>>()),
        Err(_) => sides,
    }
}

/// Those with one of these words in the name, and what they are compared with.
fn only(sides: &[Side], wanted: &[&str]) -> Vec<Side> {
    let has = |at: usize| wanted.iter().any(|word| sides[at].name.contains(word));
    let kept: Vec<usize> = (0..sides.len())
        .filter(|&at| {
            has(at) || (0..sides.len()).any(|other| has(other) && sides[other].base == at)
        })
        .collect();
    kept.iter()
        .map(|&at| Side {
            base: (kept.iter().position(|&other| other == sides[at].base))
                .expect("name what this is compared with too"),
            ..sides[at].clone()
        })
        .collect()
}

fn sides_base(
    add: &mut impl FnMut(&str, &'static str, &[(&'static str, &str)], usize, bool) -> usize,
    node: usize,
    workers: [(&str, Option<String>); 2],
) {
    const WITHOUT: &str = "ISOTAPE_WITHOUT";
    add("the same again", CLIENT, &[], node, true);
    for (name, worker) in workers {
        if let Some(worker) = worker {
            add(name, CLIENT, &[("BENCH_WORKER", &worker)], node, true);
        }
    }
    for (name, parts) in [
        ("without the lock on system calls", "lock"),
        ("without the proof of the lock", "checker"),
        (
            "without the proof of the lock and malloc's count",
            "checker,malloc",
        ),
        ("without malloc's count", "malloc"),
        ("without heap shares", "heap"),
        ("without the count of pages", "pages"),
        ("without the count of machine code", "code"),
        ("without JSON/WebAssembly wrappers", "wrappers"),
        ("without the watchdog", "watchdog"),
        ("without looks at the processes", "looks"),
        ("without the bound on the process", "bound"),
        (
            "without all of these",
            "lock,malloc,heap,pages,code,wrappers,watchdog,looks,bound",
        ),
    ] {
        add(name, CLIENT, &[(WITHOUT, parts)], node, true);
    }
    let shared = r#"{"placement":"shared-process"}"#;
    add(
        "shared-process",
        CLIENT,
        &[("BENCH_POOL", shared)],
        node,
        true,
    );
}

/// Those of the result, and some that do little but what one of the protections looks at.
fn programs() -> Vec<Scenario> {
    let every = scenarios::every();
    let like = every
        .iter()
        .find(|one| one.id == "empty")
        .expect("it is there")
        .clone();
    let mut all: Vec<Scenario> = every
        .into_iter()
        .filter(|one| one.id != "host-call-full-heap")
        .collect();
    let program = |body: String, count: u32| Program {
        source: format!(
            "let done = 0;\nfor (let i = 0; i < {count}; i++) {{ {body}; done++; }}\n\
             export default JSON.stringify(done)"
        ),
        result: count.into(),
        shared: 0,
    };
    let mut add = |id: &str, title: &str, count: u32, body: &str| {
        all.push(Scenario {
            id: id.into(),
            title: title.into(),
            measure: Measure::PerOperation {
                count,
                without: program(body.into(), 0),
            },
            program: program(body.into(), count),
            ..like.clone()
        });
    };
    add(
        "json-call",
        "one JSON.parse and one JSON.stringify of {\"a\":1}",
        100_000,
        "JSON.stringify(JSON.parse('{\"a\":1}'))",
    );
    add(
        "buffer",
        "one new Uint8Array(4096)",
        10_000,
        "new Uint8Array(4096)[0] = 1",
    );
    add(
        "large-buffer",
        "one new Uint8Array(1 MiB)",
        200,
        "new Uint8Array(1 << 20)[0] = 1",
    );
    add(
        "intl",
        "one new Intl.NumberFormat, which works in malloc",
        500,
        "new Intl.NumberFormat('de-DE', { minimumFractionDigits: i % 5 }).format(i)",
    );
    add(
        "wasm",
        "one empty WebAssembly module, compiled and instantiated",
        100,
        "new WebAssembly.Instance(new WebAssembly.Module(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0])))",
    );
    add(
        "heap-page",
        "one array of 1000 numbers that stays, about 8 KB",
        7_000,
        "(globalThis.kept ??= []).push(new Array(1000).fill(0.5))",
    );
    all
}

#[derive(Serialize)]
struct Result_ {
    scenario: String,
    title: String,
    sides: Vec<Row>,
    others_at_most: Others,
    disturbed_launches: usize,
}

#[derive(Serialize)]
struct Row {
    name: String,
    base: usize,
    /// Nanoseconds, or bytes: the median of each launch.
    launches: Vec<f64>,
}

#[derive(Serialize)]
struct All {
    not_valid: &'static str,
    commit: String,
    started: String,
    platform: String,
    machine: crate::machine::Machine,
    node: String,
    launches: usize,
    load_before: Load,
    load_after: Load,
    results: Vec<Result_>,
}

pub fn report(ids: &[&str]) -> Result<(), String> {
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let v8 = &BUILDS[0];
    let programs = build(v8, v8.sha256(&platform)?)?;
    let started = ask("date", &["-u", "+%Y-%m-%dT%H:%M:%SZ"])?;
    let load_before = Load::now()?;
    let sides = sides();
    let is_wanted = |id: &str| ids.is_empty() || ids.contains(&id);
    // A trial of the harness itself.
    let launches = match std::env::var("PRICE_LAUNCHES") {
        Ok(text) => text.parse().map_err(|_| "PRICE_LAUNCHES is no number")?,
        Err(_) => LAUNCHES,
    };
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../target/bench")
        .join(format!(
            "price-{platform}-{}.json",
            started.replace(':', "")
        ));
    let mut all = All {
        not_valid: "a hint: this never checks that the machine is quiet, and the binary is patched",
        commit: ask("git", &["rev-parse", "HEAD"])?,
        started,
        platform,
        machine: sys::facts()?,
        node: crate::driver::node()?,
        launches,
        load_before,
        load_after: Load::now()?,
        results: Vec::new(),
    };
    // After each scenario: whoever ends this early keeps what is done.
    let write = |all: &mut All| -> Result<(), String> {
        all.load_after = Load::now()?;
        let json = serde_json::to_string_pretty(all).map_err(|error| error.to_string())?;
        std::fs::write(&file, json).map_err(|error| format!("cannot write: {error}"))
    };
    for scenario in crate::price::programs() {
        if is_wanted(&scenario.id) {
            let one = measure(&programs, &sides, &scenario, launches)?;
            print!("{}", table(&one, "ms", 1e6));
            all.results.push(one);
            write(&mut all)?;
        }
    }
    if is_wanted("memory") {
        for one in memory(&programs, &sides, launches.min(5))? {
            print!("{}", table(&one, "MiB", f64::from(1 << 20)));
            all.results.push(one);
        }
        write(&mut all)?;
    }
    println!(
        "load before {:.2}, others {}; after {:.2}, others {}",
        all.load_before.average,
        all.load_before.others,
        all.load_after.average,
        all.load_after.others
    );
    println!("wrote {}", file.display());
    Ok(())
}

fn start(programs: &Programs, side: &Side, scenario: &Scenario) -> Result<Engine, String> {
    let settings: Vec<(&str, &str)> = side
        .settings
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    Engine::start_with(programs, side.engine, scenario, &settings)
}

fn measure(
    programs: &Programs,
    sides: &[Side],
    scenario: &Scenario,
    launches: usize,
) -> Result<Result_, String> {
    eprintln!("measuring {}", scenario.id);
    let mut rows: Vec<Row> = rows(sides);
    let mut others_at_most = Others::default();
    let mut disturbed_launches = 0;
    let is_first = matches!(scenario.measure, Measure::NewProcess);
    for number in 0..launches {
        let before = sys::ticks()?;
        let mut engines = Vec::new();
        for side in sides {
            // An engine in this harness is the new process itself.
            if is_first && side.engine != CLIENT {
                engines.push(None);
                continue;
            }
            let mut engine = start(programs, side, scenario)?;
            engine.warm_up(if is_first { 1 } else { WARM_UP })?;
            engines.push(Some(engine));
        }
        let mut samples = vec![Vec::new(); sides.len()];
        for round in 0..ROUNDS {
            let forwards =
                (0..sides.len()).map(|place| (number * ROUNDS + round + place) % sides.len());
            for at in forwards.clone().chain(forwards.rev()) {
                match &mut engines[at] {
                    Some(engine) => {
                        let count = if is_first { 2 } else { PER_TURN + 1 };
                        samples[at].extend_from_slice(&engine.samples(count)?[1..]);
                    }
                    None => {
                        let started = sys::now();
                        let mut engine = start(programs, &sides[at], scenario)?;
                        samples[at].push(engine.first_run(started)?);
                        engine.finish()?;
                    }
                }
            }
        }
        for engine in engines.into_iter().flatten() {
            let mut engine = engine;
            verify(&engine.identity()?, true)?;
            engine.finish()?;
        }
        let others = sys::ticks()?.others_since(&before);
        others_at_most = others_at_most.or_worse(others);
        disturbed_launches += usize::from(others.is_too_much() || sys::heat()?.is_some());
        for (row, samples) in rows.iter_mut().zip(&samples) {
            row.launches.push(median(samples));
        }
    }
    Ok(Result_ {
        scenario: scenario.id.clone(),
        title: scenario.title.clone(),
        sides: rows,
        others_at_most,
        disturbed_launches,
    })
}

fn rows(sides: &[Side]) -> Vec<Row> {
    let row = |side: &Side| Row {
        name: side.name.clone(),
        base: side.base,
        launches: Vec::new(),
    };
    sides.iter().map(row).collect()
}

/// Of the worker of one tenant: after a run, and with many programs that wait in it.
fn memory(programs: &Programs, sides: &[Side], launches: usize) -> Result<Vec<Result_>, String> {
    eprintln!("measuring memory");
    let all = scenarios::every();
    let scenario = all
        .iter()
        .find(|one| one.id == "empty")
        .expect("it is there");
    // Their places change.
    let first = sides
        .iter()
        .position(|side| side.has_memory)
        .expect("some have");
    let mut sides: Vec<Side> = sides
        .iter()
        .filter(|side| side.has_memory)
        .cloned()
        .collect();
    for side in &mut sides {
        side.base -= first;
        let shared = side.name == "shared-process";
        let pool = format!(
            r#"{{"maxRuns":64,"maxRunsPerTenant":64,"keepReady":"nothing"{}}}"#,
            if shared {
                r#","placement":"shared-process""#
            } else {
                ""
            }
        );
        side.settings.retain(|(name, _)| *name != "BENCH_POOL");
        side.settings.push(("BENCH_POOL", pool));
    }
    let [mut idle, mut waiting] = [rows(&sides), rows(&sides)];
    for number in 0..launches {
        for place in 0..sides.len() {
            let at = (number + place) % sides.len();
            let mut engine = start(programs, &sides[at], scenario)?;
            engine.warm_up(5)?;
            let worker = worker_below(engine.id())?;
            thread::sleep(SETTLED);
            let before = sys::memory_of(worker)?;
            let count: usize = engine.ask(&format!("wait {WAITING}"))?;
            if count != WAITING {
                return Err("not all programs wait".into());
            }
            thread::sleep(SETTLED);
            let after = sys::memory_of(worker)?;
            idle[at].launches.push(before as f64);
            waiting[at]
                .launches
                .push((after as f64 - before as f64) / WAITING as f64);
        }
    }
    let result = |id: &str, title: &str, sides| Result_ {
        scenario: id.into(),
        title: title.into(),
        sides,
        others_at_most: Others::default(),
        disturbed_launches: 0,
    };
    Ok(vec![
        result("memory-idle", "an idle worker process after 5 runs", idle),
        result(
            "memory-waiting",
            "each of 32 programs that wait in one process",
            waiting,
        ),
    ])
}

/// The one worker that the starter of this Node has.
fn worker_below(node: u32) -> Result<u32, String> {
    let list = ask_all("ps", &["-axo", "pid=,ppid="])?;
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for line in list.lines() {
        let mut numbers = line.split_whitespace().filter_map(|text| text.parse().ok());
        if let (Some(process), Some(parent)) = (numbers.next(), numbers.next()) {
            children.entry(parent).or_default().push(process);
        }
    }
    let below = |process| children.get(&process).cloned().unwrap_or_default();
    let workers: Vec<u32> = below(node).into_iter().flat_map(below).collect();
    match workers[..] {
        [worker] => Ok(worker),
        _ => Err(format!("there is not one worker but {workers:?}")),
    }
}

fn table(result: &Result_, unit: &str, size: f64) -> String {
    // Small figures in the next smaller unit.
    let largest = result
        .sides
        .iter()
        .map(|side| median(&side.launches))
        .fold(0.0, f64::max);
    let (unit, size) = match (unit, largest / size) {
        ("ms", ..0.1) => ("µs", 1e3),
        _ => (unit, size),
    };
    let mut text = format!("\n{}: {}\n", result.scenario, result.title);
    if result.disturbed_launches > 0 {
        let _ = writeln!(
            text,
            "  others took {} at most; disturbed launches: {}",
            result.others_at_most, result.disturbed_launches
        );
    }
    for (at, side) in result.sides.iter().enumerate() {
        let value = median(&side.launches) / size;
        let _ = write!(text, "  {:<40} {value:>9.3} {unit}", side.name);
        if at != side.base {
            let base = &result.sides[side.base];
            // What the base takes more than this side.
            let found = Comparison::new(&side.launches, &base.launches);
            let part = found.overhead / median(&base.launches) * 100.0;
            let _ = write!(
                text,
                "   {:>+9.3} {unit} {part:>+6.1} % ± {:.3}{}",
                found.overhead / size,
                found.spread / size,
                if found.is_larger_than_spread() {
                    ""
                } else {
                    "   not measurable"
                }
            );
        }
        text.push('\n');
    }
    text
}
