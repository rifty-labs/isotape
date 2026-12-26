//! A process that is in its memory group before a worker is asked for.
//!
//! When a process moves into a group, the kernel waits until each processor has done something else (an RCU grace period), and
//! that takes 4 to 15 ms, about as long as all else that a worker needs to start. To be born there needs `clone3`, which the
//! starter refuses to itself and which Docker refuses to all. So one process is always ahead: it goes into a group, waits, and
//! becomes a worker when the starter says so.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;

use isotape_sandbox::close_inherited;

use super::system::{Place, receive};
use super::{Process, end_with, send_with};

/// How many bytes the number of an error has, with the lowest first. It is all that a seat ever says.
const ERROR_BYTES: usize = 4;

pub struct Seat {
    process: Process,
    socket: UnixStream,
    pub place: Place,
    /// Why that is not a group of its own.
    pub no_group: Option<io::Error>,
}

impl Seat {
    /// `become_worker` gets what [`Seat::take`] is given, and returns only if it fails. If the kernel lets it into no group, that shows when it is taken.
    pub fn new(
        place: Place,
        no_group: Option<io::Error>,
        become_worker: impl FnOnce(u8, [OwnedFd; 3], Option<File>) -> io::Error,
    ) -> Result<Self, (io::Error, Place)> {
        let (socket, theirs) = match UnixStream::pair() {
            Ok(pair) => pair,
            Err(error) => return Err((error, place)),
        };
        let starter = std::process::id();
        // SAFETY: this process has one thread, so nothing is in the middle of anything.
        match unsafe { libc::fork() } {
            -1 => Err((io::Error::last_os_error(), place)),
            0 => {
                drop(socket);
                if let Err(error) = sit(starter, &place.entry, &theirs, become_worker) {
                    let number = error.raw_os_error().unwrap_or(libc::EIO);
                    let _ = (&theirs).write_all(&number.to_le_bytes());
                }
                crate::end::exit(1)
            }
            id => Ok(Self {
                process: Process::new(id as u32),
                socket,
                place,
                no_group,
            }),
        }
    }

    /// Not if somebody has killed it: the kernel, when there was no memory left.
    pub fn is_there(&mut self) -> bool {
        matches!(self.process.try_wait(), Ok(None))
    }

    /// It is not needed, or not there.
    pub fn leave(mut self) -> Place {
        self.process.kill();
        let _ = self.process.wait();
        self.place
    }

    /// Makes it a worker of the sort `sort`, with these as its input, output and errors, and the file. It has ended if that
    /// fails.
    pub fn take(
        self,
        sort: u8,
        pipes: [BorrowedFd<'_>; 3],
        file: Option<BorrowedFd<'_>>,
    ) -> (io::Result<Process>, Place) {
        let ask = || {
            let files: Vec<_> = pipes.into_iter().chain(file).collect();
            send_with(&self.socket, &[sort], &files)?;
            // It closes where the program starts.
            let mut error = Vec::new();
            (&self.socket)
                .take(ERROR_BYTES as u64)
                .read_to_end(&mut error)?;
            match <[u8; ERROR_BYTES]>::try_from(error) {
                Ok(error) => Err(io::Error::from_raw_os_error(i32::from_le_bytes(error))),
                Err(_) => Ok(()),
            }
        };
        match ask() {
            Ok(()) => (Ok(self.process), self.place),
            Err(error) => (Err(error), self.leave()),
        }
    }
}

/// Returns only with an error, or if the starter wants no worker.
fn sit(
    starter: u32,
    mut entry: &File,
    socket: &UnixStream,
    become_worker: impl FnOnce(u8, [OwnedFd; 3], Option<File>) -> io::Error,
) -> io::Result<()> {
    end_with(starter)()?;
    // SAFETY: the calls take numbers, and a name that ends with a zero.
    unsafe {
        libc::prctl(libc::PR_SET_NAME, c"isotape-next".as_ptr());
        // Ctrl+C in a terminal goes to the service, which may want to finish.
        libc::setpgid(0, 0);
    }
    // Such as ends of the pipes of others, which are on their way to the service: they are to close when the service closes them.
    // Descriptor 3 and those before it have to be in use, see `Starter::command`.
    let kept = [0, 1, 2, 3].map(|number| {
        // SAFETY: the starter keeps these four open as long as it lives, and nobody closes the copies here.
        unsafe { BorrowedFd::borrow_raw(number) }
    });
    let kept = [&kept[..], &[entry.as_fd(), socket.as_fd()]].concat();
    // SAFETY: from here on this process uses no other descriptors, and no environment. It is a copy of one with one thread, and it
    // ends without dropping what it does not use.
    unsafe { close_inherited(&kept) }.map_err(|error| io::Error::other(error.to_string()))?;
    // Zero is whoever writes it. Before it is a worker, so that all a worker ever takes counts there.
    entry.write_all(b"0")?;
    let mut sort = [0];
    let (read, files) = receive(socket, &mut sort)?;
    if read == 0 {
        return Ok(());
    }
    let mut files = files.into_iter();
    let mut pipe = || files.next().ok_or(io::ErrorKind::InvalidData);
    let pipes = [pipe()?, pipe()?, pipe()?];
    Err(become_worker(sort[0], pipes, files.next().map(File::from)))
}
