use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::io;
use std::ptr::NonNull;
use std::sync::Arc;

use crate::mappings::Counted;
use crate::process::Known;
use crate::sys::{Filling, SharedMemory};
use crate::{Error, addresses, isolate};

/// Bytes that many programs read without a copy each. Cheap to clone.
///
/// A program gets them as a `Uint8Array`: in its input or an answer, where they stand by the id
/// [`SharedBytesById`] has for them. It may write to them: only the pages it writes to are copied, and
/// nobody else sees the change. All ways to the same bytes give a program the same array. They do not
/// count against [`Limits::array_buffer_bytes`](crate::Limits::array_buffer_bytes), so a program that
/// writes to all of them takes [`len`](Self::len) bytes on top of its limits, rounded up to whole pages.
///
/// ```
/// use std::sync::Arc;
///
/// use isotape_core::{Input, Program, SharedBytes, SharedBytesById};
///
/// # use std::sync::mpsc;
/// # struct End(mpsc::Sender<Vec<u8>>);
/// # impl isotape_core::Outlet for End {
/// #     fn call(&self, _: u32, _: &mut Vec<u8>) {}
/// #     fn leaving(&self, _: isotape_core::Lost) {}
/// #     fn worn_out(&self, _: u32) {}
/// #     fn ended(&self, body: Vec<u8>) { self.0.send(body).unwrap() }
/// #     fn broken(&self, _: isotape_protocol::Violation) -> ! { panic!() }
/// # }
/// # let (end, ended) = mpsc::channel();
/// let mut by_id = SharedBytesById::default();
/// by_id.insert(7, SharedBytes::new(b"hello")?);
/// // The value "shared bytes with the id 7", as docs/protocol.md writes it.
/// let input = Input::in_message(&Arc::new(vec![12, 7]), 0).shared_bytes(&by_id);
/// let program = Program::new("export default (words) => words.length").input(input);
/// isotape_core::start(program, End(end))?; // `End` as in the example of the crate
/// // Finished, with the whole number 5.
/// assert_eq!(ended.recv()?[..3], [0, 4, 10]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone)]
pub struct SharedBytes {
    /// `None` for no bytes at all, which the system cannot map.
    memory: Arc<Option<SharedMemory>>,
}

impl SharedBytes {
    /// Copies `bytes` once into memory that can be shared.
    pub fn new(bytes: &[u8]) -> Result<Self, Error> {
        SharedBytesInParts::new(bytes.len())?
            .append(bytes)?
            .finish()
    }

    pub fn len(&self) -> usize {
        self.memory.as_ref().as_ref().map_or(0, SharedMemory::len)
    }

    pub fn is_empty(&self) -> bool {
        self.memory.is_none()
    }
}

/// [`SharedBytes`] that come in parts, so that nobody has to hold all of them in between.
pub struct SharedBytesInParts(Option<Filling>);

impl SharedBytesInParts {
    /// Room for exactly `len` bytes.
    pub fn new(len: usize) -> Result<Self, Error> {
        let filling = (len > 0).then(|| Filling::new(len)).transpose();
        Ok(Self(filling.map_err(refused)?))
    }

    /// Copies the next bytes once. After an error nobody knows how many are there, so nothing is left to
    /// go on with.
    ///
    /// # Panics
    ///
    /// If there is no room for them.
    pub fn append(mut self, bytes: &[u8]) -> Result<Self, Error> {
        match &mut self.0 {
            Some(filling) => filling.append(bytes).map_err(refused)?,
            None => assert!(bytes.is_empty(), "more bytes than there is room for"),
        }
        Ok(self)
    }

    /// From now on nobody can change them.
    ///
    /// # Panics
    ///
    /// If bytes are missing.
    pub fn finish(self) -> Result<SharedBytes, Error> {
        let memory = self.0.map(Filling::finish).transpose().map_err(refused)?;
        Ok(SharedBytes {
            memory: Arc::new(memory),
        })
    }
}

fn refused(error: io::Error) -> Error {
    Error::System("memory for shared bytes", error)
}

/// What the ids of shared bytes in a value stand for.
///
/// A clone keeps what it has when this one changes. So give each value the clone of the moment its
/// message came: ids are used again after their bytes were released. Cheap to clone, and more so when
/// there are no shared bytes.
#[derive(Clone, Default)]
pub struct SharedBytesById(Option<Arc<HashMap<u32, SharedBytes>>>);

impl SharedBytesById {
    pub fn insert(&mut self, id: u32, bytes: SharedBytes) {
        Arc::make_mut(self.0.get_or_insert_default()).insert(id, bytes);
    }

    /// Nothing happens if there is no such id.
    pub fn remove(&mut self, id: u32) {
        let Some(all) = &mut self.0 else { return };
        if all.contains_key(&id) {
            Arc::make_mut(all).remove(&id);
        }
        if all.is_empty() {
            self.0 = None;
        }
    }

    pub(crate) fn get(&self, id: u32) -> Option<&SharedBytes> {
        self.0.as_ref()?.get(&id)
    }

    pub fn len(&self) -> usize {
        self.0.as_ref().map_or(0, |all| all.len())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }
}

/// What a run has made visible to its program. Belongs to the [`RunIsolate`](isolate::RunIsolate),
/// which lets go of it after the isolate.
#[derive(Default)]
pub(crate) struct Views(RefCell<HashMap<*const Option<SharedMemory>, View>>);

struct View {
    /// `None` while it is made, and if V8 had no room for it. The program may have detached it. When this
    /// goes, the isolate is gone, and V8 is not asked.
    array: Option<v8::Global<v8::Uint8Array>>,
    /// `None` for no bytes.
    _mapping: Option<Mapping>,
    /// So that no other shared bytes get the same address, by which this is found.
    _bytes: SharedBytes,
}

/// A private mapping that a program reads and writes.
struct Mapping {
    start: NonNull<c_void>,
    len: usize,
    _known: Known,
    _counted: Counted,
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `start` is a whole mapping of `len` bytes, made by `SharedMemory::map`, and this is its
        // only owner, so it is unmapped once. Nothing uses it any more:
        // - Only an `ArrayBuffer` of the one isolate it was made for points into it. `transfer()` and the
        //   like move that pointer to another `ArrayBuffer` of the same isolate. No value of it crosses
        //   to another isolate or to the service other than as a copy, and it is not a
        //   `SharedArrayBuffer`.
        // - That isolate is gone, whatever still held the buffer in it: a stored exception, a promise, a
        //   global. A `Mapping` is only in the `Views` in `Watched`, and `RunIsolate` drops its isolate
        //   first and then its `Watched`, also when it unwinds.
        // - Reading a value out of the isolate borrows the isolate, and so ends before that.
        // - A thread that is lost sleeps for ever and never drops its `RunIsolate`. Its mappings stay until
        //   the process ends.
        unsafe { SharedMemory::unmap(self.start.as_ptr(), self.len) };
    }
}

unsafe extern "C" {
    /// `v8::BackingStore::EmptyDeleter`: does nothing. V8 knows it by its address, and does not count
    /// memory that has it as the program's: freeing the buffer would not give any back. With another
    /// function V8 collects the whole heap because of large shared bytes, though there is nothing to win.
    /// The `v8` crate does not have it, so here it is by its name in C++. Should V8 rename it, this does
    /// not link.
    #[link_name = "_ZN2v812BackingStore12EmptyDeleterEPvmS1_"]
    fn empty_deleter(start: *mut c_void, len: usize, data: *mut c_void);
}

/// For one mapping. Not if there are nearly as many as the system allows: V8 would end the process at the next one it does not get.
fn counted() -> io::Result<Counted> {
    let counted = Counted::new(1);
    if addresses::are_used_up() {
        return Err(io::Error::other(
            "the process has nearly as many memory mappings as the system allows",
        ));
    }
    Ok(counted)
}

/// The array over `bytes`, the same one every time in a run. Maps them the first time. `Ok(None)` if V8
/// has no room for the object.
pub(crate) fn view<'s>(
    scope: &v8::PinScope<'s, '_>,
    bytes: &SharedBytes,
) -> io::Result<Option<v8::Local<'s, v8::Uint8Array>>> {
    let watched = isolate::watched(scope);
    let views = &watched.views.0;
    let key = Arc::as_ptr(&bytes.memory);
    if let Some(view) = views.borrow().get(&key) {
        return Ok(view
            .array
            .as_ref()
            .map(|array| v8::Local::new(scope, array)));
    }
    let mapping = match bytes.memory.as_ref() {
        None => None,
        Some(memory) => Some(Mapping {
            _counted: counted()?,
            start: memory.map()?,
            len: memory.len(),
            _known: Known::new(memory.len()),
        }),
    };
    let start = mapping.as_ref().map(|mapping| mapping.start);
    // Before V8 hears of the address: whatever happens after that, the mapping stays until the isolate
    // is gone.
    views.borrow_mut().insert(
        key,
        View {
            array: None,
            _mapping: mapping,
            _bytes: bytes.clone(),
        },
    );
    let store = match start {
        None => v8::ArrayBuffer::new_backing_store_from_vec(Vec::new()),
        // SAFETY: the mapping is `len` bytes, readable, writable and used by nothing else. It stays until
        // the isolate is gone, see `Mapping::drop`, and with this deleter V8 never frees it.
        Some(start) => unsafe {
            v8::ArrayBuffer::new_backing_store_from_ptr(
                start.as_ptr(),
                bytes.len(),
                empty_deleter,
                std::ptr::null_mut(),
            )
        },
    };
    let buffer = v8::ArrayBuffer::with_backing_store(scope, &store.make_shared());
    let array = v8::Uint8Array::new(scope, buffer, 0, bytes.len());
    if let Some(view) = views.borrow_mut().get_mut(&key) {
        view.array = array.map(|array| v8::Global::new(scope, array));
    }
    Ok(array)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use isotape_protocol::Violation;

    use super::*;
    use crate::control::Grace;
    use crate::isolate::RunIsolate;
    use crate::malloc::Account;
    use crate::run::Running;
    use crate::{Lost, Outlet, Program, engine};

    struct Nobody;

    impl Outlet for Nobody {
        fn call(&self, _: u32, _: &mut Vec<u8>) {}
        fn leaving(&self, _: Lost) {}
        fn worn_out(&self, _: u32) {}
        fn ended(&self, _: Vec<u8>) {}
        fn broken(&self, violation: Violation) -> ! {
            panic!("{violation}")
        }
    }

    /// Runs `source` with an array over each of the `buffers` as `buffers[i]`, and counts how often V8
    /// collected the whole heap.
    fn collections(
        source: &str,
        buffers: impl FnOnce(&v8::PinScope<'_, '_>) -> Vec<v8::Global<v8::Uint8Array>>,
        then: impl FnOnce(&mut RunIsolate),
    ) -> u32 {
        unsafe extern "C" fn count(
            _: v8::UnsafeRawIsolatePtr,
            _: v8::GCType,
            _: v8::GCCallbackFlags,
            counter: *mut c_void,
        ) {
            // SAFETY: the counter below, which outlives the isolate.
            unsafe { &*counter.cast::<AtomicU32>() }.fetch_add(1, Ordering::Relaxed);
        }
        let counter = AtomicU32::new(0);
        engine::start(engine::abort);
        let program = Program::new("");
        let account = Account::default();
        let running = Running::accept(
            &program.limits,
            crate::heap::Held::default(),
            account,
            false,
            Nobody,
            Grace::USUAL,
        )
        .unwrap();
        let share = running.share().unwrap();
        let mut run = RunIsolate::new(&program, running, share);
        run.isolate.add_gc_prologue_callback(
            count,
            (&raw const counter).cast_mut().cast(),
            v8::GCType::kGCTypeMarkSweepCompact,
        );
        {
            v8::scope!(let scope, &mut run.isolate);
            let context = crate::counts::context(scope);
            let scope = &mut v8::ContextScope::new(scope, context);
            let list = v8::Array::new(scope, 0);
            for (at, buffer) in buffers(scope).into_iter().enumerate() {
                let buffer = v8::Local::new(scope, buffer);
                list.set_index(scope, at as u32, buffer.into());
            }
            let name = v8::String::new(scope, "buffers").unwrap();
            context.global(scope).set(scope, name.into(), list.into());
            let source = v8::String::new(scope, source).unwrap();
            let name = v8::String::empty(scope).into();
            let origin =
                v8::ScriptOrigin::new(scope, name, 0, 0, false, 0, None, false, false, false, None);
            let script = crate::counts::script(scope, source, &origin).unwrap();
            script.run(scope).unwrap();
        }
        let counted = counter.load(Ordering::Relaxed);
        then(&mut run);
        counted
    }

    /// V8 thinks it can free large shared bytes by collecting garbage, unless it knows
    /// `EmptyDeleter` by its address. (<https://github.com/rifty-labs/isotape/issues/8>)
    #[test]
    fn shared_bytes_make_v8_collect_no_garbage() {
        const LEN: usize = 16 << 20;
        const COUNT: usize = 8;
        let work = "const kept = []; for (let i = 0; i < 200000; i++) kept.push({ i });";

        let all: Vec<_> = (0..COUNT)
            .map(|_| SharedBytes::new(&vec![1; LEN]).unwrap())
            .collect();
        let views = |scope: &v8::PinScope<'_, '_>| {
            let view = |bytes| view(scope, bytes).unwrap().unwrap();
            all.iter()
                .map(|bytes| v8::Global::new(scope, view(bytes)))
                .collect()
        };
        assert_eq!(collections(work, views, |_| {}), 0);

        // The same with a deleter V8 does not know. If this is 0, the test above shows nothing any more.
        unsafe extern "C" fn unknown(_: *mut c_void, _: usize, _: *mut c_void) {}
        let mappings: Vec<_> = all
            .iter()
            .map(|bytes| bytes.memory.as_ref().as_ref().unwrap().map().unwrap())
            .collect();
        let counted = |scope: &v8::PinScope<'_, '_>| {
            let array = |start: &NonNull<c_void>| {
                // SAFETY: the mapping stays for good, and nothing else uses it.
                let store = unsafe {
                    let data = std::ptr::null_mut();
                    v8::ArrayBuffer::new_backing_store_from_ptr(start.as_ptr(), LEN, unknown, data)
                };
                let buffer = v8::ArrayBuffer::with_backing_store(scope, &store.make_shared());
                v8::Global::new(scope, v8::Uint8Array::new(scope, buffer, 0, LEN).unwrap())
            };
            mappings.iter().map(array).collect()
        };
        assert!(collections(work, counted, |_| {}) > 0);
    }

    /// A program can let go of the memory, and it stays all the same until the isolate is gone.
    #[test]
    fn v8_does_not_free_shared_bytes() {
        let bytes = SharedBytes::new(&[7; 100_000]).unwrap();
        let views = |scope: &v8::PinScope<'_, '_>| {
            let array = view(scope, &bytes).unwrap().unwrap();
            vec![v8::Global::new(scope, array)]
        };
        let source = "new Uint8Array(buffers.pop().buffer.transfer())[99999] = 9;";
        collections(source, views, |run| {
            let watched = isolate::watched(&run.isolate);
            let views = watched.views.0.borrow();
            let view = views.values().next().unwrap();
            // Twice: the first one may leave the sweeping for later.
            run.collect_garbage();
            run.collect_garbage();
            // SAFETY: the mapping has 100,000 bytes, and no program runs that could write there.
            let last = unsafe {
                let start = view._mapping.as_ref().unwrap().start;
                start.cast::<u8>().add(99_999).read()
            };
            assert_eq!(last, 9);
        });
    }
}
