//! Prototype 2: Standalone Native Rust V8 Worker (`rifty-v8-worker`)
//!
//! Eliminates Node.js completely from the worker process and embeds V8 14.x directly
//! via the `v8` crate (with V8 Pointer Compression enabled by default!).
//!
//! Features:
//!  - Prebuilt V8 Startup Snapshot on disk (mmap'd read-only -> instant cold start!)
//!  - Native in-thread Rust host bridge (write, now, random, timerStart, timerClear, exhausted, call)
//!  - Native Rust BinaryHeap timer loop + strict timeout via IsolateHandle::terminate_execution()
//!  - Strict NearHeapLimitCallback (+8 MiB cushion + immediate terminate_execution, no +1 GB overshoot!)
//!  - Direct synchronous SetPromiseRejectCallback (strong Global<Value>, keeps .code + [cause], 0% GC loss)
//!  - Zero-copy Copy-on-Write (memfd + MAP_PRIVATE) 84 MiB template sharing (when sandbox disabled)
//!  - Fresh Isolate mode, Fresh Context Snapshot mode, and Pre-warmed Spare Isolate Pool mode
//!  - Persistent stdin/stdout server mode for end-to-end Node consumer benchmarks

use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::ffi::c_void;
use std::fs;
use std::io::{self, BufRead, Write};
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrd};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use v8::MapFnTo;

// ---------------------------------------------------------------------------
// Clock & /proc/self/status helpers
// ---------------------------------------------------------------------------
static START_INSTANT: OnceLock<Instant> = OnceLock::new();

#[inline]
fn mono_ms() -> f64 {
  START_INSTANT
    .get_or_init(Instant::now)
    .elapsed()
    .as_secs_f64()
    * 1000.0
}

#[inline]
fn epoch_ms() -> f64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .unwrap_or_default()
    .as_secs_f64()
    * 1000.0
}

fn read_proc_kb(key: &str) -> f64 {
  if let Ok(s) = fs::read_to_string("/proc/self/status") {
    for line in s.lines() {
      if let Some(rest) = line.strip_prefix(key) {
        if let Some(num) = rest.split_whitespace().next() {
          if let Ok(kb) = num.parse::<f64>() {
            return kb / 1024.0;
          }
        }
      }
    }
  }
  0.0
}

fn rss_mib() -> f64 {
  read_proc_kb("VmRSS:")
}

fn hwm_mib() -> f64 {
  read_proc_kb("VmHWM:")
}

// ---------------------------------------------------------------------------
// Strict Bounded Rust ArrayBuffer::Allocator (zero external RSS overshoot!)
// ---------------------------------------------------------------------------
struct BoundedAllocState {
  limit: usize,
  used: AtomicUsize,
}

impl BoundedAllocState {
  fn try_reserve(&self, len: usize) -> bool {
    if len == 0 {
      return true;
    }
    let mut cur = self.used.load(AtomicOrd::Relaxed);
    loop {
      if cur.saturating_add(len) > self.limit {
        return false;
      }
      match self
        .used
        .compare_exchange_weak(cur, cur + len, AtomicOrd::Relaxed, AtomicOrd::Relaxed)
      {
        Ok(_) => return true,
        Err(actual) => cur = actual,
      }
    }
  }
}

fn new_bounded_allocator(limit_bytes: usize) -> v8::UniqueRef<v8::Allocator> {
  unsafe extern "C" fn alloc(st: &BoundedAllocState, len: usize) -> *mut c_void {
    if !st.try_reserve(len) {
      return std::ptr::null_mut();
    }
    let p = unsafe { libc::calloc(len.max(1), 1) };
    if p.is_null() {
      st.used.fetch_sub(len, AtomicOrd::Relaxed);
    }
    p
  }
  unsafe extern "C" fn alloc_uninit(st: &BoundedAllocState, len: usize) -> *mut c_void {
    if !st.try_reserve(len) {
      return std::ptr::null_mut();
    }
    let p = unsafe { libc::malloc(len.max(1)) };
    if p.is_null() {
      st.used.fetch_sub(len, AtomicOrd::Relaxed);
    }
    p
  }
  unsafe extern "C" fn free_fn(st: &BoundedAllocState, data: *mut c_void, len: usize) {
    unsafe { libc::free(data) };
    st.used.fetch_sub(len, AtomicOrd::Relaxed);
  }
  unsafe extern "C" fn drop_fn(ptr: *const BoundedAllocState) {
    unsafe { drop(Arc::from_raw(ptr)) };
  }
  unsafe extern "C" fn max_alloc(st: &BoundedAllocState) -> usize {
    st.limit
  }

  static VTABLE: v8::RustAllocatorVtable<BoundedAllocState> = v8::RustAllocatorVtable {
    allocate: alloc,
    allocate_uninitialized: alloc_uninit,
    free: free_fn,
    drop: drop_fn,
    max_allocation_size: Some(max_alloc),
  };

  let handle = Arc::into_raw(Arc::new(BoundedAllocState {
    limit: limit_bytes,
    used: AtomicUsize::new(0),
  }));
  unsafe { v8::new_rust_allocator(handle, &VTABLE) }
}

// ---------------------------------------------------------------------------
// Zero-copy Copy-on-Write Template (memfd + MAP_PRIVATE)
// ---------------------------------------------------------------------------
struct SharedTemplate {
  fd: RawFd,
  size: usize,
}

impl Drop for SharedTemplate {
  fn drop(&mut self) {
    if self.fd >= 0 {
      unsafe {
        libc::close(self.fd);
      }
    }
  }
}

impl SharedTemplate {
  fn create(data: &[u8]) -> Option<Arc<Self>> {
    let name = b"rifty-tpl\0";
    let fd = unsafe { libc::memfd_create(name.as_ptr() as *const libc::c_char, libc::MFD_CLOEXEC) };
    if fd < 0 {
      return None;
    }
    if unsafe { libc::ftruncate(fd, data.len() as libc::off_t) } != 0 {
      unsafe { libc::close(fd) };
      return None;
    }
    let mut written = 0usize;
    while written < data.len() {
      let n = unsafe {
        libc::pwrite(
          fd,
          data.as_ptr().add(written) as *const c_void,
          data.len() - written,
          written as libc::off_t,
        )
      };
      if n <= 0 {
        unsafe { libc::close(fd) };
        return None;
      }
      written += n as usize;
    }
    Some(Arc::new(Self {
      fd,
      size: data.len(),
    }))
  }

  fn map_private_cow(&self) -> Option<v8::UniqueRef<v8::BackingStore>> {
    let ptr = unsafe {
      libc::mmap(
        std::ptr::null_mut(),
        self.size,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_PRIVATE,
        self.fd,
        0,
      )
    };
    if ptr == libc::MAP_FAILED {
      return None;
    }
    unsafe extern "C" fn munmap_deleter(data: *mut c_void, len: usize, _deleter_data: *mut c_void) {
      if !data.is_null() && len > 0 {
        unsafe {
          libc::munmap(data, len);
        }
      }
    }
    let bs = unsafe {
      v8::ArrayBuffer::new_backing_store_from_ptr(
        ptr,
        self.size,
        munmap_deleter,
        std::ptr::null_mut(),
      )
    };
    Some(bs)
  }
}

// ---------------------------------------------------------------------------
// Per-isolate RunState (stored in isolate slot)
// ---------------------------------------------------------------------------
#[derive(Clone, Debug)]
struct TimerEntry {
  id: i32,
  due_ms: f64,
  interval_ms: f64,
  repeat: bool,
  seq: u64,
}

impl Eq for TimerEntry {}
impl PartialEq for TimerEntry {
  fn eq(&self, other: &Self) -> bool {
    self.due_ms.to_bits() == other.due_ms.to_bits() && self.seq == other.seq
  }
}
impl Ord for TimerEntry {
  fn cmp(&self, other: &Self) -> Ordering {
    // Min-heap by due_ms, then seq
    other
      .due_ms
      .total_cmp(&self.due_ms)
      .then_with(|| other.seq.cmp(&self.seq))
  }
}
impl PartialOrd for TimerEntry {
  fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
    Some(self.cmp(other))
  }
}

struct OutputBuf {
  cap: usize,
  kept: usize,
  truncated: bool,
  out: Vec<u8>,
  err: Vec<u8>,
}

impl OutputBuf {
  fn new(cap: usize) -> Self {
    Self {
      cap,
      kept: 0,
      truncated: false,
      out: Vec::new(),
      err: Vec::new(),
    }
  }

  fn write(&mut self, fd: i32, bytes: &[u8]) {
    let room = self.cap.saturating_sub(self.kept);
    if bytes.len() > room {
      self.truncated = true;
    }
    let take = room.min(bytes.len());
    if take == 0 {
      return;
    }
    if fd == 1 {
      self.out.extend_from_slice(&bytes[..take]);
    } else {
      self.err.extend_from_slice(&bytes[..take]);
    }
    self.kept += take;
  }
}

struct PendingRejection {
  promise: v8::Global<v8::Promise>,
  reason: v8::Global<v8::Value>,
}

struct RunState {
  origin_mono_ms: f64,
  time_origin_epoch_ms: f64,
  allow_sab: bool,
  host_functions: Vec<String>,
  output: OutputBuf,
  timer_gen: u64,
  active_timers: HashMap<i32, u64>,
  timer_heap: BinaryHeap<TimerEntry>,
  pending_rejections: Vec<PendingRejection>,
  oom: Arc<AtomicBool>,
  timed_out: Arc<AtomicBool>,
  import_gap_hit: bool,
}

impl RunState {
  fn new(max_output_bytes: usize, allow_sab: bool) -> Self {
    Self {
      origin_mono_ms: mono_ms(),
      time_origin_epoch_ms: epoch_ms(),
      allow_sab,
      host_functions: Vec::new(),
      output: OutputBuf::new(max_output_bytes),
      timer_gen: 0,
      active_timers: HashMap::new(),
      timer_heap: BinaryHeap::new(),
      pending_rejections: Vec::new(),
      oom: Arc::new(AtomicBool::new(false)),
      timed_out: Arc::new(AtomicBool::new(false)),
      import_gap_hit: false,
    }
  }
}

struct StateSlot(RefCell<RunState>);

fn with_state<R>(scope: &v8::PinScope<'_, '_>, f: impl FnOnce(&mut RunState) -> R) -> Option<R> {
  scope
    .get_slot::<StateSlot>()
    .map(|slot| f(&mut slot.0.borrow_mut()))
}

// ---------------------------------------------------------------------------
// Native Rust Host Bridge Callbacks (registered in V8 ExternalReferences!)
// ---------------------------------------------------------------------------
fn refuse_guest(scope: &mut v8::PinScope<'_, '_>, msg: &str) {
  let full = format!("isolate-host bridge: {msg}");
  let s = v8::String::new(scope, &full).unwrap();
  let err = v8::Exception::type_error(scope, s);
  scope.throw_exception(err);
}

fn bridge_write(
  scope: &mut v8::PinScope<'_, '_>,
  args: v8::FunctionCallbackArguments,
  _rv: v8::ReturnValue,
) {
  let fd_val = args.get(0);
  if !fd_val.is_int32() {
    refuse_guest(scope, "write: fd must be 1 or 2");
    return;
  }
  let fd = fd_val.int32_value(scope).unwrap_or(0);
  if fd != 1 && fd != 2 {
    refuse_guest(scope, "write: fd must be 1 or 2");
    return;
  }
  let bytes_val = args.get(1);
  let Ok(view) = v8::Local::<v8::Uint8Array>::try_from(bytes_val) else {
    refuse_guest(scope, "write: bytes must be a Uint8Array");
    return;
  };
  let len = view.byte_length();
  if len == 0 {
    return;
  }
  let data_ptr = view.data();
  if !data_ptr.is_null() {
    let slice = unsafe { std::slice::from_raw_parts(data_ptr as *const u8, len) };
    with_state(scope, |st| st.output.write(fd, slice));
  } else {
    let mut stack = [0u8; 128];
    if len <= stack.len() {
      view.copy_contents(&mut stack[..len]);
      with_state(scope, |st| st.output.write(fd, &stack[..len]));
    } else {
      let mut tmp = vec![0u8; len];
      view.copy_contents(&mut tmp);
      with_state(scope, |st| st.output.write(fd, &tmp));
    }
  }
}

fn bridge_now(
  scope: &mut v8::PinScope<'_, '_>,
  _args: v8::FunctionCallbackArguments,
  mut rv: v8::ReturnValue,
) {
  let origin = scope
    .get_slot::<StateSlot>()
    .map(|s| s.0.borrow().origin_mono_ms)
    .unwrap_or(0.0);
  rv.set_double(mono_ms() - origin);
}

fn bridge_random(
  scope: &mut v8::PinScope<'_, '_>,
  args: v8::FunctionCallbackArguments,
  mut rv: v8::ReturnValue,
) {
  let v = args.get(0);
  if !v.is_number() {
    refuse_guest(scope, "random: length must be an integer in 0..65536");
    return;
  }
  let dn = v.number_value(scope).unwrap_or(-1.0);
  let n = dn as i32;
  if dn != (n as f64) || !(0..=65536).contains(&n) {
    refuse_guest(scope, "random: length must be an integer in 0..65536");
    return;
  }
  let n = n as usize;
  let ab = v8::ArrayBuffer::new(scope, n);
  if n > 0 {
    if let Some(ptr) = ab.data() {
      let ptr = ptr.as_ptr() as *mut u8;
      let mut got = 0usize;
      while got < n {
        let r = unsafe { libc::getrandom(ptr.add(got) as *mut c_void, n - got, 0) };
        if r < 0 {
          let e = io::Error::last_os_error();
          if e.kind() == io::ErrorKind::Interrupted {
            continue;
          }
          refuse_guest(scope, "random failed");
          return;
        }
        got += r as usize;
      }
    }
  }
  let u8arr = v8::Uint8Array::new(scope, ab, 0, n).unwrap();
  rv.set(u8arr.into());
}

fn bridge_timer_start(
  scope: &mut v8::PinScope<'_, '_>,
  args: v8::FunctionCallbackArguments,
  _rv: v8::ReturnValue,
) {
  let id = match args.get(0).int32_value(scope) {
    Some(v) if v >= 1 => v,
    _ => {
      refuse_guest(scope, "timerStart: invalid id");
      return;
    }
  };
  let ms = match args.get(1).number_value(scope) {
    Some(v) if (0.0..=2147483647.0).contains(&v) => v,
    _ => {
      refuse_guest(scope, "timerStart: invalid ms");
      return;
    }
  };
  let repeat = args.get(2).boolean_value(scope);
  with_state(scope, |st| {
    st.timer_gen += 1;
    let seq = st.timer_gen;
    st.active_timers.insert(id, seq);
    let due_ms = if ms == 0.0 { mono_ms() } else { mono_ms() + ms };
    st.timer_heap.push(TimerEntry {
      id,
      due_ms,
      interval_ms: ms,
      repeat,
      seq,
    });
  });
}

fn bridge_timer_clear(
  scope: &mut v8::PinScope<'_, '_>,
  args: v8::FunctionCallbackArguments,
  _rv: v8::ReturnValue,
) {
  if let Some(id) = args.get(0).int32_value(scope) {
    with_state(scope, |st| {
      st.active_timers.remove(&id);
    });
  }
}

fn bridge_exhausted(
  scope: &mut v8::PinScope<'_, '_>,
  _args: v8::FunctionCallbackArguments,
  _rv: v8::ReturnValue,
) {
  with_state(scope, |st| {
    st.oom.store(true, AtomicOrd::Release);
  });
  scope.terminate_execution();
}

fn bridge_call(
  scope: &mut v8::PinScope<'_, '_>,
  _args: v8::FunctionCallbackArguments,
  _rv: v8::ReturnValue,
) {
  refuse_guest(scope, "call: no host functions");
}

fn bridge_get_time_origin(
  scope: &mut v8::PinScope<'_, '_>,
  _args: v8::FunctionCallbackArguments,
  mut rv: v8::ReturnValue,
) {
  let val = with_state(scope, |st| st.time_origin_epoch_ms).unwrap_or(0.0);
  rv.set_double(val);
}

fn bridge_get_allow_sab(
  scope: &mut v8::PinScope<'_, '_>,
  _args: v8::FunctionCallbackArguments,
  mut rv: v8::ReturnValue,
) {
  let val = with_state(scope, |st| st.allow_sab).unwrap_or(true);
  rv.set_bool(val);
}

fn bridge_get_functions(
  scope: &mut v8::PinScope<'_, '_>,
  _args: v8::FunctionCallbackArguments,
  mut rv: v8::ReturnValue,
) {
  let names: Vec<String> = with_state(scope, |st| st.host_functions.clone()).unwrap_or_default();
  let arr = v8::Array::new(scope, names.len() as i32);
  for (i, name) in names.iter().enumerate() {
    let s = v8::String::new(scope, name).unwrap();
    arr.set_index(scope, i as u32, s.into());
  }
  rv.set(arr.into());
}

struct SyncRefs(&'static [v8::ExternalReference]);
unsafe impl Send for SyncRefs {}
unsafe impl Sync for SyncRefs {}

fn external_references() -> Cow<'static, [v8::ExternalReference]> {
  static REFS: OnceLock<SyncRefs> = OnceLock::new();
  let slice = REFS
    .get_or_init(|| {
      SyncRefs(Box::leak(Box::new([
        v8::ExternalReference {
          function: bridge_write.map_fn_to(),
        },
        v8::ExternalReference {
          function: bridge_now.map_fn_to(),
        },
        v8::ExternalReference {
          function: bridge_random.map_fn_to(),
        },
        v8::ExternalReference {
          function: bridge_timer_start.map_fn_to(),
        },
        v8::ExternalReference {
          function: bridge_timer_clear.map_fn_to(),
        },
        v8::ExternalReference {
          function: bridge_exhausted.map_fn_to(),
        },
        v8::ExternalReference {
          function: bridge_call.map_fn_to(),
        },
        v8::ExternalReference {
          function: bridge_get_time_origin.map_fn_to(),
        },
        v8::ExternalReference {
          function: bridge_get_allow_sab.map_fn_to(),
        },
        v8::ExternalReference {
          function: bridge_get_functions.map_fn_to(),
        },
        v8::ExternalReference {
          pointer: std::ptr::null_mut(),
        },
      ])))
    })
    .0;
  Cow::Borrowed(slice)
}

fn install_native_bridge(scope: &mut v8::PinScope<'_, '_>) {
  let tmpl = v8::ObjectTemplate::new(scope);
  macro_rules! set_fn {
    ($name:expr, $cb:expr) => {{
      let k = v8::String::new(scope, $name).unwrap();
      let f = v8::FunctionTemplate::new(scope, $cb);
      tmpl.set(k.into(), f.into());
    }};
  }
  set_fn!("write", bridge_write);
  set_fn!("now", bridge_now);
  set_fn!("random", bridge_random);
  set_fn!("timerStart", bridge_timer_start);
  set_fn!("timerClear", bridge_timer_clear);
  set_fn!("exhausted", bridge_exhausted);
  set_fn!("call", bridge_call);

  macro_rules! set_getter {
    ($name:expr, $cb:expr) => {{
      let k = v8::String::new(scope, $name).unwrap();
      let g = v8::FunctionTemplate::new(scope, $cb);
      tmpl.set_accessor_property(k.into(), Some(g), None, v8::PropertyAttribute::NONE);
    }};
  }
  set_getter!("timeOrigin", bridge_get_time_origin);
  set_getter!("allowSharedArrayBuffer", bridge_get_allow_sab);
  set_getter!("functions", bridge_get_functions);

  let obj = tmpl.new_instance(scope).unwrap();
  obj.set_integrity_level(scope, v8::IntegrityLevel::Frozen);
  let global = scope.get_current_context().global(scope);
  let k = v8::String::new(scope, "__riftyIsolateHost").unwrap();
  global.define_own_property(scope, k.into(), obj.into(), v8::PropertyAttribute::NONE);
}

// ---------------------------------------------------------------------------
// V8 Callbacks: PromiseReject, NearHeapLimit, OOMError
// ---------------------------------------------------------------------------
extern "C" fn promise_reject_cb(msg: v8::PromiseRejectMessage) {
  v8::callback_scope!(unsafe scope, &msg);
  let event = msg.get_event();
  let promise = msg.get_promise();
  match event {
    v8::PromiseRejectEvent::PromiseRejectWithNoHandler => {
      if let Some(val) = msg.get_value() {
        let gp = v8::Global::new(scope, promise);
        let gr = v8::Global::new(scope, val);
        if let Some(slot) = scope.get_slot::<StateSlot>() {
          slot.0.borrow_mut().pending_rejections.push(PendingRejection {
            promise: gp,
            reason: gr,
          });
        }
      }
    }
    v8::PromiseRejectEvent::PromiseHandlerAddedAfterReject => {
      if let Some(slot) = scope.get_slot::<StateSlot>() {
        let mut st = slot.0.borrow_mut();
        if let Some(pos) = st
          .pending_rejections
          .iter()
          .position(|item| v8::Local::new(scope, &item.promise) == promise)
        {
          st.pending_rejections.remove(pos);
        }
      }
    }
    _ => {}
  }
}

struct NearHeapData {
  handle: v8::IsolateHandle,
  oom: Arc<AtomicBool>,
}

unsafe extern "C" fn near_heap_limit_cb(
  data: *mut c_void,
  current_heap_limit: usize,
  _initial_heap_limit: usize,
) -> usize {
  let info = unsafe { &*(data as *const NearHeapData) };
  info.oom.store(true, AtomicOrd::Release);
  info.handle.terminate_execution();
  // Tiny 8 MiB cushion ONLY to unwind cleanly — never isolated-vm's +1024 MiB!
  current_heap_limit + 8 * 1024 * 1024
}

unsafe extern "C" fn oom_error_cb(location: *const libc::c_char, details: &v8::OomDetails) {
  let loc = if location.is_null() {
    "?"
  } else {
    unsafe { std::ffi::CStr::from_ptr(location) }
      .to_str()
      .unwrap_or("?")
  };
  eprintln!(
    "[rust-v8] OOMErrorHandler ({loc}, heap={}) VmHWM={:.1} MiB",
    details.is_heap_oom,
    hwm_mib()
  );
  unsafe { libc::_exit(137) };
}

// ---------------------------------------------------------------------------
// Snapshot-compatible guest.js transformer
// ---------------------------------------------------------------------------
fn transform_guest_source(src: &str, prewarm: bool) -> String {
  let mut s = src
    .replace(
      "  var ModuleCtor = WebAssembly.Module;",
      "  var ModuleCtor;\n  function __bindZlibWasm() { if (!ModuleCtor) ModuleCtor = WebAssembly.Module; }\n  if (typeof WebAssembly !== \"undefined\") __bindZlibWasm();",
    )
    .replace(
      "  var InstanceCtor = WebAssembly.Instance;\n  var ModuleCtor2 = WebAssembly.Module;\n  var instanceExports = Object.getOwnPropertyDescriptor(WebAssembly.Instance.prototype, \"exports\")?.get;\n  var memoryBuffer = Object.getOwnPropertyDescriptor(WebAssembly.Memory.prototype, \"buffer\")?.get;",
      "  var InstanceCtor, ModuleCtor2, instanceExports, memoryBuffer;\n  function __bindAdaWasm() {\n    if (InstanceCtor) return;\n    __bindZlibWasm();\n    InstanceCtor = WebAssembly.Instance;\n    ModuleCtor2 = WebAssembly.Module;\n    instanceExports = Object.getOwnPropertyDescriptor(WebAssembly.Instance.prototype, \"exports\")?.get;\n    memoryBuffer = Object.getOwnPropertyDescriptor(WebAssembly.Memory.prototype, \"buffer\")?.get;\n  }\n  if (typeof WebAssembly !== \"undefined\") __bindAdaWasm();\n  globalThis.__riftyBindWasm = __bindAdaWasm;",
    )
    .replace(
      "  initSync();\n  function lexCjsStaticExports(source, id) {",
      "  if (typeof WebAssembly !== \"undefined\") initSync();\n  function lexCjsStaticExports(source, id) {\n    initSync();",
    )
    .replace(
      "  function setUp() {",
      "  function setUp() {\n    if (typeof WebAssembly !== \"undefined\" && typeof globalThis.__riftyBindWasm === \"function\") { globalThis.__riftyBindWasm(); delete globalThis.__riftyBindWasm; }",
    );

  if prewarm {
    s = s
      .replace(
        "    for (const [name, value] of Object.entries(streaming))\n      Object.defineProperty(WebAssembly, name, {",
        "    globalThis.__riftyInstallWasmCeilings = () => {\n      for (const [name, value] of Object.entries(streaming))\n        Object.defineProperty(WebAssembly, name, { value, writable: true, enumerable: true, configurable: true });\n    };\n    if (typeof WebAssembly !== \"undefined\") for (const [name, value] of Object.entries(streaming))\n      Object.defineProperty(WebAssembly, name, {",
      )
      .replace(
        "    installWebAssemblyHold({ Function, WebAssembly }, () => isNodeProcessExiting(riftyProcess));",
        "    if (typeof WebAssembly !== \"undefined\") installWebAssemblyHold({ Function, WebAssembly }, () => isNodeProcessExiting(riftyProcess));",
      )
      .replace(
        "  function setUp() {\n    if (typeof WebAssembly !== \"undefined\" && typeof globalThis.__riftyBindWasm === \"function\") { globalThis.__riftyBindWasm(); delete globalThis.__riftyBindWasm; }",
        "  var __prewarmed = false;\n  var __evalGlobalsInstalled = false;\n  function setUp() {\n    if (typeof WebAssembly !== \"undefined\" && typeof globalThis.__riftyBindWasm === \"function\") { globalThis.__riftyBindWasm(); delete globalThis.__riftyBindWasm; }\n    if (__prewarmed) {\n      if (typeof globalThis.__riftyInstallWasmCeilings === \"function\") { globalThis.__riftyInstallWasmCeilings(); delete globalThis.__riftyInstallWasmCeilings; }\n      installWebAssemblyHold({ Function, WebAssembly }, () => isNodeProcessExiting(riftyProcess));\n      const fns = bridge.functions ?? [];\n      if (fns.length > 0) installHostModule(fns, callsOpen);\n      return;\n    }",
      )
      .replace(
        "  function installEvalBuiltinGlobals() {",
        "  function installEvalBuiltinGlobals() {\n    if (__evalGlobalsInstalled) return;\n    __evalGlobalsInstalled = true;",
      )
      .replace(
        "  Object.defineProperty(globalThis, \"__riftyGuest\", {",
        "  setUp(); __prewarmed = true; installEvalBuiltinGlobals();\n  Object.defineProperty(globalThis, \"__riftyGuest\", {",
      );
  }
  s
}

// ---------------------------------------------------------------------------
// Build Snapshot Blob
// ---------------------------------------------------------------------------
fn build_snapshot(guest_source: &str, prewarm: bool, keep_code: bool, already_transformed: bool) -> (Vec<u8>, f64) {
  let t0 = mono_ms();
  let transformed = if already_transformed {
    guest_source.to_string()
  } else {
    transform_guest_source(guest_source, prewarm)
  };
  let mut isolate = v8::Isolate::snapshot_creator(Some(external_references()), None);
  isolate.set_slot(StateSlot(RefCell::new(RunState::new(1024 * 1024, true))));

  {
    v8::scope!(let hs, &mut isolate);
    let default_ctx = v8::Context::new(hs, Default::default());
    hs.set_default_context(default_ctx);

    let guest_ctx = v8::Context::new(hs, Default::default());
    {
      let scope = &mut v8::ContextScope::new(hs, guest_ctx);
      install_native_bridge(scope);

      v8::tc_scope!(let tc, scope);
      let code_str = v8::String::new(tc, &transformed).unwrap();
      let script = v8::Script::compile(tc, code_str, None).expect("snapshot compile failed");
      if script.run(tc).is_none() {
        let msg = tc
          .exception()
          .and_then(|e| e.to_string(tc))
          .map(|s| s.to_rust_string_lossy(tc))
          .unwrap_or_else(|| "unknown error".into());
        panic!("snapshot boot failed: {msg}");
      }
      tc.perform_microtask_checkpoint();
    }
    hs.add_context(guest_ctx);
  }

  let handling = if keep_code {
    v8::FunctionCodeHandling::Keep
  } else {
    v8::FunctionCodeHandling::Clear
  };
  let blob = isolate.create_blob(handling).expect("create_blob failed");
  let bytes = blob.to_vec();
  (bytes, mono_ms() - t0)
}

// ---------------------------------------------------------------------------
// Core Run Engine
// ---------------------------------------------------------------------------
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Timings {
  isolate: f64,
  context: f64,
  template_map: f64,
  run: f64,
  dispose: f64,
  total: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RunResult {
  stdout: String,
  stderr: String,
  #[serde(rename = "exitCode")]
  exit_code: Option<i32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  termination: Option<String>,
  #[serde(skip_serializing_if = "std::ops::Not::not")]
  truncated: bool,
  timings: Timings,
}

struct RunOpts<'a> {
  code: &'a str,
  memory_limit_mb: usize,
  timeout_ms: u64,
  max_output_bytes: usize,
  template: Option<Arc<SharedTemplate>>,
  trim_malloc: bool,
}

fn deliver_rejections(
  scope: &mut v8::PinScope<'_, '_>,
  fn_rej: v8::Local<v8::Function>,
  oom: &AtomicBool,
  timed_out: &AtomicBool,
) {
  loop {
    let batch: Vec<PendingRejection> =
      with_state(scope, |st| std::mem::take(&mut st.pending_rejections)).unwrap_or_default();
    if batch.is_empty() {
      break;
    }
    for item in batch {
      if oom.load(AtomicOrd::Acquire) || timed_out.load(AtomicOrd::Acquire) {
        return;
      }
      let reason = v8::Local::new(scope, &item.reason);
      let undef: v8::Local<v8::Value> = v8::undefined(scope).into();
      v8::tc_scope!(let tc, scope);
      let _ = fn_rej.call(tc, undef, &[reason]);
      tc.perform_microtask_checkpoint();
    }
  }
}

fn run_in_context(
  scope: &mut v8::PinScope<'_, '_>,
  iso_handle: v8::IsolateHandle,
  opts: &RunOpts<'_>,
  timings: &mut Timings,
) -> (String, String, Option<i32>, Option<String>, bool) {
  let global = scope.get_current_context().global(scope);

  // Update performance.timeOrigin to THIS call's epoch
  let time_origin = with_state(scope, |st| st.time_origin_epoch_ms).unwrap_or(0.0);
  let perf_k = v8::String::new(scope, "performance").unwrap();
  if let Some(pv) = global.get(scope, perf_k.into()) {
    if let Ok(perf) = v8::Local::<v8::Object>::try_from(pv) {
      let tk = v8::String::new(scope, "timeOrigin").unwrap();
      let tv = v8::Number::new(scope, time_origin);
      perf.define_own_property(
        scope,
        tk.into(),
        tv.into(),
        v8::PropertyAttribute::READ_ONLY | v8::PropertyAttribute::DONT_DELETE,
      );
    }
  }

  // Optional zero-copy CoW template injection
  if let Some(ref tpl) = opts.template {
    let tt0 = mono_ms();
    if let Some(bs) = tpl.map_private_cow() {
      let shared = bs.make_shared();
      let ab = v8::ArrayBuffer::with_backing_store(scope, &shared);
      let u8arr = v8::Uint8Array::new(scope, ab, 0, tpl.size).unwrap();
      let k = v8::String::new(scope, "__tpl").unwrap();
      global.set(scope, k.into(), u8arr.into());
    }
    timings.template_map = mono_ms() - tt0;
  }

  let guest_k = v8::String::new(scope, "__riftyGuest").unwrap();
  let guest = v8::Local::<v8::Object>::try_from(global.get(scope, guest_k.into()).unwrap()).unwrap();
  fn get_fn<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    guest: v8::Local<v8::Object>,
    name: &str,
  ) -> v8::Local<'s, v8::Function> {
    let k = v8::String::new(scope, name).unwrap();
    v8::Local::<v8::Function>::try_from(guest.get(scope, k.into()).unwrap()).unwrap()
  }
  let fn_run = get_fn(scope, guest, "run");
  let fn_fire = get_fn(scope, guest, "fire");
  let fn_rej = get_fn(scope, guest, "rejection");
  let fn_status = get_fn(scope, guest, "status");
  global.delete(scope, guest_k.into());

  let (oom, timed_out) = with_state(scope, |st| (st.oom.clone(), st.timed_out.clone())).unwrap();

  // Watchdog thread for hard timeout termination
  let done_pair = Arc::new((Mutex::new(false), Condvar::new()));
  let done_pair_wd = done_pair.clone();
  let timed_out_wd = timed_out.clone();
  let timeout_dur = Duration::from_millis(opts.timeout_ms);
  let wd = thread::spawn(move || {
    let (mu, cv) = &*done_pair_wd;
    let guard = mu.lock().unwrap();
    let (guard, _wait_res) = cv.wait_timeout_while(guard, timeout_dur, |d| !*d).unwrap();
    if !*guard {
      timed_out_wd.store(true, AtomicOrd::Release);
      iso_handle.terminate_execution();
    }
  });

  let deadline_ms = mono_ms() + opts.timeout_ms as f64;
  let tr0 = mono_ms();

  let (exit_code, termination) = {
    let undef: v8::Local<v8::Value> = v8::undefined(scope).into();
    let arg: v8::Local<v8::Value> = v8::String::new(scope, opts.code).unwrap().into();

    let run_promise: Option<v8::Local<v8::Promise>> = {
      v8::tc_scope!(let tc, scope);
      fn_run
        .call(tc, undef, &[arg])
        .and_then(|v| v8::Local::<v8::Promise>::try_from(v).ok())
    };
    scope.perform_microtask_checkpoint();
    deliver_rejections(scope, fn_rej, &oom, &timed_out);

    if let Some(promise) = run_promise {
      while !oom.load(AtomicOrd::Acquire)
        && !timed_out.load(AtomicOrd::Acquire)
        && promise.state() == v8::PromiseState::Pending
      {
        let now = mono_ms();
        let mut did_work = false;
        loop {
          let due_item = with_state(scope, |st| {
            while let Some(top) = st.timer_heap.peek() {
              if st.active_timers.get(&top.id) != Some(&top.seq) {
                st.timer_heap.pop();
                continue;
              }
              if top.due_ms <= now {
                let item = st.timer_heap.pop().unwrap();
                if !item.repeat {
                  st.active_timers.remove(&item.id);
                }
                return Some(item);
              }
              break;
            }
            None
          })
          .flatten();

          let Some(item) = due_item else {
            break;
          };
          let tick_start = mono_ms();
          let tid: v8::Local<v8::Value> = v8::Integer::new(scope, item.id).into();
          {
            v8::tc_scope!(let tc, scope);
            let _ = fn_fire.call(tc, undef, &[tid]);
          }
          scope.perform_microtask_checkpoint();
          deliver_rejections(scope, fn_rej, &oom, &timed_out);
          if item.repeat {
            with_state(scope, |st| {
              if st.active_timers.get(&item.id) == Some(&item.seq) {
                let next_delay = (tick_start + item.interval_ms - mono_ms()).ceil().max(1.0);
                st.timer_heap.push(TimerEntry {
                  id: item.id,
                  due_ms: mono_ms() + next_delay,
                  interval_ms: item.interval_ms,
                  repeat: true,
                  seq: item.seq,
                });
              }
            });
          }
          did_work = true;
          if oom.load(AtomicOrd::Acquire)
            || timed_out.load(AtomicOrd::Acquire)
            || promise.state() != v8::PromiseState::Pending
          {
            break;
          }
        }

        if did_work || promise.state() != v8::PromiseState::Pending {
          continue;
        }

        let next_due = with_state(scope, |st| {
          while let Some(top) = st.timer_heap.peek() {
            if st.active_timers.get(&top.id) != Some(&top.seq) {
              st.timer_heap.pop();
              continue;
            }
            return Some(top.due_ms);
          }
          None
        })
        .flatten();

        let target = next_due.map(|d| d.min(deadline_ms)).unwrap_or(deadline_ms);
        let wait_ms = target - mono_ms();
        if wait_ms <= 0.0 {
          if mono_ms() >= deadline_ms {
            timed_out.store(true, AtomicOrd::Release);
            break;
          }
          continue;
        }
        // Sleep in small slices (max 10ms) so platform tasks / termination are responsive
        thread::sleep(Duration::from_micros((wait_ms.min(10.0) * 1000.0) as u64));
      }

      if oom.load(AtomicOrd::Acquire) {
        (None, Some("memory".to_string()))
      } else if timed_out.load(AtomicOrd::Acquire) {
        (None, Some("timeout".to_string()))
      } else if promise.state() == v8::PromiseState::Fulfilled {
        let mut val = promise.result(scope);
        deliver_rejections(scope, fn_rej, &oom, &timed_out);
        let nat_str = v8::String::new(scope, "isolate-host:natural-exit").unwrap();
        while val.is_string() && val.strict_equals(nat_str.into()) {
          v8::tc_scope!(let tc, scope);
          match fn_status.call(tc, undef, &[]) {
            Some(v) => val = v,
            None => {
              val = v8::Integer::new(tc, 1).into();
              break;
            }
          }
          tc.perform_microtask_checkpoint();
          deliver_rejections(tc, fn_rej, &oom, &timed_out);
        }
        let code = val
          .int32_value(scope)
          .filter(|&c| (0..=255).contains(&c))
          .unwrap_or(1);
        (Some(code), None)
      } else {
        (Some(1), None)
      }
    } else if oom.load(AtomicOrd::Acquire) {
      (None, Some("memory".to_string()))
    } else if timed_out.load(AtomicOrd::Acquire) {
      (None, Some("timeout".to_string()))
    } else {
      (Some(1), None)
    }
  };
  timings.run = mono_ms() - tr0;

  {
    let (mu, cv) = &*done_pair;
    *mu.lock().unwrap() = true;
    cv.notify_one();
  }
  let _ = wd.join();

  let (out_str, err_str, truncated) = with_state(scope, |st| {
    st.pending_rejections.clear();
    let o = String::from_utf8_lossy(&st.output.out).into_owned();
    let e = String::from_utf8_lossy(&st.output.err).into_owned();
    (o, e, st.output.truncated)
  })
  .unwrap_or_default();

  (out_str, err_str, exit_code, termination, truncated)
}

fn run_fresh_isolate(snap: &'static [u8], opts: &RunOpts<'_>) -> RunResult {
  let t_total0 = mono_ms();
  let mut timings = Timings {
    isolate: 0.0,
    context: 0.0,
    template_map: 0.0,
    run: 0.0,
    dispose: 0.0,
    total: 0.0,
  };

  let t0 = mono_ms();
  let limit_bytes = opts.memory_limit_mb * 1024 * 1024;
  let young_bytes = (opts.memory_limit_mb / 8).clamp(2, 16) * 1024 * 1024;
  let params = v8::CreateParams::default()
    .snapshot_blob(snap.into())
    .external_references(external_references())
    .array_buffer_allocator(new_bounded_allocator(limit_bytes))
    .set_max_old_generation_size_in_bytes(limit_bytes)
    .set_max_young_generation_size_in_bytes(young_bytes);

  let mut isolate = v8::Isolate::new(params);
  let state = RunState::new(opts.max_output_bytes, true);
  let oom_arc = state.oom.clone();
  let iso_handle = isolate.thread_safe_handle();
  let near_data = Box::into_raw(Box::new(NearHeapData {
    handle: iso_handle.clone(),
    oom: oom_arc,
  }));

  isolate.set_slot(StateSlot(RefCell::new(state)));
  isolate.set_oom_error_handler(oom_error_cb);
  isolate.add_near_heap_limit_callback(near_heap_limit_cb, near_data as *mut c_void);
  isolate.set_promise_reject_callback(promise_reject_cb);
  timings.isolate = mono_ms() - t0;

  let (stdout, stderr, exit_code, termination, truncated) = {
    v8::scope!(let hs, &mut isolate);
    let tc0 = mono_ms();
    let ctx = v8::Context::from_snapshot(hs, 0, Default::default())
      .expect("Context::from_snapshot failed");
    timings.context = mono_ms() - tc0;
    let scope = &mut v8::ContextScope::new(hs, ctx);
    run_in_context(scope, iso_handle, opts, &mut timings)
  };

  let td0 = mono_ms();
  drop(isolate);
  unsafe {
    drop(Box::from_raw(near_data));
  }
  if opts.trim_malloc {
    unsafe {
      libc::malloc_trim(0);
    }
  }
  timings.dispose = mono_ms() - td0;
  timings.total = mono_ms() - t_total0;

  RunResult {
    stdout,
    stderr,
    exit_code,
    termination,
    truncated,
    timings,
  }
}

// Mode D: Pre-warmed Spare Fresh Isolate Pool!
// Background worker threads pre-deserialize a 100% FRESH isolate + context from the snapshot
// BEFORE a request arrives, return the result BEFORE disposing, and re-warm the next fresh isolate.
// Isolation = 100% identical to Fresh Isolate per call; critical-path latency = ONLY `run`!
struct SpareJob {
  code: String,
  timeout_ms: u64,
  reply: mpsc::SyncSender<RunResult>,
}

struct SparePool {
  tx: mpsc::Sender<SpareJob>,
}

impl SparePool {
  fn new(snap: &'static [u8], memory_limit_mb: usize, spares: usize) -> Self {
    let (tx, rx) = mpsc::channel::<SpareJob>();
    let rx = Arc::new(Mutex::new(rx));
    let ready_count = Arc::new((Mutex::new(0usize), Condvar::new()));
    for _ in 0..spares {
      let rx = rx.clone();
      let ready_count = ready_count.clone();
      thread::spawn(move || {
        let mut signaled_first = false;
        loop {
          let limit_bytes = memory_limit_mb * 1024 * 1024;
          let young_bytes = (memory_limit_mb / 8).clamp(2, 16) * 1024 * 1024;
          let params = v8::CreateParams::default()
            .snapshot_blob(snap.into())
            .external_references(external_references())
            .array_buffer_allocator(new_bounded_allocator(limit_bytes))
            .set_max_old_generation_size_in_bytes(limit_bytes)
            .set_max_young_generation_size_in_bytes(young_bytes);
          let mut isolate = v8::Isolate::new(params);
          let iso_handle = isolate.thread_safe_handle();
          let state = RunState::new(1024 * 1024, true);
          let oom_arc = state.oom.clone();
          let near_data = Box::into_raw(Box::new(NearHeapData {
            handle: iso_handle.clone(),
            oom: oom_arc,
          }));
          isolate.set_slot(StateSlot(RefCell::new(state)));
          isolate.set_oom_error_handler(oom_error_cb);
          isolate.add_near_heap_limit_callback(near_heap_limit_cb, near_data as *mut c_void);
          isolate.set_promise_reject_callback(promise_reject_cb);

          let keep_going = {
            v8::scope!(let hs, &mut isolate);
            let ctx = v8::Context::from_snapshot(hs, 0, Default::default())
              .expect("Context::from_snapshot failed");
            if !signaled_first {
              signaled_first = true;
              let (mu, cv) = &*ready_count;
              *mu.lock().unwrap() += 1;
              cv.notify_all();
            }
            // Wait for next job with this brand-new pre-deserialized isolate ready!
            let job = {
              let guard = rx.lock().unwrap();
              guard.recv()
            };
            match job {
              Ok(job) => {
                let t0 = mono_ms();
                // Reset clock origin to exact call arrival time
                if let Some(slot) = hs.get_slot::<StateSlot>() {
                  let mut st = slot.0.borrow_mut();
                  st.origin_mono_ms = t0;
                  st.time_origin_epoch_ms = epoch_ms();
                }
                let mut timings = Timings {
                  isolate: 0.0,
                  context: 0.0,
                  template_map: 0.0,
                  run: 0.0,
                  dispose: 0.0,
                  total: 0.0,
                };
                let opts = RunOpts {
                  code: &job.code,
                  memory_limit_mb,
                  timeout_ms: job.timeout_ms,
                  max_output_bytes: 1024 * 1024,
                  template: None,
                  trim_malloc: false,
                };
                let scope = &mut v8::ContextScope::new(hs, ctx);
                let (stdout, stderr, exit_code, termination, truncated) =
                  run_in_context(scope, iso_handle, &opts, &mut timings);
                timings.total = mono_ms() - t0;
                // Send reply IMMEDIATELY before isolate dispose (off critical path)!
                let _ = job.reply.send(RunResult {
                  stdout,
                  stderr,
                  exit_code,
                  termination,
                  truncated,
                  timings,
                });
                true
              }
              Err(_) => false,
            }
          };
          drop(isolate);
          unsafe { drop(Box::from_raw(near_data)) };
          if !keep_going {
            break;
          }
        }
      });
    }
    // Wait until initial spare(s) are pre-warmed
    let (mu, cv) = &*ready_count;
    let mut g = mu.lock().unwrap();
    while *g < spares {
      g = cv.wait(g).unwrap();
    }
    Self { tx }
  }

  fn run(&self, code: &str, timeout_ms: u64) -> RunResult {
    let (rtx, rrx) = mpsc::sync_channel(1);
    self
      .tx
      .send(SpareJob {
        code: code.to_string(),
        timeout_ms,
        reply: rtx,
      })
      .unwrap();
    rrx.recv().unwrap()
  }
}

// Mode C: Pooled Isolate + Fresh Context Snapshot per call
struct ContextPool {
  isolate: v8::OwnedIsolate,
  near_data: *mut NearHeapData,
}

impl Drop for ContextPool {
  fn drop(&mut self) {
    // Drop isolate before near_data (field drop order handles isolate first, then we drop near_data)
  }
}

impl ContextPool {
  fn new(snap: &'static [u8], memory_limit_mb: usize) -> Self {
    let limit_bytes = memory_limit_mb * 1024 * 1024;
    let params = v8::CreateParams::default()
      .snapshot_blob(snap.into())
      .external_references(external_references())
      .set_max_old_generation_size_in_bytes(limit_bytes);
    let mut isolate = v8::Isolate::new(params);
    let iso_handle = isolate.thread_safe_handle();
    let near_data = Box::into_raw(Box::new(NearHeapData {
      handle: iso_handle,
      oom: Arc::new(AtomicBool::new(false)),
    }));
    isolate.set_oom_error_handler(oom_error_cb);
    isolate.set_promise_reject_callback(promise_reject_cb);
    Self { isolate, near_data }
  }

  fn run(&mut self, opts: &RunOpts<'_>) -> RunResult {
    let t_total0 = mono_ms();
    let mut timings = Timings {
      isolate: 0.0,
      context: 0.0,
      template_map: 0.0,
      run: 0.0,
      dispose: 0.0,
      total: 0.0,
    };
    let state = RunState::new(opts.max_output_bytes, true);
    let iso_handle = self.isolate.thread_safe_handle();
    self.isolate.set_slot(StateSlot(RefCell::new(state)));

    let (stdout, stderr, exit_code, termination, truncated) = {
      v8::scope!(let hs, &mut self.isolate);
      let tc0 = mono_ms();
      let ctx = v8::Context::from_snapshot(hs, 0, Default::default())
        .expect("Context::from_snapshot failed");
      timings.context = mono_ms() - tc0;
      let scope = &mut v8::ContextScope::new(hs, ctx);
      run_in_context(scope, iso_handle, opts, &mut timings)
    };
    self.isolate.cancel_terminate_execution();
    timings.total = mono_ms() - t_total0;
    RunResult {
      stdout,
      stderr,
      exit_code,
      termination,
      truncated,
      timings,
    }
  }
}

// ---------------------------------------------------------------------------
// Helpers for median / p95
// ---------------------------------------------------------------------------
fn med(xs: &[f64]) -> f64 {
  let mut s = xs.to_vec();
  s.sort_by(|a, b| a.total_cmp(b));
  s[s.len() / 2]
}

fn p95(xs: &[f64]) -> f64 {
  let mut s = xs.to_vec();
  s.sort_by(|a, b| a.total_cmp(b));
  let idx = ((0.95 * s.len() as f64).ceil() as usize)
    .saturating_sub(1)
    .min(s.len().saturating_sub(1));
  s[idx]
}

fn init_v8() {
  let platform = v8::new_default_platform(0, false).make_shared();
  v8::V8::initialize_platform(platform);
  v8::V8::initialize();
}

// TRUE mmap read-only snapshot file -> &'static [u8] (0 bytes copied, shared OS page cache!)
fn mmap_snapshot_file(path: &str) -> &'static [u8] {
  use std::os::fd::AsRawFd;
  let f = fs::File::open(path).expect("failed to open snapshot file");
  let len = f.metadata().expect("stat snapshot failed").len() as usize;
  let ptr = unsafe {
    libc::mmap(
      std::ptr::null_mut(),
      len,
      libc::PROT_READ,
      libc::MAP_PRIVATE,
      f.as_raw_fd(),
      0,
    )
  };
  assert!(ptr != libc::MAP_FAILED, "mmap snapshot failed");
  // Keep mapping for process lifetime; fd can be closed immediately after mmap.
  unsafe { std::slice::from_raw_parts(ptr as *const u8, len) }
}

fn bridge_noop(
  _scope: &mut v8::PinScope<'_, '_>,
  _args: v8::FunctionCallbackArguments,
  mut rv: v8::ReturnValue,
) {
  rv.set_int32(1);
}

#[derive(Deserialize)]
struct ServerReq {
  id: u64,
  code: String,
  #[serde(default = "default_mem")]
  memory_limit_mb: usize,
  #[serde(default = "default_tmo")]
  timeout_ms: u64,
  #[serde(default)]
  mode: Option<String>,
}
fn default_mem() -> usize {
  256
}
fn default_tmo() -> u64 {
  30000
}

#[derive(Serialize)]
struct ServerResp {
  id: u64,
  result: RunResult,
  rss_mib: f64,
}

fn main() {
  let _ = START_INSTANT.set(Instant::now());
  let args: Vec<String> = std::env::args().collect();
  if args.len() < 2 {
    eprintln!("Usage: rifty-v8-worker <build-snapshot|cold-run|bench|oom-test|server> ...");
    std::process::exit(2);
  }

  let ptrcomp_label = if cfg!(feature = "ptrcomp") {
    "ptrcomp=ON"
  } else {
    "ptrcomp=OFF"
  };

  init_v8();

  match args[1].as_str() {
    "build-snapshot" => {
      let guest_path = &args[2];
      let out_path = &args[3];
      let prewarm = args.iter().any(|a| a == "--prewarm");
      let keep_code = !args.iter().any(|a| a == "--clear-code");
      let no_transform = args.iter().any(|a| a == "--no-transform");
      let src = fs::read_to_string(guest_path).expect("failed to read guest.js");
      let (blob, ms) = build_snapshot(&src, prewarm, keep_code, no_transform);
      fs::write(out_path, &blob).expect("failed to write snapshot");
      println!(
        "Built Rust V8 snapshot ({ptrcomp_label}, prewarm={prewarm}, keep_code={keep_code}): {:.2} MB in {:.1} ms -> {out_path}",
        blob.len() as f64 / 1e6,
        ms
      );
    }

    "bare-cold-run" => {
      // Absolute V8 cold-start floor: V8::initialize() + empty Isolate + empty Context + eval('1+1')
      let t_iso0 = mono_ms();
      let mut isolate = v8::Isolate::new(v8::CreateParams::default());
      let t_iso1 = mono_ms();
      let val = {
        v8::scope!(let hs, &mut isolate);
        let ctx = v8::Context::new(hs, Default::default());
        let scope = &mut v8::ContextScope::new(hs, ctx);
        let code = v8::String::new(scope, "1 + 1").unwrap();
        let script = v8::Script::compile(scope, code, None).unwrap();
        script.run(scope).unwrap().int32_value(scope).unwrap()
      };
      let t_end = mono_ms();
      drop(isolate);
      println!(
        "{}",
        serde_json::to_string(&serde_json::json!({
          "val": val,
          "v8_init_ms": t_iso0,
          "isolate_ms": t_iso1 - t_iso0,
          "ctx_eval_ms": t_end - t_iso1,
          "process_total_ms": mono_ms(),
          "rss_mib": rss_mib(),
          "hwm_mib": hwm_mib(),
        }))
        .unwrap()
      );
    }

    "ceilings" => {
      let snap_path = &args[2];
      let rss_after_v8_init = rss_mib();
      let snap = mmap_snapshot_file(snap_path);
      let rss_after_mmap = rss_mib();

      // Build a tiny empty snapshot (no guest.js) to measure bare V8 snapshot floor
      let empty_snap: &'static [u8] = {
        let mut iso = v8::Isolate::snapshot_creator(None, None);
        {
          v8::scope!(let hs, &mut iso);
          let c0 = v8::Context::new(hs, Default::default());
          hs.set_default_context(c0);
          let c1 = v8::Context::new(hs, Default::default());
          hs.add_context(c1);
        }
        let blob = iso.create_blob(v8::FunctionCodeHandling::Keep).unwrap();
        Box::leak(blob.to_vec().into_boxed_slice())
      };

      println!("=== ABSOLUTE PHYSICAL CEILINGS ({ptrcomp_label}, V8 158.1.0) ===");
      println!(
        "0) Static RAM floor: after V8::init={:.1} MiB | after mmap({:.2} MB snap)={:.1} MiB (delta {:.2} MiB!)",
        rss_after_v8_init,
        snap.len() as f64 / 1e6,
        rss_after_mmap,
        rss_after_mmap - rss_after_v8_init
      );

      // 1. Bare V8 warm Isolate + Context + eval('1+1') (NO snapshot, NO guest.js)
      let mut bare_iso_t = Vec::new();
      let mut bare_iso_create = Vec::new();
      let mut bare_iso_ctx = Vec::new();
      let mut bare_iso_disp = Vec::new();
      for _ in 0..40 {
        let t0 = mono_ms();
        let mut iso = v8::Isolate::new(v8::CreateParams::default());
        let t1 = mono_ms();
        {
          v8::scope!(let hs, &mut iso);
          let ctx = v8::Context::new(hs, Default::default());
          let scope = &mut v8::ContextScope::new(hs, ctx);
          let s = v8::String::new(scope, "1 + 1").unwrap();
          let sc = v8::Script::compile(scope, s, None).unwrap();
          let _ = sc.run(scope).unwrap();
        }
        let t2 = mono_ms();
        drop(iso);
        let t3 = mono_ms();
        bare_iso_create.push(t1 - t0);
        bare_iso_ctx.push(t2 - t1);
        bare_iso_disp.push(t3 - t2);
        bare_iso_t.push(t3 - t0);
      }
      println!(
        "1) Bare V8 Fresh Isolate (empty, eval '1+1', n=40): total med {:.3} ms | iso={:.3} ctx+eval={:.3} disp={:.3}",
        med(&bare_iso_t), med(&bare_iso_create), med(&bare_iso_ctx), med(&bare_iso_disp)
      );

      // 2. Bare V8 Context on pooled Isolate (NO snapshot, NO guest.js)
      {
        let mut iso = v8::Isolate::new(v8::CreateParams::default());
        let mut bare_ctx_t = Vec::new();
        for _ in 0..50 {
          let t0 = mono_ms();
          v8::scope!(let hs, &mut iso);
          let ctx = v8::Context::new(hs, Default::default());
          let scope = &mut v8::ContextScope::new(hs, ctx);
          let s = v8::String::new(scope, "1 + 1").unwrap();
          let sc = v8::Script::compile(scope, s, None).unwrap();
          let _ = sc.run(scope).unwrap();
          bare_ctx_t.push(mono_ms() - t0);
        }
        println!(
          "2) Bare V8 Fresh Context (empty, eval '1+1', n=50): total med {:.3} ms (p95 {:.3})",
          med(&bare_ctx_t), p95(&bare_ctx_t)
        );
      }

      // 3. Snapshot Deserialization Floor ONLY (no guest code run!): empty snap vs real guest snap
      for (label, blob, use_ext) in [
        ("Empty V8 snapshot", empty_snap, false),
        ("Rifty guest snapshot (minws)", snap, true),
      ] {
        let mut iso_ts = Vec::new();
        let mut ctx_ts = Vec::new();
        let mut disp_ts = Vec::new();
        for _ in 0..30 {
          let t0 = mono_ms();
          let mut p = v8::CreateParams::default().snapshot_blob(blob.into());
          if use_ext {
            p = p.external_references(external_references());
          }
          let mut iso = v8::Isolate::new(p);
          let t1 = mono_ms();
          {
            v8::scope!(let hs, &mut iso);
            let _ctx = v8::Context::from_snapshot(hs, 0, Default::default()).unwrap();
          }
          let t2 = mono_ms();
          drop(iso);
          let t3 = mono_ms();
          iso_ts.push(t1 - t0);
          ctx_ts.push(t2 - t1);
          disp_ts.push(t3 - t2);
        }
        println!(
          "3) Deser ONLY [{label} {:.2} MB] (n=30): iso={:.3} ms + ctx={:.3} ms + disp={:.3} ms = {:.3} ms ({:.2} GB/s)",
          blob.len() as f64 / 1e6,
          med(&iso_ts), med(&ctx_ts), med(&disp_ts),
          med(&iso_ts) + med(&ctx_ts) + med(&disp_ts),
          (blob.len() as f64 / 1e9) / ((med(&iso_ts) + med(&ctx_ts)) / 1000.0)
        );
      }

      // 4. Inside run() decomposition on real guest.js snapshot!
      println!("\n4) Inside run() decomposition (Fresh Isolate + minws prewarm snap, n=20):");
      for (label, code) in [
        ("empty string ''", ""),
        ("trivial expr '1'", "1"),
        ("process.stdout.write('1\\n')", "process.stdout.write('1\\n')"),
        ("console.log(1)", "console.log(1)"),
      ] {
        let mut run_ts = Vec::new();
        let mut tot_ts = Vec::new();
        for _ in 0..20 {
          let r = run_fresh_isolate(
            snap,
            &RunOpts {
              code,
              memory_limit_mb: 256,
              timeout_ms: 5000,
              max_output_bytes: 1024 * 1024,
              template: None,
              trim_malloc: false,
            },
          );
          assert_eq!(r.exit_code, Some(0));
          run_ts.push(r.timings.run);
          tot_ts.push(r.timings.total);
        }
        println!(
          "   {:<30}: run med {:.3} ms (p95 {:.3}) | total med {:.3} ms",
          label, med(&run_ts), p95(&run_ts), med(&tot_ts)
        );
      }

      // 5. Bare V8 Bridge Callback Floor (pure JS vs empty native callback vs clock_gettime vs raw write)
      {
        let mut iso = v8::Isolate::new(v8::CreateParams::default());
        v8::scope!(let hs, &mut iso);
        let ctx = v8::Context::new(hs, Default::default());
        let scope = &mut v8::ContextScope::new(hs, ctx);
        let global = ctx.global(scope);
        let noop_fn = v8::Function::new(scope, bridge_noop).unwrap();
        let now_fn = v8::Function::new(scope, bridge_now).unwrap();
        let write_fn = v8::Function::new(scope, bridge_write).unwrap();
        let k1 = v8::String::new(scope, "__noop").unwrap();
        let k2 = v8::String::new(scope, "__now").unwrap();
        let k3 = v8::String::new(scope, "__write").unwrap();
        global.set(scope, k1.into(), noop_fn.into());
        global.set(scope, k2.into(), now_fn.into());
        global.set(scope, k3.into(), write_fn.into());
        scope.set_slot(StateSlot(RefCell::new(RunState::new(1024 * 1024, true))));

        println!("\n5) Native Bridge Floor (bare V8, n=10):");
        for (label, js) in [
          ("Pure JS loop x 10,000", "(() => { let s = 0; for (let i = 0; i < 10000; i++) s += i; return s; })()"),
          ("Empty Rust callback __noop() x 10,000", "(() => { let s = 0; for (let i = 0; i < 10000; i++) s += __noop(); return s; })()"),
          ("Rust clock_gettime __now() x 10,000", "(() => { let s = 0; for (let i = 0; i < 10000; i++) s += __now(); return s; })()"),
          ("Raw Rust __write(1, u8[1]) x 2,000", "(() => { const b = new Uint8Array([97]); for (let i = 0; i < 2000; i++) __write(1, b); return 1; })()"),
        ] {
          let code = v8::String::new(scope, js).unwrap();
          let script = v8::Script::compile(scope, code, None).unwrap();
          // warmup
          let _ = script.run(scope).unwrap();
          let mut ts = Vec::new();
          for _ in 0..10 {
            let t0 = mono_ms();
            let _ = script.run(scope).unwrap();
            ts.push(mono_ms() - t0);
          }
          println!("   {:<40}: med {:.3} ms ({:.1} ns/call)", label, med(&ts), med(&ts) * 1e6 / if label.contains("2,000") { 2000.0 } else { 10000.0 });
        }
      }

      // 6. Bare V8 Memory Floor: 1, 4, 8, 16 concurrent EMPTY isolates & contexts!
      println!("\n6) Bare V8 Memory Floor (EMPTY isolates, no guest.js):");
      for n in [1usize, 4, 8, 16] {
        unsafe { libc::malloc_trim(0) };
        let barrier = Arc::new(std::sync::Barrier::new(n + 1));
        let done_b = Arc::new(std::sync::Barrier::new(n + 1));
        let handles: Vec<_> = (0..n)
          .map(|_| {
            let b1 = barrier.clone();
            let b2 = done_b.clone();
            thread::spawn(move || {
              let mut iso = v8::Isolate::new(v8::CreateParams::default());
              {
                v8::scope!(let hs, &mut iso);
                let ctx = v8::Context::new(hs, Default::default());
                let scope = &mut v8::ContextScope::new(hs, ctx);
                let s = v8::String::new(scope, "1 + 1").unwrap();
                let sc = v8::Script::compile(scope, s, None).unwrap();
                let _ = sc.run(scope).unwrap();
                b1.wait();
                b2.wait();
              }
              drop(iso);
            })
          })
          .collect();
        barrier.wait();
        let rss = rss_mib();
        done_b.wait();
        for h in handles {
          h.join().unwrap();
        }
        println!("   {:>2} concurrent EMPTY V8 isolates: RSS {:.1} MiB ({:.2} MiB/iso)", n, rss, rss / n as f64);
      }

      // 7. Bare V8 Contexts Memory Floor: 1, 4, 8, 16 live contexts in ONE isolate (empty vs rifty!)
      println!("\n7) Live Contexts in ONE Isolate Memory Floor:");
      for (label, use_snap) in [("EMPTY contexts", false), ("Rifty snapshot contexts", true)] {
        unsafe { libc::malloc_trim(0) };
        let mut p = v8::CreateParams::default();
        if use_snap {
          p = p.snapshot_blob(snap.into()).external_references(external_references());
        }
        let mut iso = v8::Isolate::new(p);
        let mut ctxs = Vec::new();
        let base_rss = rss_mib();
        for n in 1..=16 {
          v8::scope!(let hs, &mut iso);
          let ctx = if use_snap {
            v8::Context::from_snapshot(hs, 0, Default::default()).unwrap()
          } else {
            v8::Context::new(hs, Default::default())
          };
          ctxs.push(v8::Global::new(hs, ctx));
          if matches!(n, 1 | 4 | 8 | 16) {
            let cur = rss_mib();
            println!(
              "   {:<24} {:>2} live: RSS {:.1} MiB (+{:.1} MiB over base, {:.2} MiB/ctx)",
              label, n, cur, cur - base_rss, (cur - base_rss) / n as f64
            );
          }
        }
        drop(ctxs);
        drop(iso);
      }
    }

    "cold-run" => {
      let snap = mmap_snapshot_file(&args[2]);
      let code = &args[3];
      let opts = RunOpts {
        code,
        memory_limit_mb: 256,
        timeout_ms: 30000,
        max_output_bytes: 1024 * 1024,
        template: None,
        trim_malloc: false,
      };
      let res = run_fresh_isolate(snap, &opts);
      println!(
        "{}",
        serde_json::to_string(&serde_json::json!({
          "result": res,
          "rss_mib": rss_mib(),
          "hwm_mib": hwm_mib(),
          "process_total_ms": mono_ms(),
        }))
        .unwrap()
      );
    }

    "oom-test" => {
      let snap = mmap_snapshot_file(&args[2]);
      let code = &args[3];
      let limit_mb: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(64);
      let opts = RunOpts {
        code,
        memory_limit_mb: limit_mb,
        timeout_ms: 10000,
        max_output_bytes: 1024 * 1024,
        template: None,
        trim_malloc: true,
      };
      let rss_before = rss_mib();
      let res = run_fresh_isolate(snap, &opts);
      let next = run_fresh_isolate(
        snap,
        &RunOpts {
          code: "console.log(42)",
          memory_limit_mb: limit_mb,
          timeout_ms: 5000,
          max_output_bytes: 1024 * 1024,
          template: None,
          trim_malloc: false,
        },
      );
      println!(
        "RECOVERED ({ptrcomp_label}): exit={:?} term={:?} in {:.1} ms | RSS before={:.1} after={:.1} VmHWM={:.1} MiB | next={:?}",
        res.exit_code,
        res.termination,
        res.timings.total,
        rss_before,
        rss_mib(),
        hwm_mib(),
        next.stdout
      );
    }

    "bench" => {
      let snap = mmap_snapshot_file(&args[2]);
      println!(
        "=== Prototype 2: Standalone Rust V8 Worker (v8 158.1.0, {ptrcomp_label}, snap {:.2} MB) ===",
        snap.len() as f64 / 1e6
      );
      println!("Idle worker RSS (before any isolate): {:.1} MiB\n", rss_mib());

      // 1. Verify full APIs (URL ada.wasm, Blob, AbortController, crypto, Buffer)
      let verify = run_fresh_isolate(
        snap,
        &RunOpts {
          code: "const u = new URL('https://rifty.dev/x?k=42'); const b = new Blob(['hello']); const ac = new AbortController(); const h = crypto.createHash('sha256').update('rifty').digest('hex').slice(0,8); console.log(u.searchParams.get('k'), b.size, ac.signal.aborted, h, Buffer.from('ok').toString());",
          memory_limit_mb: 256,
          timeout_ms: 10000,
          max_output_bytes: 1024 * 1024,
          template: None,
          trim_malloc: false,
        },
      );
      assert_eq!(verify.exit_code, Some(0), "verify failed: {verify:?}");
      println!("1) API verify: {}", verify.stdout.trim());

      // 2. Warm sequential Fresh Isolate (n=25)
      let mut runs_iso = Vec::new();
      for _ in 0..25 {
        let r = run_fresh_isolate(
          snap,
          &RunOpts {
            code: "console.log(1)",
            memory_limit_mb: 256,
            timeout_ms: 10000,
            max_output_bytes: 1024 * 1024,
            template: None,
            trim_malloc: false,
          },
        );
        assert_eq!(r.stdout, "1\n");
        runs_iso.push(r);
      }
      println!("\n2) Fresh Isolate + Snapshot runCode('console.log(1)') (n=25):");
      println!(
        "   total med {:.2} ms (p95 {:.2}) | iso={:.2} ctx={:.2} run={:.2} disp={:.2} | RSS={:.1} MiB",
        med(&runs_iso.iter().map(|r| r.timings.total).collect::<Vec<_>>()),
        p95(&runs_iso.iter().map(|r| r.timings.total).collect::<Vec<_>>()),
        med(&runs_iso.iter().map(|r| r.timings.isolate).collect::<Vec<_>>()),
        med(&runs_iso.iter().map(|r| r.timings.context).collect::<Vec<_>>()),
        med(&runs_iso.iter().map(|r| r.timings.run).collect::<Vec<_>>()),
        med(&runs_iso.iter().map(|r| r.timings.dispose).collect::<Vec<_>>()),
        rss_mib()
      );

      // 3. Warm sequential Fresh Context Snapshot (Mode C, n=25)
      let mut pool = ContextPool::new(snap, 256);
      let mut runs_ctx = Vec::new();
      for _ in 0..25 {
        let r = pool.run(&RunOpts {
          code: "console.log(1)",
          memory_limit_mb: 256,
          timeout_ms: 10000,
          max_output_bytes: 1024 * 1024,
          template: None,
          trim_malloc: false,
        });
        assert_eq!(r.stdout, "1\n");
        runs_ctx.push(r);
      }
      println!("\n3) Fresh Context Snapshot (pooled isolate, n=25):");
      println!(
        "   total med {:.2} ms (p95 {:.2}) | ctx={:.2} run={:.2} | RSS={:.1} MiB",
        med(&runs_ctx.iter().map(|r| r.timings.total).collect::<Vec<_>>()),
        p95(&runs_ctx.iter().map(|r| r.timings.total).collect::<Vec<_>>()),
        med(&runs_ctx.iter().map(|r| r.timings.context).collect::<Vec<_>>()),
        med(&runs_ctx.iter().map(|r| r.timings.run).collect::<Vec<_>>()),
        rss_mib()
      );
      drop(pool);

      // 3b. Pre-warmed Spare Fresh Isolate Pool (2 spares, 100% fresh isolate per call, n=25)
      let spare_pool = SparePool::new(snap, 256, 2);
      let mut runs_spare = Vec::new();
      for _ in 0..25 {
        // Small gap so the spare thread finishes re-warming in background, like realistic traffic
        thread::sleep(Duration::from_millis(25));
        let r = spare_pool.run("console.log(1)", 10000);
        assert_eq!(r.stdout, "1\n");
        runs_spare.push(r);
      }
      println!("\n3b) Pre-warmed Spare Fresh Isolate Pool (100% isolated V8 heap, n=25):");
      println!(
        "   critical-path total med {:.2} ms (p95 {:.2}) | run={:.2} | RSS={:.1} MiB",
        med(&runs_spare.iter().map(|r| r.timings.total).collect::<Vec<_>>()),
        p95(&runs_spare.iter().map(|r| r.timings.total).collect::<Vec<_>>()),
        med(&runs_spare.iter().map(|r| r.timings.run).collect::<Vec<_>>()),
        rss_mib()
      );
      drop(spare_pool);

      // 4. Bridge op microbenchmarks (Fresh Isolate)
      let bridge_tests = [
        ("performance.now() x 10,000", "const t0 = performance.now(); let s = 0; for (let i = 0; i < 10000; i++) s += performance.now(); process.stderr.write((performance.now() - t0).toFixed(3) + 'ms\\n');"),
        ("process.stdout.write('a') x 2,000", "const t0 = performance.now(); for (let i = 0; i < 2000; i++) process.stdout.write('a'); process.stderr.write((performance.now() - t0).toFixed(3) + 'ms\\n');"),
        ("crypto.getRandomValues(64B) x 2,000", "const buf = new Uint8Array(64); const t0 = performance.now(); for (let i = 0; i < 2000; i++) crypto.getRandomValues(buf); process.stderr.write((performance.now() - t0).toFixed(3) + 'ms\\n');"),
        ("setImmediate chain x 500", "const t0 = performance.now(); let n = 500; function step() { if (--n === 0) process.stderr.write((performance.now() - t0).toFixed(3) + 'ms\\n'); else setImmediate(step); } setImmediate(step);"),
      ];
      println!("\n4) Bridge op microbenchmarks (Fresh Isolate, wall ms inside guest):");
      for (label, snippet) in bridge_tests {
        let mut ts = Vec::new();
        for _ in 0..5 {
          let r = run_fresh_isolate(
            snap,
            &RunOpts {
              code: snippet,
              memory_limit_mb: 256,
              timeout_ms: 10000,
              max_output_bytes: 1024 * 1024,
              template: None,
              trim_malloc: false,
            },
          );
          let ms: f64 = r
            .stderr
            .trim()
            .trim_end_matches("ms")
            .parse()
            .expect(&format!("bad stderr for {label}: {:?}", r.stderr));
          ts.push(ms);
        }
        println!("   {label:<36}: med {:.3} ms", med(&ts));
      }

      // 5. Concurrent Fresh Isolates RSS & Wall Time (1, 2, 4, 8, 16 concurrent!)
      println!("\n5) Concurrent Fresh Isolates holding setTimeout(() => {{}}, 500):");
      for n in [1usize, 2, 4, 8, 16] {
        unsafe { libc::malloc_trim(0) };
        let t0 = mono_ms();
        let peak_rss = Arc::new(Mutex::new(rss_mib()));
        let stop_samp = Arc::new(AtomicBool::new(false));
        let p_clone = peak_rss.clone();
        let s_clone = stop_samp.clone();
        let sampler = thread::spawn(move || {
          while !s_clone.load(AtomicOrd::Relaxed) {
            let cur = rss_mib();
            let mut g = p_clone.lock().unwrap();
            if cur > *g {
              *g = cur;
            }
            drop(g);
            thread::sleep(Duration::from_millis(15));
          }
        });
        let handles: Vec<_> = (0..n)
          .map(|_| {
            thread::spawn(move || {
              run_fresh_isolate(
                snap,
                &RunOpts {
                  code: "setTimeout(() => {}, 500)",
                  memory_limit_mb: 256,
                  timeout_ms: 10000,
                  max_output_bytes: 1024 * 1024,
                  template: None,
                  trim_malloc: false,
                },
              )
            })
          })
          .collect();
        for h in handles {
          let r = h.join().unwrap();
          assert_eq!(r.exit_code, Some(0));
        }
        stop_samp.store(true, AtomicOrd::Relaxed);
        let _ = sampler.join();
        let wall = mono_ms() - t0;
        let peak = *peak_rss.lock().unwrap();
        println!(
          "   {:>2} concurrent fresh isolates: peak RSS {:.1} MiB ({:.1} MiB/isolate), wall {:.0} ms",
          n,
          peak,
          peak / n as f64,
          wall
        );
      }

      // 6. 84 MiB Zero-Copy CoW memfd template
      let mut tpl_bytes = vec![0u8; 84 * 1024 * 1024];
      for i in (0..tpl_bytes.len()).step_by(4096) {
        tpl_bytes[i] = ((i >> 12) & 0xff) as u8;
      }
      let tpl = SharedTemplate::create(&tpl_bytes).expect("memfd_create failed");
      drop(tpl_bytes);
      unsafe { libc::malloc_trim(0) };
      let rss_before_tpl = rss_mib();
      let mut tpl_maps = Vec::new();
      let mut tpl_totals = Vec::new();
      for _ in 0..5 {
        let r = run_fresh_isolate(
          snap,
          &RunOpts {
            code: "const b = __tpl[0]; __tpl[0] = 99; let s = 0; for (let i = 0; i < __tpl.byteLength; i += 4096) s += __tpl[i]; console.log(b, __tpl[0], __tpl.byteLength, s);",
            memory_limit_mb: 256,
            timeout_ms: 10000,
            max_output_bytes: 1024 * 1024,
            template: Some(tpl.clone()),
            trim_malloc: false,
          },
        );
        assert!(r.stdout.starts_with("0 99 88080384"), "CoW failed: {:?}", r.stdout);
        tpl_maps.push(r.timings.template_map);
        tpl_totals.push(r.timings.total);
      }
      println!("\n6) 84 MiB Zero-Copy CoW memfd template (n=5, write-isolated):");
      println!(
        "   templateMap med: {:.3} ms | total med: {:.2} ms | RSS before {:.1} -> after {:.1} MiB",
        med(&tpl_maps),
        med(&tpl_totals),
        rss_before_tpl,
        rss_mib()
      );

      // 7. Unhandled rejection fidelity + infinite loop timeout
      let rej = run_fresh_isolate(
        snap,
        &RunOpts {
          code: "const e = new TypeError('bad arg'); e.code = 'E_CUSTOM'; e.cause = new Error('root cause'); Promise.reject(e);",
          memory_limit_mb: 256,
          timeout_ms: 10000,
          max_output_bytes: 1024 * 1024,
          template: None,
          trim_malloc: false,
        },
      );
      println!(
        "\n7) Unhandled rejection fidelity: exit={:?} has_E_CUSTOM={} has_cause={}",
        rej.exit_code,
        rej.stderr.contains("E_CUSTOM"),
        rej.stderr.contains("root cause")
      );

      let tmo = run_fresh_isolate(
        snap,
        &RunOpts {
          code: "while (true) {}",
          memory_limit_mb: 256,
          timeout_ms: 50,
          max_output_bytes: 1024 * 1024,
          template: None,
          trim_malloc: false,
        },
      );
      println!(
        "8) Infinite loop termination (timeoutMs=50): term={:?} exit={:?} total={:.1} ms",
        tmo.termination, tmo.exit_code, tmo.timings.total
      );

      // 9. Minimum memoryLimitMb floor (safe probe from 16 down to 6)
      println!("\n9) Minimum memoryLimitMb floor test:");
      for mb in [16usize, 12, 10, 8, 7, 6] {
        let r = run_fresh_isolate(
          snap,
          &RunOpts {
            code: "console.log(1)",
            memory_limit_mb: mb,
            timeout_ms: 5000,
            max_output_bytes: 1024 * 1024,
            template: None,
            trim_malloc: false,
          },
        );
        println!(
          "   memoryLimitMb={mb:>2} -> exit={:?} term={:?} stdout={:?}",
          r.exit_code, r.termination, r.stdout
        );
      }
    }

    "server" => {
      let snap = mmap_snapshot_file(&args[2]);
      let use_ctx = args.iter().any(|a| a == "--context");
      let use_spare = args.iter().any(|a| a == "--spare");
      let mut ctx_pool = if use_ctx {
        Some(ContextPool::new(snap, 256))
      } else {
        None
      };
      let spare_pool = if use_spare {
        Some(SparePool::new(snap, 256, 2))
      } else {
        None
      };
      let stdin = io::stdin();
      let mut stdout = io::stdout().lock();
      // Signal ready immediately!
      let _ = writeln!(stdout, "{{\"ready\":true,\"rss_mib\":{:.1}}}", rss_mib());
      let _ = stdout.flush();

      for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
          continue;
        }
        let req: ServerReq = serde_json::from_str(&line).expect("bad request json");
        let opts = RunOpts {
          code: &req.code,
          memory_limit_mb: req.memory_limit_mb,
          timeout_ms: req.timeout_ms,
          max_output_bytes: 1024 * 1024,
          template: None,
          trim_malloc: false,
        };
        let result = if req.mode.as_deref() == Some("context") || ctx_pool.is_some() {
          ctx_pool.as_mut().unwrap().run(&opts)
        } else if let Some(ref sp) = spare_pool {
          sp.run(&req.code, req.timeout_ms)
        } else {
          run_fresh_isolate(snap, &opts)
        };
        let resp = ServerResp {
          id: req.id,
          result,
          rss_mib: rss_mib(),
        };
        let _ = writeln!(stdout, "{}", serde_json::to_string(&resp).unwrap());
        let _ = stdout.flush();
      }
    }

    other => {
      eprintln!("Unknown subcommand: {other}");
      std::process::exit(2);
    }
  }
}
