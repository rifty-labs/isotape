//! A program's `Uint8Array` that lies where its bytes came: in the message.
//!
//! For long bytes copying is not what costs, but the memory to copy to: the system hands it out page by page.

use std::ffi::c_void;
use std::sync::Arc;

use isotape_protocol::{ALIGNED_FROM, ALIGNMENT};

use crate::allocator::Held;
use crate::isolate;

/// After so many bytes in place, V8 makes a buffer of one byte. Only when it makes one, of whatever size, does it look
/// whether the young ones hold 64 MiB, and then it collects them, which is cheap. Else a program that keeps none of
/// its answers would fill its limit with them, and each collection would be a full one.
const LOOK_AFTER: usize = 64 << 20;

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

    /// The array over `value`, a part of this message. `None` if it has to be copied: it is short, there is no
    /// room for it in the program's limit, or it would keep much more than itself in memory.
    pub(crate) fn array<'s>(
        &self,
        scope: &v8::PinScope<'s, '_>,
        value: &[u8],
    ) -> Option<v8::Local<'s, v8::Uint8Array>> {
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
        if !data.addr().is_multiple_of(ALIGNMENT) {
            return None;
        }
        let watched = isolate::watched(scope);
        if watched.in_place.get() >= LOOK_AFTER {
            watched.in_place.set(0);
            // If there is no room even for this, there is none below, and the copy says so.
            let _ = v8::ArrayBuffer::maybe_new(scope, 1);
        }
        let kept = Box::new(Kept {
            _held: watched.hold(len)?,
            _bytes: self.bytes.clone(),
        });
        watched.in_place.set(watched.in_place.get() + len);
        // SAFETY: the `len` bytes at `data` stay until `let_go` is called, which V8 does once, when nothing of
        // it uses them any more. They may be written to, and nobody else looks at them: the caller of `new`
        // promised it.
        let store = unsafe {
            v8::ArrayBuffer::new_backing_store_from_ptr(
                data.cast(),
                len,
                let_go,
                Box::into_raw(kept).cast(),
            )
        };
        let buffer = v8::ArrayBuffer::with_backing_store(scope, &store.make_shared());
        v8::Uint8Array::new(scope, buffer, 0, len)
    }
}

/// What goes when the array has gone, in this order: the limit has room again only when the memory is free.
struct Kept {
    _bytes: Arc<Vec<u8>>,
    _held: Held,
}

/// V8 calls it on any thread.
unsafe extern "C" fn let_go(_: *mut c_void, _: usize, kept: *mut c_void) {
    // SAFETY: it is the box of `Message::array`, and V8 gives it back once.
    drop(unsafe { Box::from_raw(kept.cast::<Kept>()) });
}
