use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::FileExt;

use super::invalid;

/// See [`crate::OwnMemory`].
#[derive(Debug)]
pub(crate) struct OwnMemory {
    status: File,
    pub(super) mappings: Option<OwnMappings>,
    /// Has room for all the kernel says: it gives as much as fits and does not say that there is more.
    text: Vec<u8>,
}

impl OwnMemory {
    /// Reads it once, so that a system that does not say it is found before the lock.
    pub(super) fn open() -> io::Result<Self> {
        let mut memory = Self {
            status: File::open("/proc/self/status")?,
            mappings: Some(OwnMappings::open()?),
            text: vec![0; 4096],
        };
        // The groups of the user stand before the memory, and there may be thousands.
        while memory.read()? > memory.text.len() / 2 {
            memory.text.resize(memory.text.len() * 2, 0);
        }
        memory.held()?;
        Ok(memory)
    }

    /// The first of the two descriptors that the filter lets `pread64` have. For the other one see [`OwnMappings`].
    pub(super) fn descriptor(&self) -> RawFd {
        self.status.as_raw_fd()
    }

    /// See [`crate::OwnMemory::held`].
    pub(crate) fn held(&mut self) -> io::Result<u64> {
        let len = self.read()?;
        held(&self.text[..len])
    }

    fn read(&mut self) -> io::Result<usize> {
        read_at(&self.status, &mut self.text, 0)
    }

    pub(crate) fn mappings(&mut self) -> Option<OwnMappings> {
        self.mappings.take()
    }
}

/// Whoever asks ends the process if that fails, so a signal in between must not make it.
fn read_at(file: &File, text: &mut [u8], at: u64) -> io::Result<usize> {
    loop {
        match file.read_at(text, at) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            read => return read,
        }
    }
}

/// See [`crate::OwnMappings`].
#[derive(Debug)]
pub(crate) struct OwnMappings {
    maps: File,
    most: usize,
}

impl OwnMappings {
    /// Reads them once, for the same reason as [`OwnMemory::open`].
    fn open() -> io::Result<Self> {
        let mut mappings = Self {
            maps: File::open("/proc/self/maps")?,
            most: most(std::fs::read_to_string("/proc/sys/vm/max_map_count")),
        };
        mappings.count()?;
        Ok(mappings)
    }

    pub(super) fn descriptor(&self) -> RawFd {
        self.maps.as_raw_fd()
    }

    pub(crate) fn most(&self) -> usize {
        self.most
    }

    /// See [`crate::OwnMappings::count`].
    pub(crate) fn count(&mut self) -> io::Result<usize> {
        // The kernel gives no more at once.
        let mut text = [0; 4096];
        let (mut at, mut count) = (0, 0);
        loop {
            let len = read_at(&self.maps, &mut text, at)?;
            if len == 0 {
                return Ok(count);
            }
            // Each has a line. A name in it has none of its own: the kernel writes that as `\012`.
            count += text[..len].iter().filter(|byte| **byte == b'\n').count();
            at += len as u64;
        }
    }
}

/// `said`: what `/proc/sys/vm/max_map_count` has. Some services see nothing of `/proc` but the processes, such as those with
/// `ProcSubset=pid` of systemd.
fn most(said: io::Result<String>) -> usize {
    /// What Linux allows if nobody has changed it. Hardly anybody allows less.
    const USUAL: usize = 65_530;
    let number = said.ok().and_then(|said| said.trim().parse().ok());
    number.unwrap_or(USUAL)
}

/// What only this process has of the memory of the machine: written pages in memory and those moved to swap, and
/// the tables that say where they are. A program that touches one byte in many places makes the tables large.
fn held(status: &[u8]) -> io::Result<u64> {
    let mut kib = 0;
    for name in ["RssAnon:", "VmSwap:", "VmPTE:"] {
        kib += status
            .split(|byte| *byte == b'\n')
            // Not all of it is UTF-8: the kernel cuts the name of the process anywhere.
            .find_map(|line| line.strip_prefix(name.as_bytes()))
            .and_then(|rest| {
                let number = str::from_utf8(rest).ok()?.trim().strip_suffix(" kB")?;
                number.parse::<u64>().ok()
            })
            .ok_or_else(|| invalid(&format!("/proc/self/status does not say {name}")))?;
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
        assert_eq!(held(status).unwrap(), 5670 * 1024);
    }

    #[test]
    fn a_system_that_hides_its_limit_is_taken_for_a_usual_one() {
        assert_eq!(most(Ok("1048576\n".into())), 1_048_576);
        assert_eq!(most(Err(io::ErrorKind::NotFound.into())), 65_530);
        assert_eq!(most(Ok("many".into())), 65_530);
    }

    #[test]
    fn a_line_that_is_missing_or_cut_is_an_error() {
        for (status, missing) in [
            (&b"VmPTE:\t 1 kB\nVmSwap:\t 1 kB\n"[..], "RssAnon"),
            (b"RssAnon:\t 1 kB\nVmPTE:\t 1 kB\n", "VmSwap"),
            (b"RssAnon:\t 1 kB\nVmSwap:\t 1 kB\nVmPTE:\t 12", "VmPTE"),
        ] {
            let error = held(status).unwrap_err().to_string();
            assert!(error.contains(missing), "{error}");
        }
    }
}
