//! What a signal handler can say.

/// A line of text that needs no allocator.
pub(crate) struct Line {
    bytes: [u8; 512],
    len: usize,
}

impl Default for Line {
    fn default() -> Self {
        let mut line = Self {
            bytes: [0; 512],
            len: 0,
        };
        line.text(b"isotape: the worker process ends: ");
        line
    }
}

impl Line {
    /// Drops what does not fit. One byte is left for the end of the line.
    pub(crate) fn text(&mut self, text: &[u8]) {
        for byte in text {
            if self.len < self.bytes.len() - 1 {
                self.bytes[self.len] = if byte.is_ascii_control() { b'?' } else { *byte };
                self.len += 1;
            }
        }
    }

    pub(crate) fn number(&mut self, mut number: u64, base: u64) {
        let mut digits = [0; 20];
        let mut start = digits.len();
        loop {
            start -= 1;
            digits[start] = b"0123456789abcdef"[(number % base) as usize];
            number /= base;
            if number == 0 {
                break;
            }
        }
        self.text(&digits[start..]);
    }

    pub(crate) fn end(mut self) {
        self.bytes[self.len] = b'\n';
        let mut stderr = libc::pollfd {
            fd: libc::STDERR_FILENO,
            events: libc::POLLOUT,
            revents: 0,
        };
        // Nobody may be reading. A pipe that can be written to has room for a line this short,
        // so the write does not wait.
        // SAFETY: both calls get pointers to live memory and its length.
        unsafe {
            if libc::poll(&mut stderr, 1, 0) == 1 {
                libc::write(stderr.fd, self.bytes.as_ptr().cast(), self.len + 1);
            }
        }
    }
}
