use std::ffi::c_void;
use std::io;
use std::sync::Arc;

use crate::Error;
use crate::sys::SharedMemory;

/// Bytes that many programs read without a copy each.
///
/// A program gets them with `isotape.sharedBytes(name)` as a `Uint8Array`. It may write to
/// them: only the pages it writes to are copied, and nobody else sees the change. They do not
/// count against [`Limits::array_buffer_bytes`](crate::Limits::array_buffer_bytes), so a
/// program that writes to all of them takes that much memory on top of its limits, for each name
/// they were given under.
///
/// ```
/// use isotape_core::{Program, SharedBytes};
///
/// # use std::sync::mpsc;
/// # struct End(mpsc::Sender<Vec<u8>>);
/// # impl isotape_core::Outlet for End {
/// #     fn call(&self, _: u32, _: &mut Vec<u8>) {}
/// #     fn leaving(&self) {}
/// #     fn ended(&self, body: Vec<u8>) { self.0.send(body).unwrap() }
/// #     fn broken(&self, _: isotape_protocol::Violation) -> ! { panic!() }
/// # }
/// # let (end, ended) = mpsc::channel();
/// let words = SharedBytes::new(b"hello")?;
/// let program = Program::new("export default isotape.sharedBytes('words').length")
///     .shared_bytes("words", &words);
/// isotape_core::start(program, End(end))?; // `End` as in the example of the crate
/// // Finished, with the whole number 5.
/// assert_eq!(ended.recv()?[..3], [0, 4, 10]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone)]
pub struct SharedBytes {
    /// `None` for no bytes at all, which the system cannot map.
    memory: Option<Arc<SharedMemory>>,
}

impl SharedBytes {
    /// Copies `bytes` once into memory that can be shared.
    pub fn new(bytes: &[u8]) -> Result<Self, Error> {
        let memory = if bytes.is_empty() {
            None
        } else {
            let memory = SharedMemory::new(bytes)
                .map_err(|error| Error::System("memory for shared bytes", error))?;
            Some(Arc::new(memory))
        };
        Ok(Self { memory })
    }

    pub fn len(&self) -> usize {
        self.memory.as_ref().map_or(0, |memory| memory.len())
    }

    pub fn is_empty(&self) -> bool {
        self.memory.is_none()
    }

    /// A backing store over a new private mapping.
    pub(crate) fn backing_store(&self) -> io::Result<v8::UniqueRef<v8::BackingStore>> {
        unsafe extern "C" fn unmap(start: *mut c_void, len: usize, _: *mut c_void) {
            // SAFETY: V8 calls this once, when no buffer uses the store any more, with the
            // address and length it was given below.
            unsafe { SharedMemory::unmap(start, len) };
        }

        let Some(memory) = &self.memory else {
            return Ok(v8::ArrayBuffer::new_backing_store_from_vec(Vec::new()));
        };
        let start = memory.map()?;
        // SAFETY: the mapping is `len` bytes, readable, writable and used by nothing else. It
        // needs neither this object nor the file to stay alive.
        Ok(unsafe {
            v8::ArrayBuffer::new_backing_store_from_ptr(
                start.as_ptr(),
                memory.len(),
                unmap,
                std::ptr::null_mut(),
            )
        })
    }
}
