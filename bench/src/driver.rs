//! Starts engines, gives them turns and collects their samples.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::engine::Identity;
use crate::machine::{ask, command};
use crate::programs::Programs;
use crate::scenarios::{Measure, PAUSE, Scenario};
use crate::stats::median;
use crate::sys;

/// One of the things that are compared.
#[derive(Clone, Copy)]
pub struct Side {
    /// For the reader.
    pub name: &'static str,
    pub engine: &'static str,
    /// The name of the baseline. Only the file needs a position in the list.
    pub base: Option<&'static str>,
}

impl Side {
    const fn against(self, name: &'static str, engine: &'static str) -> Self {
        Self {
            name,
            engine,
            base: Some(self.name),
        }
    }
}

const BARE: Side = Side {
    name: "bare V8",
    engine: "bare",
    base: None,
};
const RESULT: Side = Side {
    name: "bare V8 to its result",
    engine: "bare-result",
    base: None,
};
pub const DEFAULT_FLAGS: Side = BARE.against("bare V8, default flags", "bare-default-flags");
pub const BARE_AGAIN: Side = BARE.against("bare V8 again", BARE.engine);
pub const RESULT_AGAIN: Side = RESULT.against("bare V8 to its result again", RESULT.engine);

/// Each baseline runs twice in separate processes. Every scenario uses this same list, including
/// those that start a process for each sample. The order only sets who takes which turn.
pub const SIDES: &[Side] = &[
    BARE,
    BARE_AGAIN,
    BARE.against("isotape-core", "isotape-core"),
    DEFAULT_FLAGS,
    RESULT,
    RESULT_AGAIN,
    RESULT.against("isotape from Node", CLIENT),
];

/// The engine in `engine/client.ts`.
const CLIENT: &str = "client";

/// The oldest Node of the 24 line that isotape runs on, and the oldest one after that line, as in `node.ts` of the npm
/// package. A test of `packages/packaging` compares them.
const OLDEST_NODE: [&str; 2] = ["24.14.1", "25.8.2"];

fn is_too_old(node: &str) -> bool {
    let numbers = |version: &str| {
        let mut parts = version.split(['.', '-']).map(|part| part.parse().ok());
        Some([parts.next()??, parts.next()??, parts.next()??])
    };
    let [line, next] = OLDEST_NODE.map(numbers);
    let node: Option<[u32; 3]> = numbers(node.trim_start_matches('v'));
    let is_24 = matches!(node, Some([24, ..]));
    // Nothing is less than something: a version that nobody can read is too old.
    node < if is_24 { line } else { next }
}

/// The version of Node. Fails if isotape does not run on it, or if it is not built for the processor that the
/// harness is built for: a Mac translates the Intel build, which takes time, and the result would not show it.
pub fn node() -> Result<String, String> {
    let needed = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    };
    let [line, next] = OLDEST_NODE;
    let install = format!("install Node 24 from {line} on, or {next} or newer, for {needed}");
    let ask = |args: &[&str]| {
        ask("node", args).map_err(|error| {
            format!("{error}. The harness measures isotape from Node, too: {install}")
        })
    };
    let version = ask(&["--version"])?;
    if is_too_old(&version) {
        return Err(format!(
            "the Node in PATH is {version}, and isotape does not run on it: {install}, and put it first in PATH"
        ));
    }
    let processor = ask(&["-p", "process.arch"])?;
    if processor != needed {
        return Err(format!(
            "the Node in PATH is for {processor}, and isotape is measured on {needed}: {install}, and put it \
             first in PATH"
        ));
    }
    Ok(version)
}

/// How much is measured. The same for every side.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Plan {
    /// Times that all sides are started anew. Where a process lands in memory and on which
    /// processors moves its times more than one run differs from the next.
    pub launches: usize,
    /// Samples a new process takes before the first that counts. Not in
    /// [`Measure::NewProcess`].
    #[serde(rename = "warm_up_samples")]
    pub warm_up: usize,
    /// Samples that count per turn. One more is taken first and dropped: the turn before was
    /// another side's.
    #[serde(rename = "samples_per_turn")]
    pub per_turn: usize,
    /// The same for [`Measure::NewProcess`], where a sample is a process.
    pub processes_per_turn: usize,
}

pub struct Launch {
    /// The median of each side, in nanoseconds.
    pub medians: Vec<f64>,
    /// How many samples each median is of.
    pub samples: usize,
    /// The V8 of each side.
    pub identities: Vec<Identity>,
}

/// One launch: every side in processes of its own, one side at a time, in turns. The other
/// processes wait for their next command meanwhile. All of them are gone when this returns.
pub fn launch(
    programs: &Programs,
    scenario: &Scenario,
    plan: &Plan,
    number: usize,
) -> Result<Launch, String> {
    let mut samples = vec![Vec::new(); SIDES.len()];
    let mut identities: Vec<Option<Identity>> = vec![None; SIDES.len()];
    let turns = turns(SIDES.len(), number);

    if let Measure::NewProcess = scenario.measure {
        for side in turns {
            for sample in 0..=plan.processes_per_turn {
                let started = sys::now();
                let mut engine = Engine::start(programs, SIDES[side].engine, scenario)?;
                let elapsed = engine.first_run(started)?;
                let identity = engine.identity()?;
                engine.finish()?;
                if *identities[side].get_or_insert_with(|| identity.clone()) != identity {
                    return Err(format!("{} runs another V8 every time", SIDES[side].name));
                }
                if sample > 0 {
                    samples[side].push(elapsed);
                }
            }
        }
    } else {
        let mut engines: Vec<Option<Engine>> = SIDES.iter().map(|_| None).collect();
        for &side in &turns[..SIDES.len()] {
            let mut engine = Engine::start(programs, SIDES[side].engine, scenario)?;
            engine.warm_up(plan.warm_up)?;
            engines[side] = Some(engine);
        }
        let mut engines: Vec<Engine> = engines.into_iter().flatten().collect();
        for side in turns {
            let taken = engines[side].samples(plan.per_turn + 1)?;
            samples[side].extend_from_slice(&taken[1..]);
        }
        for (mut engine, identity) in engines.into_iter().zip(&mut identities) {
            *identity = Some(engine.identity()?);
            engine.finish()?;
        }
    }

    let identities: Vec<Identity> = identities.into_iter().flatten().collect();
    agree(&identities)?;
    Ok(Launch {
        medians: samples.iter().map(|samples| median(samples)).collect(),
        samples: samples[0].len(),
        identities,
    })
}

/// Fails if two sides do not run the same V8, or run it differently with the same flags.
pub fn agree(identities: &[Identity]) -> Result<(), String> {
    for (place, one) in identities.iter().enumerate() {
        for other in &identities[..place] {
            let same_v8 = one.version == other.version && one.heap_ceiling == other.heap_ceiling;
            if !same_v8 || (one.flags == other.flags && one.cache_tag != other.cache_tag) {
                return Err(format!(
                    "the sides do not run the same V8 as their flags say: {} and {}",
                    describe(other),
                    describe(one)
                ));
            }
        }
    }
    Ok(())
}

/// The order of the turns in one launch: every round once forwards and once backwards, so each
/// side is as often in each place, and as often before each other side as after it. Each
/// launch begins with another side.
fn turns(sides: usize, launch: usize) -> Vec<usize> {
    let mut turns = Vec::new();
    for round in 0..sides {
        let first = launch + round;
        let forwards = (0..sides).map(|place| (first + place) % sides);
        turns.extend(forwards.clone());
        turns.extend(forwards.rev());
    }
    turns
}

/// Fails if this is not the V8 that was asked for.
///
/// The `v8` crate keeps the archives of all feature sets in one file per target directory, so a
/// build can link another one than its features say. The heap ceiling tells them apart.
pub fn verify(identity: &Identity, pointer_compression: bool) -> Result<(), String> {
    const HALFWAY: usize = 8 * 1024 * 1024 * 1024;
    if (identity.heap_ceiling < HALFWAY) == pointer_compression {
        return Ok(());
    }
    Err(format!(
        "built {} pointer compression but linked with another V8: {}. Delete the target \
         directory of this build and try again",
        if pointer_compression {
            "with"
        } else {
            "without"
        },
        describe(identity)
    ))
}

fn describe(identity: &Identity) -> String {
    format!(
        "V8 {} with {}, cache tag {:08x}, {} MiB of heap granted when asked for 16384",
        identity.version,
        identity.flags.join(" "),
        identity.cache_tag,
        identity.heap_ceiling / (1024 * 1024)
    )
}

/// A running engine. See `engine/mod.rs` for what it understands.
pub struct Engine {
    name: String,
    measure: Measure,
    /// Which of the two programs of [`Measure::PerOperation`] goes first, in turns.
    without_first: bool,
    /// A service is up long before, so its engine says itself how long a first run took.
    times_first_run: bool,
    process: Child,
    commands: Option<ChildStdin>,
    answers: BufReader<ChildStdout>,
}

impl Engine {
    pub fn start(programs: &Programs, side: &str, scenario: &Scenario) -> Result<Self, String> {
        let mut process = match side {
            CLIENT => {
                let mut node = command("node");
                node.arg(concat!(env!("CARGO_MANIFEST_DIR"), "/src/engine/client.ts"));
                node.arg(programs.worker());
                // Where `node` above has asked it: some tools pick the version of Node by the directory.
                node.current_dir(env!("CARGO_MANIFEST_DIR"));
                node
            }
            _ => {
                let mut engine = command(programs.harness());
                engine.args(["engine", side]);
                engine
            }
        };
        let mut process = process
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| format!("cannot start the engine {side}: {error}"))?;
        let commands = process.stdin.take();
        let answers = process.stdout.take().expect("asked for a pipe above");
        let mut engine = Self {
            name: format!("{side} in {}", scenario.id),
            measure: scenario.measure.clone(),
            without_first: false,
            times_first_run: side == CLIENT,
            process,
            commands,
            answers: BufReader::new(answers),
        };
        let line = serde_json::to_string(scenario).map_err(|error| error.to_string())?;
        engine.send(&line)?;
        Ok(engine)
    }

    /// As many runs of each program as so many samples have, one right after the other.
    fn warm_up(&mut self, samples: usize) -> Result<(), String> {
        if let Measure::PerOperation { .. } = self.measure {
            self.runs("without ", samples)?;
        }
        self.runs("", samples).map(drop)
    }

    pub fn samples(&mut self, count: usize) -> Result<Vec<f64>, String> {
        if !self.measure.has_pauses() {
            return self.runs("", count);
        }
        (0..count).map(|_| self.sample_after_pauses()).collect()
    }

    fn sample_after_pauses(&mut self) -> Result<f64, String> {
        let Measure::PerOperation { count, .. } = self.measure else {
            return self.run_after_pause("");
        };
        self.without_first = !self.without_first;
        let (with, less) = if self.without_first {
            let less = self.run_after_pause("without ")?;
            (self.run_after_pause("")?, less)
        } else {
            let with = self.run_after_pause("")?;
            (with, self.run_after_pause("without ")?)
        };
        Ok((with - less) / f64::from(count))
    }

    /// Its process has nothing to do in the pause but to make an isolate, whatever engine it is.
    fn run_after_pause(&mut self, which: &str) -> Result<f64, String> {
        thread::sleep(PAUSE);
        Ok(self.runs(which, 1)?[0])
    }

    /// `which`: what stands before the number in the command, see `engine/mod.rs`.
    fn runs(&mut self, which: &str, count: usize) -> Result<Vec<f64>, String> {
        let times: Vec<f64> = self.ask(&format!("{which}{count}"))?;
        if times.len() == count {
            Ok(times)
        } else {
            Err(format!("{} gave a wrong number of times", self.name))
        }
    }

    /// The nanoseconds up to the end of the first run, since `started` of [`sys::now`]: just before this engine
    /// was.
    pub fn first_run(&mut self, started: Duration) -> Result<f64, String> {
        let taken = self.samples(1)?;
        if self.times_first_run {
            return Ok(taken[0]);
        }
        let ended: Duration = self.ask("ended")?;
        Ok((ended - started).as_nanos() as f64)
    }

    pub fn identity(&mut self) -> Result<Identity, String> {
        self.ask("identity")
    }

    /// Waits until the process is gone, so that it takes no time from the next one.
    pub fn finish(mut self) -> Result<(), String> {
        self.commands = None;
        match self.process.wait() {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(format!("{} ended with {status}", self.name)),
            Err(error) => Err(format!("lost {}: {error}", self.name)),
        }
    }

    fn ask<T: serde::de::DeserializeOwned>(&mut self, command: &str) -> Result<T, String> {
        self.send(command)?;
        let mut line = String::new();
        let read = self.answers.read_line(&mut line);
        if !matches!(read, Ok(1..)) {
            return Err(format!("{} ended without an answer", self.name));
        }
        serde_json::from_str(&line)
            .map_err(|error| format!("{} answered {line}: {error}", self.name))
    }

    fn send(&mut self, line: &str) -> Result<(), String> {
        let commands = self.commands.as_mut().expect("open until `finish`");
        commands
            .write_all(format!("{line}\n").as_bytes())
            .map_err(|error| format!("{} takes no commands: {error}", self.name))
    }
}

impl Drop for Engine {
    /// After an error the process may still be there.
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_side_has_a_better_place_in_the_order() {
        for launch in 0..5 {
            let turns = turns(4, launch);
            for side in 0..4 {
                for place in 0..4 {
                    let rounds = turns.chunks(4);
                    let count = rounds.filter(|round| round[place] == side).count();
                    assert_eq!(count, 2, "side {side} in place {place}");
                }
            }
        }
        let first = [0, 1, 2, 3].map(|launch| turns(4, launch)[0]);
        assert_eq!(first, [0, 1, 2, 3]);
    }

    #[test]
    fn each_baseline_has_two_separate_turns_in_every_round() {
        let turns = turns(SIDES.len(), 0);
        assert_eq!(turns.len(), 2 * SIDES.len() * SIDES.len());
        for side in 0..SIDES.len() {
            let count = turns.iter().filter(|&&i| i == side).count();
            assert_eq!(count * crate::FULL.per_turn, 140);
            assert_eq!(count * crate::FULL.processes_per_turn, 28);
        }
        for round in turns.chunks(SIDES.len()) {
            for (engine, baseline) in [
                ("bare", "bare V8"),
                ("bare-result", "bare V8 to its result"),
            ] {
                let pair = round
                    .iter()
                    .map(|&i| SIDES[i])
                    .filter(|s| s.engine == engine);
                let mut bases: Vec<_> = pair.map(|s| s.base).collect();
                bases.sort();
                assert_eq!(bases, [None, Some(baseline)]);
            }
        }
    }

    fn identity(flag: &str, cache_tag: u32, gib: usize) -> Identity {
        Identity {
            version: "1".into(),
            flags: vec![flag.into()],
            cache_tag,
            heap_ceiling: gib << 30,
        }
    }

    #[test]
    fn a_v8_other_than_the_one_asked_for_is_refused() {
        let granted = |gib| identity("--a", 1, gib);
        assert!(verify(&granted(4), true).is_ok());
        assert!(verify(&granted(16), false).is_ok());
        assert!(verify(&granted(16), true).is_err());
        assert!(verify(&granted(4), false).is_err());
    }

    #[test]
    fn only_a_side_with_other_flags_may_have_another_cache_tag() {
        let baseline = || identity("--a", 1, 4);
        assert!(agree(&[baseline(), baseline(), identity("--b", 2, 4)]).is_ok());
        assert!(agree(&[baseline(), identity("--a", 2, 4), baseline()]).is_err());
        assert!(agree(&[baseline(), identity("--b", 2, 16)]).is_err());
        assert!(agree(&[identity("--b", 2, 4), baseline(), identity("--b", 1, 4)]).is_err());
    }
}
