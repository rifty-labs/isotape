use std::ffi::{c_char, c_int, c_void};
use std::sync::OnceLock;
use std::thread;

use mach2::kern_return::KERN_SUCCESS;
use mach2::mach_init::mach_host_self;
use mach2::traps::mach_task_self;
use mach2::vm::{mach_vm_deallocate, mach_vm_remap};
use mach2::vm_inherit::VM_INHERIT_NONE;
use mach2::vm_prot::VM_PROT_NONE;
use mach2::vm_statistics::VM_FLAGS_ANYWHERE;

use crate::machine::{Machine, Ticks, ask, ask_all};

/// `Instant` reads this one, too. `CLOCK_MONOTONIC` goes in steps of a microsecond here.
pub const CLOCK: libc::clockid_t = libc::CLOCK_UPTIME_RAW;

pub fn facts() -> Result<Machine, String> {
    Ok(Machine {
        processor: ask("sysctl", &["-n", "machdep.cpu.brand_string"])?,
        processors: thread::available_parallelism().map_or(1, usize::from),
        power: match power_mode(&ask_all("pmset", &["-g", "live"])?) {
            Some((name, value)) => format!("{}, {name} {value}", power_source()?),
            None => power_source()?,
        },
        system: format!("macOS {}", ask("sw_vers", &["-productVersion"])?),
    })
}

fn power_source() -> Result<String, String> {
    ask("pmset", &["-g", "ps"])
}

/// The setting for low power among those `pmset` lists as in use: `lowpowermode` with 0 or 1,
/// or `powermode` on a machine that also has a high power mode, which is 2. Not every Mac has it.
fn power_mode(settings: &str) -> Option<(&str, &str)> {
    let mut settings = settings.lines().filter_map(|line| {
        let mut words = line.split_whitespace();
        Some((words.next()?, words.next()?))
    });
    settings.find(|(name, _)| ["lowpowermode", "powermode"].contains(name))
}

pub fn obstacle() -> Result<Option<String>, String> {
    if ask("sysctl", &["-n", "kern.hv_vmm_present"])? != "0" {
        return Ok(Some(
            "this is a virtual Mac, and macOS does not say what else its host runs".into(),
        ));
    }
    if let Some((_, "1")) = power_mode(&ask_all("pmset", &["-g", "live"])?) {
        return Ok(Some(
            "Low Power Mode is on and slows the machine down; turn it off in System Settings"
                .into(),
        ));
    }
    let source = power_source()?;
    Ok((!source.contains("AC Power"))
        .then(|| format!("the machine is not plugged in: pmset says \"{source}\"")))
}

pub fn heat() -> Result<Option<String>, String> {
    Ok(match thermal_pressure()? {
        0 => None,
        level => Some(format!(
            "the system slows the machine down because it is hot: level {level}, and 0 is normal"
        )),
    })
}

/// What `powermetrics` calls the thermal pressure: 0 is nominal.
fn thermal_pressure() -> Result<u64, String> {
    // From <notify.h>, part of the C library.
    unsafe extern "C" {
        fn notify_register_check(name: *const c_char, token: *mut c_int) -> u32;
        fn notify_get_state(token: c_int, state: *mut u64) -> u32;
    }
    // From <libkern/OSThermalNotification.h>. Written out here, a name that macOS no longer
    // knows would read as 0 for ever; like this the harness then does not start.
    #[allow(non_upper_case_globals)]
    unsafe extern "C" {
        static kOSThermalNotificationPressureLevelName: *const c_char;
    }
    static TOKEN: OnceLock<Result<c_int, u32>> = OnceLock::new();
    let token = TOKEN.get_or_init(|| {
        let mut token = 0;
        // SAFETY: the name is a constant C string of the system and the pointer is to a local.
        match unsafe { notify_register_check(kOSThermalNotificationPressureLevelName, &mut token) }
        {
            0 => Ok(token),
            code => Err(code),
        }
    });
    let mut level = 0;
    let code = match token {
        // SAFETY: the token is registered and never given back; the pointer is to a local.
        Ok(token) => unsafe { notify_get_state(*token, &mut level) },
        Err(code) => *code,
    };
    if code == 0 {
        Ok(level)
    } else {
        Err(format!(
            "macOS does not say how hot the machine is: notify gave code {code}"
        ))
    }
}

/// In microseconds: the machine counts in hundredths of a second, a process more finely.
pub fn ticks() -> Result<Ticks, String> {
    const STATES: usize = libc::CPU_STATE_MAX as usize;
    const MICROSECONDS: u64 = 10_000;

    let mut processors = 0;
    let mut info: *mut c_int = std::ptr::null_mut();
    let mut len = 0;
    // `host_statistics` has the sum at hand, but may answer with one from a moment ago.
    // SAFETY: the pointers are to locals. On success `info` points to `len` numbers that are
    // ours to give back.
    let code = unsafe {
        libc::host_processor_info(
            mach_host_self(),
            libc::PROCESSOR_CPU_LOAD_INFO,
            &mut processors,
            &mut info,
            &mut len,
        )
    };
    if code != KERN_SUCCESS {
        return Err(format!(
            "macOS does not give its counters of processor time: code {code}"
        ));
    }
    let len = len as usize;
    let mut states = [0; STATES];
    // SAFETY: the system says there are `len` numbers.
    let numbers = unsafe { std::slice::from_raw_parts(info, len) };
    for one in numbers.as_chunks::<STATES>().0 {
        for (sum, ticks) in states.iter_mut().zip(one) {
            // The system counts without a sign.
            *sum += u64::from(*ticks as u32);
        }
    }
    let size = len * size_of::<c_int>();
    // SAFETY: the numbers are ours, `size` bytes, and not used any more.
    unsafe { mach_vm_deallocate(mach_task_self(), info as u64, size as u64) };

    let all: u64 = states.iter().sum();
    Ok(Ticks {
        all: all * MICROSECONDS,
        busy: (all - states[libc::CPU_STATE_IDLE as usize]) * MICROSECONDS,
        stolen: 0, // macOS does not say
        processors: processors.into(),
        own: used(libc::RUSAGE_SELF)? + used(libc::RUSAGE_CHILDREN)?,
    })
}

/// Processor time in microseconds.
fn used(who: c_int) -> Result<u64, String> {
    // SAFETY: a `rusage` is plain numbers, for which zeros are valid.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: the pointer is to a local.
    if unsafe { libc::getrusage(who, &mut usage) } != 0 {
        let error = std::io::Error::last_os_error();
        return Err(format!(
            "macOS does not say what we took ourselves: {error}"
        ));
    }
    let microseconds = |time: libc::timeval| time.tv_sec as u64 * 1_000_000 + time.tv_usec as u64;
    Ok(microseconds(usage.ru_utime) + microseconds(usage.ru_stime))
}

/// Bytes that can be mapped many times, each mapping with writes of its own.
pub struct SharedBytes {
    /// The address of a mapping that lives as long as the process.
    original: u64,
    len: usize,
}

impl SharedBytes {
    pub fn new(bytes: &[u8]) -> Self {
        // SAFETY: a new mapping at an address the system picks touches no other memory.
        let start = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                bytes.len(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(start, libc::MAP_FAILED, "the system gives memory");
        // SAFETY: the new mapping has room for all of `bytes`, and nothing else knows it.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), start.cast(), bytes.len()) };
        Self {
            original: start as u64,
            len: bytes.len(),
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// A new mapping of `len` bytes, to read and to write. `munmap` gives it back.
    pub fn map(&self) -> *mut c_void {
        let mut address = 0;
        let (mut current, mut most) = (VM_PROT_NONE, VM_PROT_NONE);
        // SAFETY: the original is `len` bytes and never goes away. The new mapping lies where
        // the system finds room, so it touches no other memory. The pointers are to locals.
        let code = unsafe {
            mach_vm_remap(
                mach_task_self(),
                &mut address,
                self.len as u64,
                0,
                VM_FLAGS_ANYWHERE,
                mach_task_self(),
                self.original,
                1, // a private copy, page by page and only on a write
                &mut current,
                &mut most,
                VM_INHERIT_NONE,
            )
        };
        assert_eq!(code, KERN_SUCCESS, "the system maps the bytes");
        address as *mut c_void
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_power_is_found_among_the_settings() {
        let settings = |mode: &str| {
            format!(
                "System-wide power settings:\nCurrently in use:\n standby              1\n \
                 powernap             1\n{mode} sleep                1 (sleep prevented by x)\n"
            )
        };
        let found =
            |mode: &str| power_mode(&settings(mode)).map(|(name, value)| format!("{name} {value}"));
        assert_eq!(
            found(" lowpowermode         1\n").unwrap(),
            "lowpowermode 1"
        );
        assert_eq!(found(" powermode            2\n").unwrap(), "powermode 2");
        assert_eq!(found(""), None);
    }

    #[test]
    fn the_system_answers_all_we_ask() {
        facts().unwrap();
        obstacle().unwrap();
        heat().unwrap();
    }
}

/// What the Activity Monitor shows.
pub fn memory_of(process: u32) -> Result<u64, String> {
    // SAFETY: all zeros is a valid value, and with this flavor the kernel writes at most its size.
    unsafe {
        let mut about: libc::rusage_info_v0 = std::mem::zeroed();
        let into = (&raw mut about).cast();
        match libc::proc_pid_rusage(process as i32, libc::RUSAGE_INFO_V0, into) {
            0 => Ok(about.ri_phys_footprint),
            _ => Err(std::io::Error::last_os_error().to_string()),
        }
    }
}
