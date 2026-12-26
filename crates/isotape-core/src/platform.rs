//! What V8 asks of its surroundings: threads, tasks and pages of memory.

use std::ffi::c_void;

use v8::PagePermission;

use crate::{cpp_heap, heap, pages};

struct Platform;

pub(crate) fn new() -> v8::SharedRef<v8::Platform> {
    v8::new_custom_platform(threads(), false, false, Platform).make_shared()
}

/// How many threads V8 gets for itself: one for each processor, and 16 at most. Said here because V8 picks another number
/// for the baseline of `bench` than for us if it is asked to. <https://github.com/rifty-labs/isotape/issues/243>
pub(crate) fn threads() -> u32 {
    // SAFETY: takes a number and gives one. It touches no memory of ours.
    let processors = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    processors.clamp(1, 16) as u32
}

impl v8::PlatformImpl for Platform {
    // V8's tasks for the thread of an isolate, such as a collection of garbage while the
    // program is idle. We have never run them: a program lives too short for that. They must
    // not run here, which can be any thread.
    fn post_task(&self, _isolate: *mut c_void, _task: v8::Task) {}
    fn post_non_nestable_task(&self, _isolate: *mut c_void, _task: v8::Task) {}
    fn post_delayed_task(&self, _isolate: *mut c_void, _task: v8::Task, _seconds: f64) {}
    fn post_non_nestable_delayed_task(&self, _: *mut c_void, _task: v8::Task, _seconds: f64) {}
    fn post_idle_task(&self, _isolate: *mut c_void, _task: v8::IdleTask) {}

    fn wrap_page_allocator(&self) -> bool {
        true
    }

    fn on_allocate_pages(&self, len: usize, _align: usize, permission: PagePermission) -> bool {
        match permission {
            PagePermission::NoAccess => pages::may_reserve(len),
            PagePermission::NoAccessWillJitLater => {
                pages::reserves_for_code();
                true
            }
            _ => true,
        }
    }

    fn on_pages_allocated(&self, start: *mut c_void, len: usize, permission: PagePermission) {
        match permission {
            PagePermission::NoAccess => {
                heap::reserved(start.addr(), len);
                cpp_heap::reserved(start.addr(), len);
                pages::reserved(start.addr(), len);
            }
            PagePermission::NoAccessWillJitLater => {
                // `code` reads there later.
                pages::reserved_for_code(start.expose_provenance(), len);
            }
            _ => {}
        }
    }

    fn on_free_pages(&self, start: *mut c_void, len: usize) {
        cpp_heap::freed(start.addr(), len);
        pages::freed(start.addr());
    }

    fn on_decommit_pages(&self, start: *mut c_void, _len: usize) {
        cpp_heap::closed(start.addr());
    }

    fn on_set_permissions(
        &self,
        start: *mut c_void,
        len: usize,
        permission: PagePermission,
    ) -> bool {
        match permission {
            PagePermission::ReadWrite => heap::may_open(start.addr(), len).unwrap_or_else(|| {
                cpp_heap::opens(start.addr()) || pages::may_open(start.addr(), len)
            }),
            PagePermission::NoAccess => {
                heap::close(start.addr(), len);
                true
            }
            _ => true,
        }
    }
    fn on_recommit_pages(
        &self,
        start: *mut c_void,
        len: usize,
        permission: PagePermission,
    ) -> bool {
        if permission == PagePermission::ReadWriteExecute {
            pages::code_opened(start.addr(), len);
        }
        true
    }
}
