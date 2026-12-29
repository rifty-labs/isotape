use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::FileExt;

use super::{in_gvisor, invalid};

/// See [`crate::OwnMemory`].
#[derive(Debug)]
pub(crate) struct OwnMemory {
    status: File,
    /// Has room for all the kernel says: it gives as much as fits and does not say that there is more.
    text: Vec<u8>,
    /// The lines that count.
    names: &'static [&'static str],
}

/// What only this process has of the memory of the machine: written pages in memory and those moved to swap, and
/// the tables that say where they are. A program that touches one byte in many places makes the tables large.
const NAMES: &[&str] = &["RssAnon:", "VmSwap:", "VmPTE:"];

/// gVisor has not all of these. What it has counts too much, and never too little in what we tried: shared memory as well, and pieces of 2 MiB as a
/// whole. The tables are its own, outside of the process.
const NAMES_IN_GVISOR: &[&str] = &["VmRSS:", "VmSwap:"];

impl OwnMemory {
    /// Reads it once, so that a system that does not say it is found before the lock.
    pub(super) fn open() -> io::Result<Self> {
        let mut memory = Self {
            status: File::open("/proc/self/status")?,
            text: vec![0; 4096],
            names: NAMES,
        };
        // The groups of the user stand before the memory, and there may be thousands.
        let len = loop {
            let len = memory.read()?;
            if len <= memory.text.len() / 2 {
                break len;
            }
            memory.text.resize(memory.text.len() * 2, 0);
        };
        memory.names = names(&memory.text[..len], in_gvisor);
        memory.held()?;
        Ok(memory)
    }

    /// The only descriptor the filter lets `pread64` have.
    pub(super) fn descriptor(&self) -> RawFd {
        self.status.as_raw_fd()
    }

    /// See [`crate::OwnMemory::held`].
    pub(crate) fn held(&mut self) -> io::Result<u64> {
        let len = self.read()?;
        held(&self.text[..len], self.names)
    }

    /// Whoever asks ends the process if that fails, so a signal in between must not make it.
    fn read(&mut self) -> io::Result<usize> {
        loop {
            match self.status.read_at(&mut self.text, 0) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                read => return read,
            }
        }
    }
}

/// Once, at the start: a line that is missing later is an error. Linux has the first one everywhere, so there nothing takes its place.
fn names(status: &[u8], in_gvisor: impl FnOnce() -> bool) -> &'static [&'static str] {
    let has = |name: &str| {
        let mut lines = status.split(|byte| *byte == b'\n');
        lines.any(|line| line.starts_with(name.as_bytes()))
    };
    if !has(NAMES[0]) && in_gvisor() {
        NAMES_IN_GVISOR
    } else {
        NAMES
    }
}

fn held(status: &[u8], names: &[&str]) -> io::Result<u64> {
    let mut kib = 0;
    for name in names {
        kib += status
            .split(|byte| *byte == b'\n')
            // Not all of it is UTF-8: the kernel cuts the name of the process anywhere.
            .find_map(|line| line.strip_prefix(name.as_bytes()))
            .and_then(|rest| {
                let number = str::from_utf8(rest).ok()?.trim().strip_suffix(" kB")?;
                number.parse::<u64>().ok()
            })
            .ok_or_else(|| {
                invalid(&format!(
                    "/proc/self/status does not say {}",
                    name.trim_end_matches(':')
                ))
            })?;
    }
    Ok(kib * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_only_this_process_has_is_added_up() {
        let status =
            b"Name:\tcut \xc3\nVmRSS:\t 9000 kB\nRssAnon:\t    5000 kB\nRssFile:\t 4000 kB\n\
            VmPTE:\t      70 kB\nVmSwap:\t     600 kB\nThreads:\t1\n";
        assert_eq!(held(status, NAMES).unwrap(), 5670 * 1024);
        assert_eq!(held(status, NAMES_IN_GVISOR).unwrap(), 9600 * 1024);
    }

    #[test]
    fn a_line_that_is_missing_or_cut_is_an_error() {
        for (status, missing) in [
            (&b"VmPTE:\t 1 kB\nVmSwap:\t 1 kB\n"[..], "RssAnon"),
            (b"RssAnon:\t 1 kB\nVmPTE:\t 1 kB\n", "VmSwap"),
            (b"RssAnon:\t 1 kB\nVmSwap:\t 1 kB\nVmPTE:\t 12", "VmPTE"),
        ] {
            let error = held(status, NAMES).unwrap_err().to_string();
            assert!(error.contains(missing), "{error}");
        }
    }

    /// `/proc` is there, so to mount it would not help.
    #[test]
    fn an_older_gvisor_is_refused_with_the_line_and_the_release_it_takes() {
        let missing = held(b"VmRSS:\t 1 kB\n", NAMES_IN_GVISOR).unwrap_err();
        let said = crate::Unavailable::Proc(missing).to_string();
        assert!(said.contains("does not say VmSwap"), "{said}");
        assert!(said.contains("gVisor from December 2026"), "{said}");
        assert!(!said.contains("Mount"), "{said}");
    }

    #[test]
    fn only_in_gvisor_other_lines_count_and_only_if_the_first_is_missing() {
        let full = b"VmRSS:\t 9 kB\nRssAnon:\t 5 kB\nVmPTE:\t 1 kB\nVmSwap:\t 0 kB\n";
        let short = b"VmRSS:\t 9 kB\nVmSwap:\t 0 kB\n";
        assert_eq!(names(full, || false), NAMES);
        assert_eq!(names(short, || false), NAMES);
        assert_eq!(names(full, || true), NAMES);
        assert_eq!(names(short, || true), NAMES_IN_GVISOR);
    }

    #[test]
    fn linux_is_asked_as_before() {
        let memory = OwnMemory::open().unwrap();
        let expected = if in_gvisor() { NAMES_IN_GVISOR } else { NAMES };
        assert_eq!(memory.names, expected);
    }
}
