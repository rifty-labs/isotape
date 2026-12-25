use std::ffi::c_void;
use std::fs::{self, File};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::Path;
use std::thread;

use crate::machine::{Machine, Ticks};

/// `Instant` reads this one, too.
pub const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;

pub fn facts() -> Result<Machine, String> {
    let cpuinfo = read("/proc/cpuinfo")?;
    let mut models = cpuinfo.lines().filter_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == "model name").then(|| value.trim().to_owned())
    });
    Ok(Machine {
        processor: models.next().unwrap_or_else(|| "unknown".into()),
        processors: thread::available_parallelism().map_or(1, usize::from),
        power: [
            power(|file| fs::read_to_string(format!("/sys/devices/system/cpu/{file}")).ok()),
            supplies(Path::new("/sys/class/power_supply")),
        ]
        .concat(),
        system: format!("Linux {}", read("/proc/sys/kernel/osrelease")?.trim()),
    })
}

/// How the processors are set: what Linux says, under its own names, and not what we make of it.
/// The same word means different things with different drivers, and one setting can overrule
/// another. `cpu0` stands for all processors.
fn power(read: impl Fn(&str) -> Option<String>) -> String {
    let settings = [
        "cpu0/cpufreq/scaling_driver",
        "cpu0/cpufreq/scaling_governor",
        "cpu0/cpufreq/energy_performance_preference",
        "cpu0/cpufreq/scaling_max_freq",
        "cpu0/cpufreq/boost",
        "cpufreq/boost",
        "intel_pstate/no_turbo",
    ];
    let told = settings
        .iter()
        .filter_map(|file| Some(format!("{file} {}", read(file)?.trim())));
    let told: Vec<String> = told.collect();
    if told.is_empty() {
        // Virtual machines often have none.
        return "unknown".into();
    }
    told.join(", ")
}

/// Whether the machine has mains power and what its batteries do, in the words of Linux. Nothing for
/// a machine without either. The battery of a mouse or a keyboard has the scope `Device`.
fn supplies(directory: &Path) -> String {
    let mut told: Vec<String> = fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(|supply| {
            let supply = supply.ok()?;
            let read = |file| fs::read_to_string(supply.path().join(file)).ok();
            let says = match read("type")?.trim() {
                "Mains" => "online",
                "Battery" if read("scope").is_none_or(|of| of.trim() != "Device") => "status",
                _ => return None,
            };
            let name = supply.file_name();
            Some(format!(
                ", power_supply/{}/{says} {}",
                name.to_string_lossy(),
                read(says)?.trim()
            ))
        })
        .collect();
    told.sort();
    told.concat()
}

/// How the processors are set, and what feeds them, is in the facts.
pub fn obstacle() -> Result<Option<String>, String> {
    Ok(None)
}

/// Not looked at: Linux has no one answer for it.
pub fn heat() -> Result<Option<String>, String> {
    Ok(None)
}

pub fn ticks() -> Result<Ticks, String> {
    parse(&read("/proc/stat")?, &read("/proc/self/stat")?)
        .ok_or_else(|| "cannot make sense of /proc/stat and /proc/self/stat".into())
}

fn parse(machine: &str, own: &str) -> Option<Ticks> {
    let numbers = |text: &str| -> Option<Vec<u64>> {
        text.split_whitespace().map(|n| n.parse().ok()).collect()
    };
    // user nice system idle iowait irq softirq steal; the guest columns after them are part of
    // user and nice already.
    let total = numbers(machine.lines().next()?.strip_prefix("cpu ")?)?;
    let total = total.get(..8)?;
    let all: u64 = total.iter().sum();
    let is_one = |line: &&str| line.starts_with("cpu") && !line.starts_with("cpu ");
    // The name of the program is in parentheses and may hold anything. After it come the state
    // and ten more fields, then utime, stime, cutime and cstime.
    let (_, fields) = own.rsplit_once(')')?;
    let own = fields.split_whitespace().skip(11).take(4);
    let own: Vec<u64> = own.map(|n| n.parse().ok()).collect::<Option<_>>()?;
    Some(Ticks {
        all,
        busy: all - total[3] - total[4],
        stolen: total[7],
        processors: machine.lines().filter(is_one).count() as u64,
        own: (own.len() == 4).then(|| own.iter().sum())?,
    })
}

fn read(path: &str) -> Result<String, String> {
    fs::read_to_string(path)
        .map_err(|error| format!("cannot read {path}, which the harness needs: {error}"))
}

/// Bytes that can be mapped many times, each mapping with writes of its own.
pub struct SharedBytes {
    file: File,
    len: usize,
}

impl SharedBytes {
    pub fn new(bytes: &[u8]) -> Self {
        // SAFETY: the name is a valid C string; the call has no other requirement.
        let fd = unsafe { libc::memfd_create(c"bare-shared".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0, "the system gives a memory file");
        // SAFETY: `fd` was just opened and nothing else owns it.
        let mut file = unsafe { File::from_raw_fd(fd) };
        file.write_all(bytes).expect("the bytes fit in memory");
        Self {
            file,
            len: bytes.len(),
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// A new mapping of `len` bytes, to read and to write. `munmap` gives it back.
    pub fn map(&self) -> *mut c_void {
        // SAFETY: a new private mapping at an address the system picks touches no other memory.
        let start = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                self.len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE,
                self.file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(start, libc::MAP_FAILED, "the system maps the bytes");
        start
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Scratch;

    /// A power profile turns boost off for each processor and leaves the setting for all alone.
    #[test]
    fn a_result_has_every_setting_under_the_name_linux_gives_it() {
        let power = power(|file| {
            let off = file == "cpu0/cpufreq/boost";
            Some(if off { "0\n" } else { "1\n" }.into())
        });
        assert_eq!(
            power,
            "cpu0/cpufreq/scaling_driver 1, cpu0/cpufreq/scaling_governor 1, \
             cpu0/cpufreq/energy_performance_preference 1, cpu0/cpufreq/scaling_max_freq 1, \
             cpu0/cpufreq/boost 0, cpufreq/boost 1, intel_pstate/no_turbo 1"
        );
    }

    #[test]
    fn a_result_says_what_feeds_a_laptop() {
        let directory = Scratch::new("supplies");
        for (supply, files) in [
            ("BAT0", "type Battery, status Discharging"),
            ("AC", "type Mains, online 0"),
            ("mouse", "type Battery, scope Device, status Full"),
            ("ucsi", "type USB, online 1"),
        ] {
            let supply = directory.0.join(supply);
            fs::create_dir(&supply).unwrap();
            for file in files.split(", ") {
                let (file, text) = file.split_once(' ').unwrap();
                fs::write(supply.join(file), format!("{text}\n")).unwrap();
            }
        }
        let told = supplies(&directory.0);
        assert_eq!(
            told,
            ", power_supply/AC/online 0, power_supply/BAT0/status Discharging"
        );
        let nowhere = directory.0.join("nowhere");
        assert_eq!(supplies(&nowhere), "", "a machine without any");
    }

    #[test]
    fn work_of_others_is_what_is_busy_and_not_ours() {
        let before = parse(
            "cpu  100 0 100 5000 50 0 0 0 0 0\ncpu0 1\ncpu1 1\nintr 1",
            "7 (a) b) S 1 1 1 0 -1 0 0 0 0 0 10 10 0 0 20",
        );
        // 1000 ticks on each of two processors: 700 user, 100 system, 100 stolen by another
        // virtual machine, 100 waiting for a disk, 1000 idle. Of the busy 900, 400 are ours.
        let after = parse(
            "cpu  800 0 200 6000 150 0 0 100 0 0\ncpu0 1\ncpu1 1\nintr 1",
            "7 (a) b) S 1 1 1 0 -1 0 0 0 0 0 20 20 300 80 20",
        );
        let others = after.unwrap().others_since(&before.unwrap());
        assert_eq!((others.busy, others.stolen), (0.5, 0.1));
    }
}

/// The memory that only this process has: what a locked worker still shows.
pub fn memory_of(process: u32) -> Result<u64, String> {
    let status = std::fs::read_to_string(format!("/proc/{process}/status"))
        .map_err(|error| format!("cannot read what {process} has: {error}"))?;
    let kib = ["RssAnon:", "VmSwap:", "VmPTE:"].map(|name| {
        let line = status.lines().find_map(|line| line.strip_prefix(name));
        line.and_then(|line| line.split_whitespace().next()?.parse::<u64>().ok())
    });
    let kib: Option<u64> = kib.into_iter().sum();
    kib.map(|kib| kib * 1024)
        .ok_or_else(|| "the system does not say it all".into())
}
