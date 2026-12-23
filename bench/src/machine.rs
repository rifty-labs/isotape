//! What the machine is, and whether anything else runs on it.

use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// How much processor time everything but the harness may take, in processors: 0.25 is a
/// quarter of one. Checked before a run and for every launch.
pub const OTHERS_LIMIT: f64 = 0.25;
/// The one-minute load average before a run. It sees what waits for a disk, too.
pub const LOAD_LIMIT: f64 = 1.0;

/// The load average falls slowly after our own build.
const PATIENCE: Duration = Duration::from_secs(5 * 60);
const LOOK: Duration = Duration::from_secs(5);

#[derive(Serialize, Deserialize)]
pub struct Machine {
    pub processor: String,
    pub processors: usize,
    pub governor: String,
    pub kernel: String,
}

impl Machine {
    pub fn this() -> Result<Self, String> {
        let cpuinfo = read("/proc/cpuinfo")?;
        let mut models = cpuinfo.lines().filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == "model name").then(|| value.trim().to_owned())
        });
        // Virtual machines often have none.
        let governor = fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor");
        Ok(Self {
            processor: models.next().unwrap_or_else(|| "unknown".into()),
            processors: thread::available_parallelism().map_or(1, usize::from),
            governor: governor.map_or_else(|_| "unknown".into(), |text| text.trim().into()),
            kernel: read("/proc/sys/kernel/osrelease")?.trim().into(),
        })
    }
}

/// A reading of the kernel's counters of processor time, in ticks since the start.
#[derive(Clone, Copy)]
pub struct Ticks {
    /// All processors together, idle or not.
    all: u64,
    /// Stolen time included.
    busy: u64,
    /// Time this machine wanted to run and could not, because it is a virtual one and its host
    /// ran something else.
    stolen: u64,
    processors: u64,
    /// This process and the children it has waited for.
    own: u64,
}

impl Ticks {
    pub fn now() -> Result<Self, String> {
        Self::parse(&read("/proc/stat")?, &read("/proc/self/stat")?)
            .ok_or_else(|| "cannot make sense of /proc/stat and /proc/self/stat".into())
    }

    fn parse(machine: &str, own: &str) -> Option<Self> {
        let numbers = |text: &str| -> Option<Vec<u64>> {
            text.split_whitespace().map(|n| n.parse().ok()).collect()
        };
        // user nice system idle iowait irq softirq steal; the guest columns after them are
        // part of user and nice already.
        let total = numbers(machine.lines().next()?.strip_prefix("cpu ")?)?;
        let total = total.get(..8)?;
        let all: u64 = total.iter().sum();
        let is_one = |line: &&str| line.starts_with("cpu") && !line.starts_with("cpu ");
        // The name of the program is in parentheses and may hold anything. After it come the
        // state and ten more fields, then utime, stime, cutime and cstime.
        let (_, fields) = own.rsplit_once(')')?;
        let own = fields.split_whitespace().skip(11).take(4);
        let own: Vec<u64> = own.map(|n| n.parse().ok()).collect::<Option<_>>()?;
        Some(Self {
            all,
            busy: all - total[3] - total[4],
            stolen: total[7],
            processors: machine.lines().filter(is_one).count() as u64,
            own: (own.len() == 4).then(|| own.iter().sum())?,
        })
    }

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
    pub busy: f64,
    /// The part that went to other virtual machines on the same host.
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

/// How busy the machine is while the harness does nothing.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Load {
    /// The one-minute load average.
    pub average: f64,
    /// Over five seconds.
    pub others: Others,
}

impl Load {
    pub fn now() -> Result<Self, String> {
        let before = Ticks::now()?;
        thread::sleep(LOOK);
        let others = Ticks::now()?.others_since(&before);
        let average = read("/proc/loadavg")?;
        let average = average
            .split_whitespace()
            .next()
            .and_then(|n| n.parse().ok());
        Ok(Self {
            average: average.ok_or("cannot make sense of /proc/loadavg")?,
            others,
        })
    }

    /// Why this is not a quiet machine, if it is not.
    pub fn complaint(&self) -> Option<String> {
        (self.others.is_too_much() || self.average > LOAD_LIMIT).then(|| {
            format!(
                "the machine is not quiet: others take {} (at most {OTHERS_LIMIT} \
                 allowed) and the load average is {:.2} (at most {LOAD_LIMIT}); `top` shows \
                 what runs",
                self.others, self.average
            )
        })
    }
}

/// Waits for a quiet machine, but not for ever.
pub fn wait_for_quiet() -> Result<Load, String> {
    let started = Instant::now();
    let mut told = false;
    loop {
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
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let kept = KEPT.iter();
    let kept = kept.filter_map(|name| Some((name, std::env::var_os(name)?)));
    let mut command = Command::new(program);
    command.env_clear().envs(kept);
    command
}

/// The first line a program prints.
pub fn ask(program: &str, args: &[&str]) -> Result<String, String> {
    let output = command(program)
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .map_err(|error| format!("cannot start {program}: {error}"))?;
    if !output.status.success() {
        let why = String::from_utf8_lossy(&output.stderr);
        return Err(format!("{program} {} failed: {why}", args.join(" ")));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text.lines().next().unwrap_or_default().into())
}

fn read(path: &str) -> Result<String, String> {
    fs::read_to_string(path)
        .map_err(|error| format!("cannot read {path}, which the harness needs: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticks(machine: &str, own: &str) -> Ticks {
        Ticks::parse(machine, own).unwrap()
    }

    #[test]
    fn work_of_others_is_what_is_busy_and_not_ours() {
        let before = ticks(
            "cpu  100 0 100 5000 50 0 0 0 0 0\ncpu0 1\ncpu1 1\nintr 1",
            "7 (a) b) S 1 1 1 0 -1 0 0 0 0 0 10 10 0 0 20",
        );
        // 1000 ticks on each of two processors: 700 user, 100 system, 100 stolen by another
        // virtual machine, 100 waiting for a disk, 1000 idle. Of the busy 900, 400 are ours.
        let after = ticks(
            "cpu  800 0 200 6000 150 0 0 100 0 0\ncpu0 1\ncpu1 1\nintr 1",
            "7 (a) b) S 1 1 1 0 -1 0 0 0 0 0 20 20 300 80 20",
        );
        let others = after.others_since(&before);
        assert_eq!((others.busy, others.stolen), (0.5, 0.1));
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
    fn a_machine_is_quiet_only_if_every_number_is_low() {
        let complaint = |average, busy, stolen| {
            let others = Others { busy, stolen };
            Load { average, others }.complaint()
        };
        assert!(complaint(0.5, 0.1, 0.0).is_none());
        assert!(complaint(0.5, 0.3, 0.0).is_some());
        assert!(complaint(1.5, 0.1, 0.0).is_some());
        assert!(complaint(0.5, 0.1, 0.3).is_some());
    }
}
