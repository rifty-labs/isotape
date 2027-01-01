//! A program's `Uint8Array` that lies where its bytes came: in the message.
//!
//! For long bytes copying is not what costs, but the memory to copy to: the system hands it out page by page.

use std::ffi::c_void;
use std::sync::Arc;

use isotape_protocol::{ALIGNED_FROM, ALIGNMENT};

use crate::allocator::Held;
use crate::codec::NoRoom;
use crate::isolate;

/// A message whose bytes a program may have.
#[derive(Clone)]
pub(crate) struct Message {
    bytes: Arc<Vec<u8>>,
    /// The first byte, to write through.
    start: *mut u8,
}

// SAFETY: the pointer is into `bytes`, which may go to another thread. Who may use it does not depend on the
// thread: see `Message::new`.
unsafe impl Send for Message {}
// SAFETY: a shared one only gives the pointer to the one program that `Message::new` was told of.
unsafe impl Sync for Message {}

impl Message {
    /// # Safety
    ///
    /// `start` is what `as_mut_ptr` gave for these `bytes`, and they were not changed since. Of a value in them that
    /// a program is given, nobody else reads or changes anything from then on.
    pub(crate) unsafe fn new(bytes: Arc<Vec<u8>>, start: *mut u8) -> Self {
        Self { bytes, start }
    }

    /// Where `value` lies, a part of this message, if a program may have it there. `None` if it has to be copied:
    /// it is short, or it would keep much more than itself in memory.
    pub(crate) fn place(&self, value: &[u8]) -> Option<Place<'_>> {
        let at = (value.as_ptr() as usize).checked_sub(self.bytes.as_ptr() as usize)?;
        let len = value.len();
        let is_part = at
            .checked_add(len)
            .is_some_and(|end| end <= self.bytes.len());
        // The rest of the message stays as long as the array does, and no limit of the program counts it: a
        // program could ask for a small array in a large answer again and again, and keep only the arrays.
        let is_most = self.bytes.capacity() - len.min(self.bytes.capacity()) <= len / 16;
        if !is_part || len < ALIGNED_FROM || !is_most {
            return None;
        }
        // SAFETY: `at` is inside the message, as was just checked, and `start` is its first byte.
        let data = unsafe { self.start.add(at) };
        // The message has it at such an offset. This is about the message itself.
        data.addr().is_multiple_of(ALIGNMENT).then_some(Place {
            message: self,
            data,
            len,
        })
    }
}

/// Bytes of a message that a program may have where they are.
pub(crate) struct Place<'a> {
    message: &'a Message,
    data: *mut u8,
    len: usize,
}

impl Place<'_> {
    /// The array over them.
    pub(crate) fn array<'s>(
        self,
        scope: &mut v8::PinScope<'s, '_>,
    ) -> Result<v8::Local<'s, v8::Uint8Array>, NoRoom> {
        let Self { message, data, len } = self;
        // V8 makes room for a buffer of its own of this length: it collects garbage early or late, tries again and
        // refuses, all as if the bytes were copied. The buffer goes back at once, but a large one leaves its place
        // among the program's large buffers to the array, until the array goes. Nobody has written to it, so it
        // costs addresses and hardly any memory.
        let watched = isolate::watched(scope);
        // SAFETY: nobody reads it.
        let room = watched.array_buffers.without_zeros(|| unsafe {
            let or_none = v8::BackingStoreOnFailureMode::ReturnNull;
            v8::ArrayBuffer::new_backing_store_uninitialized(scope, len, or_none)
        });
        let room = room.ok_or(NoRoom::Buffers)?;
        // The room is still there: only this thread takes from the program's limit, and V8 is not called in between.
        // Nobody else has the buffer, so it is freed here, on this thread.
        let held = watched.hold_in_place_of(len, || drop(room));
        let kept = Box::new(Kept {
            _held: held.ok_or(NoRoom::Buffers)?,
            _bytes: message.bytes.clone(),
        });
        // SAFETY: the `len` bytes at `data` stay until `let_go` is called, which V8 does once, when nothing of
        // it uses them any more. They may be written to, and nobody else looks at them: the caller of
        // `Message::new` promised it. Only we still read the message, until the whole value is made. No code of
        // the program runs before that, see `Maker`.
        let store = unsafe {
            v8::ArrayBuffer::new_backing_store_from_ptr(
                data.cast(),
                len,
                let_go,
                Box::into_raw(kept).cast(),
            )
        };
        let buffer = v8::ArrayBuffer::with_backing_store(scope, &store.make_shared());
        v8::Uint8Array::new(scope, buffer, 0, len).ok_or(NoRoom::Buffers)
    }
}

/// What goes when the array has gone, in this order: the limit has room again only when the memory is free.
struct Kept {
    _bytes: Arc<Vec<u8>>,
    _held: Held,
}

/// V8 calls it on any thread.
unsafe extern "C" fn let_go(_: *mut c_void, _: usize, kept: *mut c_void) {
    // SAFETY: it is the box of `Place::array`, and V8 gives it back once.
    drop(unsafe { Box::from_raw(kept.cast::<Kept>()) });
}
