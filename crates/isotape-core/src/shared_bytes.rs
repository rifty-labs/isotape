use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::io;
use std::sync::Arc;

use crate::Error;
use crate::malloc;
use crate::sys::SharedMemory;

/// Bytes that many programs read without a copy each.
///
/// A program finds a `Uint8Array` where its input or an answer names them, by the id of
/// [`Program::shared_bytes`](crate::Program::shared_bytes). It may write to them: only the pages it
/// writes to are copied, and nobody else sees the change. They do not count against
/// [`Limits::array_buffer_bytes`](crate::Limits::array_buffer_bytes), so a program that writes to all of them takes that much memory on top of its limits, for each id
/// they were given under.
///
/// ```
/// use std::sync::Arc;
///
/// use isotape_core::{Input, Program, SharedBytes};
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
/// // The value "shared bytes with the id 7", as docs/protocol.md writes it.
/// let input = Input::in_message(&Arc::new(vec![12, 7]), 0);
/// let program = Program::new("export default (words) => words.length")
///     .shared_bytes(7, &words)
///     .input(input);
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

/// The shared bytes a run may name. Lives in a slot of the isolate.
pub(crate) struct Shared {
    bytes: HashMap<u32, SharedBytes>,
    /// One mapping per id and run: otherwise every mention would be a copy to write to.
    mapped: RefCell<HashMap<u32, v8::Global<v8::Uint8Array>>>,
}

/// Why there is no array.
pub(crate) enum NotShared {
    /// The run was given nothing with this id.
    Unknown,
    /// The system, or the program's heap, has no room.
    NoRoom,
}

impl Shared {
    pub(crate) fn new(bytes: &HashMap<u32, SharedBytes>) -> Self {
        Self {
            // What the service lends, not what the program takes.
            bytes: malloc::uncounted(|| bytes.clone()),
            mapped: RefCell::default(),
        }
    }

    /// The same array every time.
    pub(crate) fn array<'s>(
        &self,
        scope: &v8::PinScope<'s, '_>,
        id: u32,
    ) -> Result<v8::Local<'s, v8::Uint8Array>, NotShared> {
        if let Some(array) = self.mapped.borrow().get(&id) {
            return Ok(v8::Local::new(scope, array));
        }
        let bytes = self.bytes.get(&id).ok_or(NotShared::Unknown)?;
        let store = bytes.backing_store().map_err(|_| NotShared::NoRoom)?;
        let buffer = v8::ArrayBuffer::with_backing_store(scope, &store.make_shared());
        let array = v8::Uint8Array::new(scope, buffer, 0, bytes.len()).ok_or(NotShared::NoRoom)?;
        let kept = v8::Global::new(scope, array);
        self.mapped.borrow_mut().insert(id, kept);
        Ok(array)
    }
}
