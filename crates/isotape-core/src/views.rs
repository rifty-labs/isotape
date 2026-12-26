//! Looks at every view over an `ArrayBuffer` in an isolate: does it point into its buffer?
//!
//! V8 keeps the address in the view, as a copy of what the buffer has. When it loads a state it works out that copy, and
//! that goes wrong if it has not got the address of the buffer yet: `PostProcessNewJSReceiver` in V8's
//! `src/snapshot/deserializer.cc`. Hot code goes by the copy.

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr;

use crate::{addresses, engine};

/// Whether each view that can still be reached points where its buffer says. Collects all garbage first, and changes
/// the heap, so it is for an isolate that nobody needs afterwards.
pub(crate) fn all_point_into_their_buffers(
    scope: &mut v8::PinScope<'_, '_>,
    context: v8::Local<v8::Context>,
) -> bool {
    // V8 makes a handle for every object.
    v8::scope!(let scope, scope);
    // V8 ends the process if it gets none.
    let buffer = addresses::refuses_nobody(|| v8::ArrayBuffer::new(scope, 64));
    let data_view = v8::DataView::new(scope, buffer, 8, 8);
    let typed_array = v8::Uint8Array::new(scope, buffer, 8, 8).expect("8 is not too long");
    let mut look = Look {
        methods: &METHODS,
        in_data_views: place_of_the_address(&data_view),
        in_typed_arrays: place_of_the_address(&typed_array),
        all_do: Cell::new(true),
    };
    let mut found = Objects([ptr::null_mut(); 3]);
    let isolate: &v8::Isolate = scope;
    // SAFETY: these are V8's own declarations in `include/v8-profiler.h` and `v8-isolate.h`. A `Local` is one
    // pointer. `Look` has the layout of a `QueryObjectPredicate`, and more after it that V8 does not touch. A
    // `std::vector` is three words, all zero while it is empty, and it stays empty: `look_at` returns false.
    unsafe {
        let profiler = get_heap_profiler(isolate.as_raw_isolate_ptr());
        query_objects(profiler, context, &mut look, &mut found);
    }
    assert!(found.0.iter().all(|pointer| pointer.is_null()));
    look.all_do.get()
}

/// V8's `GetContents` gives the address too, but ends the process if that is 0 and the view has a length, and 0 is
/// what a wrong view without an offset has. So we read it where V8 has it: `data_pointer_` and `external_pointer_` in
/// `src/objects/js-array-buffer.h`. `view` is right, and nothing else in it can look like the address.
fn place_of_the_address(view: &v8::ArrayBufferView) -> usize {
    (0..MOST_WORDS)
        .map(|word| word * size_of::<u32>())
        // SAFETY: the search ends at the address, which is part of the object.
        .find(|place| unsafe { read(view, *place) } == view.data())
        .expect("a view has the address of its bytes")
}

/// Only for the case that V8 no longer keeps the address in the view: more than any view has, far less than a page
/// of the heap.
const MOST_WORDS: usize = 32;

/// # Safety
///
/// The view has 8 bytes at `place`.
unsafe fn read(view: &v8::ArrayBufferView, place: usize) -> *mut c_void {
    // SAFETY: a handle is the address of the object with its lowest bit set. V8 stands still meanwhile: we are on its
    // thread and it has no others that move objects outside a collection.
    unsafe {
        let object = ptr::from_ref(view).cast::<*const u8>().read();
        object
            .wrapping_sub(1)
            .wrapping_add(place)
            .cast::<*mut c_void>()
            .read_unaligned()
    }
}

const _: () = assert!(
    engine::is_v8([15, 8, 62, 113]),
    "another V8. If you did not want one, docs/v8-bump.md says under `A build has another V8` where it can come from. Else compare what `views.rs` has of it, see docs/v8-bump.md, then change the numbers"
);

/// V8's class `QueryObjectPredicate`, as C++ lays it out: a pointer to its table of methods, then our own data.
#[repr(C)]
struct Look {
    methods: &'static Methods,
    in_data_views: usize,
    in_typed_arrays: usize,
    all_do: Cell<bool>,
}

/// Two destructors, which V8 never calls, and `Filter`.
#[repr(C)]
struct Methods {
    destructors: [unsafe extern "C" fn(*mut Look); 2],
    filter: unsafe extern "C" fn(*const Look, v8::Local<'static, v8::Object>) -> bool,
}

static METHODS: Methods = Methods {
    destructors: [stays; 2],
    filter: look_at,
};

unsafe extern "C" fn stays(_: *mut Look) {}

/// V8 calls this for each object. It walks through the heap meanwhile, so nothing here may allocate there.
unsafe extern "C" fn look_at(look: *const Look, object: v8::Local<'static, v8::Object>) -> bool {
    let Ok(view) = object.try_cast::<v8::ArrayBufferView>() else {
        return false;
    };
    // Nothing to read: also if the buffer was transferred. A state has no buffers that grow.
    if view.byte_length() == 0 {
        return false;
    }
    // SAFETY: V8 gives back what it was given, which lives in `all_point_into_their_buffers`.
    let look = unsafe { &*look };
    // This version of V8 gets every typed array right. They are looked at in case another does not.
    let place = if view.is_data_view() {
        look.in_data_views
    } else {
        look.in_typed_arrays
    };
    // SAFETY: it is where another object of this kind has its address.
    if unsafe { read(&view, place) } != view.data() {
        look.all_do.set(false);
    }
    false
}

/// `std::vector<v8::Global<v8::Object>>`
#[repr(C)]
struct Objects([*mut c_void; 3]);

// The `v8` crate does not have these, so here they are by their names in C++. Should V8 rename or change one, this does
// not link.
unsafe extern "C" {
    /// `v8::Isolate::GetHeapProfiler()`
    #[link_name = "_ZN2v87Isolate15GetHeapProfilerEv"]
    fn get_heap_profiler(isolate: v8::UnsafeRawIsolatePtr) -> *mut c_void;

    /// `v8::HeapProfiler::QueryObjects(Local<Context>, QueryObjectPredicate*, std::vector<Global<Object>>*)`
    #[link_name = "_ZN2v812HeapProfiler12QueryObjectsENS_5LocalINS_7ContextEEEPNS_20QueryObjectPredicateEPNSt4__Cr6vectorINS_6GlobalINS_6ObjectEEENS6_9allocatorISA_EEEE"]
    fn query_objects(
        profiler: *mut c_void,
        context: v8::Local<v8::Context>,
        predicate: *mut Look,
        found: *mut Objects,
    );
}
