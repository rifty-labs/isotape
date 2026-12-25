//! What the machine is, and whether anything else runs on it.

use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::sys;

/// How much processor time everything but the harness may take, in processors: 0.25 is a
/// quarter of one. Checked before a run and for every launch.
pub const OTHERS_LIMIT: f64 = 0.25;

/// Our own build may still echo, and the load average falls slowly after it.
const PATIENCE: Duration = Duration::from_secs(5 * 60);
const LOOK: Duration = Duration::from_secs(5);

#[derive(Serialize, Deserialize)]
pub struct Machine {
    pub processor: String,
    /// How many the harness may use. The machine can have more.
    #[serde(rename = "processors_to_use")]
    pub processors: usize,
    /// What the system says about how fast it lets the processors run, and what feeds the machine: mains
    /// or a battery.
    pub power: String,
    pub system: String,
}

/// A reading of the system's counters of processor time. The unit is the system's own, the same
/// in all fields.
#[derive(Clone, Copy, Debug)]
pub struct Ticks {
    /// All processors together, idle or not.
    pub all: u64,
    /// Stolen time included.
    pub busy: u64,
    /// Time this machine wanted to run and could not, because it is a virtual one and its host
    /// ran something else.
    pub stolen: u64,
    pub processors: u64,
    /// This process and the children it has waited for.
    pub own: u64,
}

impl Ticks {
    /// What everything but the harness took since `earlier`. Children still running count as
    /// others, so wait for them first.
    pub fn others_since(&self, earlier: &Ticks) -> Others {
        let ticks = self.all.saturating_sub(earlier.all) as f64 / self.processors as f64;
        let share = |later: u64, earlier: u64| later.saturating_sub(earlier) as f64 / ticks;
        if ticks == 0.0 {
            return Others::default();
        }
        let own = share(self.own, earlier.own);
        Others {
            busy: (share(self.busy, earlier.busy) - own).max(0.0),
            stolen: share(self.stolen, earlier.stolen),
        }
    }
}

/// Processor time the harness did not get, in processors: 0.25 is a quarter of one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Others {
    /// Everything but the harness, `stolen` included.
    #[serde(rename = "busy_processors")]
    pub busy: f64,
    /// The part that went to other virtual machines on the same host.
    #[serde(rename = "stolen_processors")]
    pub stolen: f64,
}

impl Others {
    /// Stolen time has the same limit on its own: our own time is counted more finely than the
    /// machine's, and the difference must not hide it.
    pub fn is_too_much(&self) -> bool {
        self.busy > OTHERS_LIMIT || self.stolen > OTHERS_LIMIT
    }

    /// The larger of both, each for itself.
    pub fn or_worse(self, other: Self) -> Self {
        Self {
            busy: self.busy.max(other.busy),
            stolen: self.stolen.max(other.stolen),
        }
    }
}

impl fmt::Display for Others {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:.2} processors, {:.2} of them stolen",
            self.busy, self.stolen
        )
    }
}

/// The state of the machine while the harness does nothing.
#[derive(Clone, Serialize, Deserialize)]
pub struct Load {
    /// The one-minute load average.
    #[serde(rename = "load_average")]
    pub average: f64,
    /// Over five seconds.
    pub others: Others,
    /// Why the machine is slower than it can be, if the system says so. Not kept: a result that
    /// has it is not valid, and says why.
    #[serde(skip)]
    pub heat: Option<String>,
}

impl Load {
    pub fn now() -> Result<Self, String> {
        let before = sys::ticks()?;
        thread::sleep(LOOK);
        Ok(Self {
            others: sys::ticks()?.others_since(&before),
            average: load_average()?,
            heat: sys::heat()?,
        })
    }

    /// Why this is not a quiet machine, if it is not.
    pub fn complaint(&self) -> Option<String> {
        self.complaint_with(sys::LOAD_LIMIT)
    }

    fn complaint_with(&self, load_limit: Option<f64>) -> Option<String> {
        if self.heat.is_some() {
            return self.heat.clone();
        }
        let is_over = load_limit.is_some_and(|limit| self.average > limit);
        (self.others.is_too_much() || is_over).then(|| {
            let average = load_limit.map_or(String::new(), |limit| {
                format!(
                    " and the load average is {:.2} (at most {limit})",
                    self.average
                )
            });
            format!(
                "the machine is not quiet: others take {} (at most {OTHERS_LIMIT} \
                 allowed){average}; `top` shows what runs",
                self.others
            )
        })
    }
}

fn load_average() -> Result<f64, String> {
    let mut average = 0.0;
    // SAFETY: there is room for the one number asked for.
    match unsafe { libc::getloadavg(&mut average, 1) } {
        1 => Ok(average),
        _ => Err("the system does not say its load average".into()),
    }
}

/// Waits for a quiet machine, but not for ever, and not for what does not pass by itself.
pub fn wait_for_quiet() -> Result<Load, String> {
    let started = Instant::now();
    let mut told = false;
    loop {
        if let Some(obstacle) = sys::obstacle()? {
            return Err(obstacle);
        }
        let load = Load::now()?;
        let Some(complaint) = load.complaint() else {
            return Ok(load);
        };
        if started.elapsed() > PATIENCE {
            return Err(complaint);
        }
        if !told {
            eprintln!("{complaint}; waiting up to {} s", PATIENCE.as_secs());
            told = true;
        }
    }
}

/// What a program started by the harness gets of the caller's environment. A result would not
/// show the rest, and much of it changes what is measured: `RUSTFLAGS`, `V8_FORCE_DEBUG`,
/// `GIT_DIR`, `LD_PRELOAD`.
const KEPT: [&str; 5] = [
    "PATH",
    "HOME",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
];

/// How the harness starts every other program.
///
/// With the full path of a program the standard library can start it by `posix_spawn`. With a name to
/// look for and an environment of its own, it takes `fork`. On macOS that is not safe beside V8: if a
/// thread is just asking for the time zone for the first time, the system's library in the new
/// process finds itself half set up, and the kernel kills the process.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let program = program.as_ref();
    let mut command = match find(program) {
        Some(path) => Command::new(path),
        // The standard library knows best how to say what is wrong.
        None => Command::new(program),
    };
    command.env_clear();
    hand_on(&mut command, &KEPT);
    command
}

/// Where `PATH` has a program that is given by its name alone.
fn find(program: &OsStr) -> Option<PathBuf> {
    if program.as_encoded_bytes().contains(&b'/') {
        return None;
    }
    let is_program = |path: &PathBuf| {
        fs::metadata(path)
            .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
    };
    std::env::split_paths(&std::env::var_os("PATH")?)
        // Another one would mean something else in the directory the program is started in.
        .filter(|directory| Path::is_absolute(directory))
        .map(|directory| directory.join(program))
        .find(is_program)
}

/// Gives a program these variables of the caller's environment, too.
pub fn hand_on(command: &mut Command, names: &[&str]) {
    let values = names.iter();
    command.envs(values.filter_map(|name| Some((name, std::env::var_os(name)?))));
}

/// The first line a program prints.
pub fn ask(program: &str, args: &[&str]) -> Result<String, String> {
    let text = ask_all(program, args)?;
    Ok(text.lines().next().unwrap_or_default().into())
}

/// Everything a program prints.
pub fn ask_all(program: &str, args: &[&str]) -> Result<String, String> {
    let output = command(program)
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .map_err(|error| format!("cannot start {program}: {error}"))?;
    if !output.status.success() {
        let why = String::from_utf8_lossy(&output.stderr);
        return Err(format!("{program} {} failed: {why}", args.join(" ")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// All tests share one process, and some run V8. On macOS a `fork` beside V8 can kill the new
    /// process, see [`command`].
    #[test]
    fn a_program_is_started_without_fork() {
        static FORKS: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn count() {
            FORKS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: the function only counts, which is allowed at any time and in any thread.
        let code = unsafe { libc::pthread_atfork(Some(count), None, None) };
        assert_eq!(code, 0);
        ask("env", &[]).unwrap();
        assert_eq!(FORKS.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn the_system_counts_processor_time() {
        let before = sys::ticks().unwrap();
        let after = sys::ticks().unwrap();
        assert!(before.processors > 0);
        assert!(0 < before.busy && before.busy < before.all);
        assert!(before.busy <= after.busy, "{before:?} {after:?}");
        assert!(before.own <= after.own, "{before:?} {after:?}");
    }

    #[test]
    fn a_program_gets_nothing_else_of_the_environment() {
        // Cargo gives this test many variables of its own.
        assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
        let output = command("env").output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        let names: Vec<_> = text
            .lines()
            .filter_map(|line| line.split('=').next())
            .collect();
        assert!(names.contains(&"PATH"), "{names:?}");
        assert!(names.iter().all(|name| KEPT.contains(name)), "{names:?}");
    }

    #[test]
    fn a_program_gets_what_is_handed_on() {
        let mut env = command("env");
        hand_on(&mut env, &["CARGO_PKG_NAME", "NOT_SET_ANYWHERE"]);
        let text = String::from_utf8(env.output().unwrap().stdout).unwrap();
        assert!(text.contains("CARGO_PKG_NAME=isotape-bench"), "{text}");
        assert!(!text.contains("NOT_SET_ANYWHERE"), "{text}");
    }

    #[test]
    fn a_machine_is_quiet_only_if_every_number_is_low() {
        let complaint = |average, busy, stolen, limit| {
            let others = Others { busy, stolen };
            let heat = None;
            Load {
                average,
                others,
                heat,
            }
            .complaint_with(limit)
        };
        for limit in [Some(1.0), None] {
            assert!(complaint(0.5, 0.1, 0.0, limit).is_none());
            assert!(complaint(0.5, 0.3, 0.0, limit).is_some());
            assert!(complaint(0.5, 0.1, 0.3, limit).is_some());
        }
        let over = complaint(1.5, 0.1, 0.0, Some(1.0)).unwrap();
        assert!(
            over.contains("the load average is 1.50 (at most 1)"),
            "{over}"
        );
        // Where it does not decide, it is no reason, and is not named as one.
        assert_eq!(complaint(1.5, 0.1, 0.0, None), None);
        let others = complaint(1.5, 0.3, 0.0, None).unwrap();
        assert!(!others.contains("load average"), "{others}");
    }

    #[test]
    fn the_load_average_decides_on_linux_and_not_on_macos() {
        let load = Load {
            average: 1.5,
            others: Others::default(),
            heat: None,
        };
        assert_eq!(load.complaint().is_none(), cfg!(target_os = "macos"));
    }

    #[test]
    fn a_quiet_machine_that_is_slowed_down_is_refused() {
        let load = Load {
            average: 0.0,
            others: Others::default(),
            heat: Some("hot".into()),
        };
        assert_eq!(load.complaint(), Some("hot".into()));
    }
}
