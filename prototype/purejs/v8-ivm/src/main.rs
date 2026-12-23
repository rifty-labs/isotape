//! Clean, zero-noise Pure-JS Direct-V8 benchmark binary (`purejs-v8`).
//! Zero Node builtins, zero rifty guest.js — 100% pure ECMAScript + 2 tiny host callbacks (`__now`, `__echo`).

use std::collections::VecDeque;
use std::ffi::c_void;
use std::fs;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrd};
use std::sync::{mpsc, Arc, Barrier, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

// ---------------------------------------------------------------------------
// Monotonic clock & /proc/self/status memory helpers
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

fn read_proc_mib(key: &str) -> f64 {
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
  read_proc_mib("VmRSS:")
}

fn hwm_mib() -> f64 {
  read_proc_mib("VmHWM:")
}

// ---------------------------------------------------------------------------
// Standardized Pure-JS Workloads (byte-for-byte contract)
// ---------------------------------------------------------------------------
const CODE_1PLUS1: &str = "1 + 1";

const CODE_SIEVE: &str = r#"(() => {
  const n = 200000;
  const s = new Uint8Array(n + 1);
  let count = 0;
  for (let i = 2; i <= n; i++) {
    if (!s[i]) {
      count++;
      for (let j = i * i; j <= n; j += i) s[j] = 1;
    }
  }
  return count;
})()"#;

const CODE_JSON: &str = r#"(() => {
  const arr = [];
  for (let i = 0; i < 2000; i++) {
    arr.push({ id: i, name: 'item_' + i, tags: ['a', 'b', 'c'], active: (i & 1) === 0, score: i * 1.25 });
  }
  const text = JSON.stringify(arr);
  const parsed = JSON.parse(text);
  let sum = 0;
  for (let i = 0; i < parsed.length; i++) {
    if (parsed[i].active) sum += parsed[i].score;
  }
  return JSON.stringify({ len: parsed.length, sum }).length;
})()"#;

const CODE_HEAVY_GRAPH: &str = r#"(() => {
  const nodes = [];
  for (let i = 0; i < 200000; i++) {
    const o = { id: i, left: i > 0 ? nodes[i - 1] : null, meta: { a: i, b: i + 1 } };
    nodes.push(o);
  }
  return nodes.length;
})()"#;

const CODE_DENSITY_HOLD: &str = r#"globalThis.__hold = (() => {
  const a = new Array(10000);
  for (let i = 0; i < 10000; i++) a[i] = { i, s: 'v' + i };
  return a;
})();
globalThis.__hold.length;"#;

const CODE_NOW_10K: &str = r#"(() => {
  let last = 0;
  for (let i = 0; i < 10000; i++) last = __now();
  return last >= 0 ? 1 : 0;
})()"#;

const CODE_INF_LOOP: &str = "while (true) {}";
const CODE_MEM_BOMB: &str = "const a = []; while (true) a.push('x'.repeat(1024));";
const CODE_LEAK_SET: &str = "globalThis.__leak = 123; Object.prototype.evil = 456; 1;";
const CODE_LEAK_CHECK: &str =
  "typeof globalThis.__leak === 'undefined' && ({}).evil === undefined ? 1 : 0;";

// ---------------------------------------------------------------------------
// Stats helper
// ---------------------------------------------------------------------------
#[derive(Debug, Clone, Serialize)]
struct Stats {
  n: usize,
  med: f64,
  p95: f64,
  min: f64,
  max: f64,
  mean: f64,
}

fn calc_stats(xs: &[f64]) -> Stats {
  let mut s = xs.to_vec();
  s.sort_by(|a, b| a.total_cmp(b));
  let n = s.len();
  let med = if n == 0 {
    0.0
  } else if n % 2 == 1 {
    s[n / 2]
  } else {
    0.5 * (s[n / 2 - 1] + s[n / 2])
  };
  let p95_idx = ((0.95 * n as f64).ceil() as usize)
    .saturating_sub(1)
    .min(n.saturating_sub(1));
  let p95 = if n == 0 { 0.0 } else { s[p95_idx] };
  let min = s.first().copied().unwrap_or(0.0);
  let max = s.last().copied().unwrap_or(0.0);
  let mean = if n == 0 {
    0.0
  } else {
    s.iter().sum::<f64>() / n as f64
  };
  Stats {
    n,
    med,
    p95,
    min,
    max,
    mean,
  }
}

// ---------------------------------------------------------------------------
// V8 init & Bounded ArrayBuffer allocator + OOM callback
// ---------------------------------------------------------------------------
fn init_v8() {
  let platform = v8::new_default_platform(0, false).make_shared();
  v8::V8::initialize_platform(platform);
  v8::V8::initialize();
}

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
      match self.used.compare_exchange_weak(
        cur,
        cur + len,
        AtomicOrd::Relaxed,
        AtomicOrd::Relaxed,
      ) {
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
    "[purejs-v8] OOMErrorHandler ({loc}, heap={}) VmHWM={:.1} MiB",
    details.is_heap_oom,
    hwm_mib()
  );
  unsafe { libc::_exit(137) };
}

fn new_bounded_params(memory_limit_mb: usize) -> v8::CreateParams {
  let limit_bytes = memory_limit_mb * 1024 * 1024;
  let young_bytes = (memory_limit_mb / 8).clamp(2, 16) * 1024 * 1024;
  v8::CreateParams::default()
    .array_buffer_allocator(new_bounded_allocator(limit_bytes))
    .set_max_old_generation_size_in_bytes(limit_bytes)
    .set_max_young_generation_size_in_bytes(young_bytes)
}

// ---------------------------------------------------------------------------
// Two tiny host callbacks: __now() and __echo(u8arr)
// ---------------------------------------------------------------------------
fn cb_now(
  _scope: &mut v8::PinScope<'_, '_>,
  _args: v8::FunctionCallbackArguments,
  mut rv: v8::ReturnValue,
) {
  rv.set_double(mono_ms());
}

fn cb_echo(
  scope: &mut v8::PinScope<'_, '_>,
  args: v8::FunctionCallbackArguments,
  mut rv: v8::ReturnValue,
) {
  let val = args.get(0);
  if let Ok(view) = v8::Local::<v8::Uint8Array>::try_from(val) {
    let len = view.byte_length();
    let ptr = view.data();
    let mut sum: u64 = 0;
    if !ptr.is_null() && len > 0 {
      let slice = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
      let mut i = 0;
      while i < len {
        sum += slice[i] as u64;
        i += 64;
      }
    }
    rv.set_double(sum as f64);
  } else {
    let msg = v8::String::new(scope, "__echo expects Uint8Array").unwrap();
    let err = v8::Exception::type_error(scope, msg);
    scope.throw_exception(err);
  }
}

fn install_host_callbacks(scope: &mut v8::PinScope<'_, '_>) {
  let global = scope.get_current_context().global(scope);
  let k_now = v8::String::new(scope, "__now").unwrap();
  let f_now = v8::FunctionTemplate::new(scope, cb_now)
    .get_function(scope)
    .unwrap();
  global.set(scope, k_now.into(), f_now.into());

  let k_echo = v8::String::new(scope, "__echo").unwrap();
  let f_echo = v8::FunctionTemplate::new(scope, cb_echo)
    .get_function(scope)
    .unwrap();
  global.set(scope, k_echo.into(), f_echo.into());
}

// ---------------------------------------------------------------------------
// Zero-copy memfd + MAP_PRIVATE CoW helper
// ---------------------------------------------------------------------------
struct SharedMemfd {
  fd: RawFd,
  size: usize,
}

impl Drop for SharedMemfd {
  fn drop(&mut self) {
    if self.fd >= 0 {
      unsafe { libc::close(self.fd) };
    }
  }
}

impl SharedMemfd {
  fn create(data: &[u8]) -> Self {
    let name = b"purejs-buf\0";
    let fd = unsafe { libc::memfd_create(name.as_ptr() as *const libc::c_char, libc::MFD_CLOEXEC) };
    assert!(fd >= 0, "memfd_create failed");
    assert_eq!(
      unsafe { libc::ftruncate(fd, data.len() as libc::off_t) },
      0,
      "ftruncate failed"
    );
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
      assert!(n > 0, "pwrite failed");
      written += n as usize;
    }
    Self {
      fd,
      size: data.len(),
    }
  }

  fn map_private_cow(&self) -> v8::UniqueRef<v8::BackingStore> {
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
    assert!(ptr != libc::MAP_FAILED, "mmap failed");
    unsafe extern "C" fn munmap_deleter(data: *mut c_void, len: usize, _deleter_data: *mut c_void) {
      if !data.is_null() && len > 0 {
        unsafe { libc::munmap(data, len) };
      }
    }
    unsafe {
      v8::ArrayBuffer::new_backing_store_from_ptr(
        ptr,
        self.size,
        munmap_deleter,
        std::ptr::null_mut(),
      )
    }
  }
}

// ---------------------------------------------------------------------------
// Eval helper
// ---------------------------------------------------------------------------
fn eval_i32(scope: &mut v8::PinScope<'_, '_>, code: &str) -> i32 {
  let s = v8::String::new(scope, code).unwrap();
  let script = v8::Script::compile(scope, s, None).expect("compile failed");
  let res = script.run(scope).expect("run failed");
  res.int32_value(scope).expect("expected int32")
}

// ---------------------------------------------------------------------------
// Pre-warmed Spare Fresh Isolate Pool (100% fresh isolate pre-created off path)
// ---------------------------------------------------------------------------
struct SpareJob {
  code: &'static str,
  reply: mpsc::SyncSender<i32>,
}

struct SparePool {
  spares: usize,
  ready_queue: Arc<(Mutex<VecDeque<mpsc::SyncSender<Option<SpareJob>>>>, Condvar)>,
  workers: Vec<mpsc::SyncSender<Option<SpareJob>>>,
  handles: Vec<thread::JoinHandle<()>>,
}

impl SparePool {
  fn new(spares: usize) -> Self {
    let ready_queue: Arc<(Mutex<VecDeque<mpsc::SyncSender<Option<SpareJob>>>>, Condvar)> =
      Arc::new((Mutex::new(VecDeque::with_capacity(spares)), Condvar::new()));
    let mut workers = Vec::with_capacity(spares);
    let mut handles = Vec::with_capacity(spares);

    for _ in 0..spares {
      let (tx, rx) = mpsc::sync_channel::<Option<SpareJob>>(1);
      workers.push(tx.clone());
      let rq = ready_queue.clone();
      handles.push(thread::spawn(move || loop {
        let mut iso = v8::Isolate::new(v8::CreateParams::default());
        let keep_going = {
          v8::scope!(let hs, &mut iso);
          let ctx = v8::Context::new(hs, Default::default());
          {
            let (mu, cv) = &*rq;
            mu.lock().unwrap().push_back(tx.clone());
            cv.notify_all();
          }
          match rx.recv() {
            Ok(Some(job)) => {
              let scope = &mut v8::ContextScope::new(hs, ctx);
              let v = eval_i32(scope, job.code);
              let _ = job.reply.send(v);
              true
            }
            _ => false,
          }
        };
        drop(iso);
        if !keep_going {
          break;
        }
      }));
    }

    // Wait until all spares are pre-warmed
    let (mu, cv) = &*ready_queue;
    let mut g = mu.lock().unwrap();
    while g.len() < spares {
      g = cv.wait(g).unwrap();
    }
    drop(g);
    Self {
      spares,
      ready_queue,
      workers,
      handles,
    }
  }

  fn wait_ready_then_run(&self, code: &'static str) -> (i32, f64) {
    let worker_tx = {
      let (mu, cv) = &*self.ready_queue;
      let mut g = mu.lock().unwrap();
      while g.len() < self.spares {
        g = cv.wait(g).unwrap();
      }
      g.pop_front().unwrap()
    };
    let (rtx, rrx) = mpsc::sync_channel(1);
    let t0 = mono_ms();
    worker_tx
      .send(Some(SpareJob { code, reply: rtx }))
      .unwrap();
    let val = rrx.recv().unwrap();
    let elapsed = mono_ms() - t0;
    (val, elapsed)
  }
}

impl Drop for SparePool {
  fn drop(&mut self) {
    let (mu, cv) = &*self.ready_queue;
    let mut g = mu.lock().unwrap();
    while g.len() < self.spares {
      g = cv.wait(g).unwrap();
    }
    g.clear();
    drop(g);
    for w in &self.workers {
      let _ = w.send(None);
    }
    for h in self.handles.drain(..) {
      let _ = h.join();
    }
  }
}

// ---------------------------------------------------------------------------
// Subcommands
// ---------------------------------------------------------------------------
fn cmd_cold(print_hwm: bool) {
  init_v8();
  let mut iso = v8::Isolate::new(v8::CreateParams::default());
  let val = {
    v8::scope!(let hs, &mut iso);
    let ctx = v8::Context::new(hs, Default::default());
    let scope = &mut v8::ContextScope::new(hs, ctx);
    eval_i32(scope, CODE_1PLUS1)
  };
  assert_eq!(val, 2);
  drop(iso);
  if print_hwm {
    println!("{{\"val\":{val},\"hwm_mib\":{:.4}}}", hwm_mib());
  }
}

fn cmd_heavy_graph() {
  init_v8();
  let t_total0 = mono_ms();
  let mut iso = v8::Isolate::new(new_bounded_params(256));
  let (val, eval_ms, rss_live) = {
    v8::scope!(let hs, &mut iso);
    let ctx = v8::Context::new(hs, Default::default());
    let scope = &mut v8::ContextScope::new(hs, ctx);
    let te0 = mono_ms();
    let v = eval_i32(scope, CODE_HEAVY_GRAPH);
    let te1 = mono_ms();
    (v, te1 - te0, rss_mib())
  };
  assert_eq!(val, 200000);
  drop(iso);
  let total_ms = mono_ms() - t_total0;
  let hwm = hwm_mib();
  println!(
    "{}",
    serde_json::to_string(&serde_json::json!({
      "val": val,
      "eval_ms": eval_ms,
      "total_ms": total_ms,
      "rss_live_mib": rss_live,
      "hwm_mib": hwm,
    }))
    .unwrap()
  );
}

fn cmd_density(mode: &str, n: usize) {
  init_v8();
  if n == 0 {
    println!(
      "{}",
      serde_json::to_string(&serde_json::json!({
        "mode": mode,
        "n": 0,
        "rss_mib": rss_mib(),
        "hwm_mib": hwm_mib(),
      }))
      .unwrap()
    );
    return;
  }

  match mode {
    "isolates" => {
      let b_ready = Arc::new(Barrier::new(n + 1));
      let b_release = Arc::new(Barrier::new(n + 1));
      let mut handles = Vec::with_capacity(n);
      for _ in 0..n {
        let br = b_ready.clone();
        let bl = b_release.clone();
        handles.push(thread::spawn(move || {
          let mut iso = v8::Isolate::new(new_bounded_params(128));
          {
            v8::scope!(let hs, &mut iso);
            let ctx = v8::Context::new(hs, Default::default());
            let scope = &mut v8::ContextScope::new(hs, ctx);
            let len = eval_i32(scope, CODE_DENSITY_HOLD);
            assert_eq!(len, 10000);
            br.wait();
            bl.wait();
          }
          drop(iso);
        }));
      }
      b_ready.wait();
      let rss = rss_mib();
      let hwm = hwm_mib();
      b_release.wait();
      for h in handles {
        h.join().unwrap();
      }
      println!(
        "{}",
        serde_json::to_string(&serde_json::json!({
          "mode": mode,
          "n": n,
          "rss_mib": rss,
          "hwm_mib": hwm,
        }))
        .unwrap()
      );
    }
    "contexts" => {
      let mut iso = v8::Isolate::new(new_bounded_params(256));
      let (rss, hwm) = {
        v8::scope!(let hs, &mut iso);
        let mut held: Vec<v8::Global<v8::Context>> = Vec::with_capacity(n);
        for _ in 0..n {
          let ctx = v8::Context::new(hs, Default::default());
          {
            let scope = &mut v8::ContextScope::new(hs, ctx);
            let len = eval_i32(scope, CODE_DENSITY_HOLD);
            assert_eq!(len, 10000);
          }
          held.push(v8::Global::new(hs, ctx));
        }
        let r = rss_mib();
        let h = hwm_mib();
        drop(held);
        (r, h)
      };
      drop(iso);
      println!(
        "{}",
        serde_json::to_string(&serde_json::json!({
          "mode": mode,
          "n": n,
          "rss_mib": rss,
          "hwm_mib": hwm,
        }))
        .unwrap()
      );
    }
    other => {
      eprintln!("Unknown density mode: {other}");
      std::process::exit(2);
    }
  }
}

fn cmd_oom_bomb() {
  init_v8();
  let t0 = mono_ms();
  let mut iso = v8::Isolate::new(new_bounded_params(64));
  let oom = Arc::new(AtomicBool::new(false));
  let iso_handle = iso.thread_safe_handle();
  let near_data = Box::into_raw(Box::new(NearHeapData {
    handle: iso_handle,
    oom: oom.clone(),
  }));
  iso.set_oom_error_handler(oom_error_cb);
  iso.add_near_heap_limit_callback(near_heap_limit_cb, near_data as *mut c_void);

  let script_returned_none = {
    v8::scope!(let hs, &mut iso);
    let ctx = v8::Context::new(hs, Default::default());
    let scope = &mut v8::ContextScope::new(hs, ctx);
    v8::tc_scope!(let tc, scope);
    let s = v8::String::new(tc, CODE_MEM_BOMB).unwrap();
    let sc = v8::Script::compile(tc, s, None).unwrap();
    sc.run(tc).is_none()
  };

  drop(iso);
  unsafe { drop(Box::from_raw(near_data)) };
  let wall_ms = mono_ms() - t0;
  let hwm_after_bomb = hwm_mib();
  let terminated_by_oom = oom.load(AtomicOrd::Acquire) && script_returned_none;

  // Verify next call '1 + 1' === 2 succeeds in the SAME process!
  let mut iso2 = v8::Isolate::new(new_bounded_params(64));
  let recovery_val = {
    v8::scope!(let hs, &mut iso2);
    let ctx = v8::Context::new(hs, Default::default());
    let scope = &mut v8::ContextScope::new(hs, ctx);
    eval_i32(scope, CODE_1PLUS1)
  };
  drop(iso2);

  println!(
    "{}",
    serde_json::to_string(&serde_json::json!({
      "terminated_by_oom": terminated_by_oom,
      "wall_ms": wall_ms,
      "hwm_mib": hwm_after_bomb,
      "recovery_val": recovery_val,
      "recovery_ok": recovery_val == 2,
    }))
    .unwrap()
  );
}

fn cmd_bench_core() {
  init_v8();

  // -------------------------------------------------------------------------
  // Item 2: Warm Sandbox Create + Eval ('1 + 1'), n=50
  // -------------------------------------------------------------------------
  let mut warm_fresh_iso_total = Vec::with_capacity(50);
  let mut warm_fresh_iso_create = Vec::with_capacity(50);
  let mut warm_fresh_iso_ctx_eval = Vec::with_capacity(50);
  let mut warm_fresh_iso_drop = Vec::with_capacity(50);
  for i in 0..55 {
    let t0 = mono_ms();
    let mut iso = v8::Isolate::new(v8::CreateParams::default());
    let t1 = mono_ms();
    let val = {
      v8::scope!(let hs, &mut iso);
      let ctx = v8::Context::new(hs, Default::default());
      let scope = &mut v8::ContextScope::new(hs, ctx);
      eval_i32(scope, CODE_1PLUS1)
    };
    let t2 = mono_ms();
    assert_eq!(val, 2);
    drop(iso);
    let t3 = mono_ms();
    if i >= 5 {
      warm_fresh_iso_create.push(t1 - t0);
      warm_fresh_iso_ctx_eval.push(t2 - t1);
      warm_fresh_iso_drop.push(t3 - t2);
      warm_fresh_iso_total.push(t3 - t0);
    }
  }

  // Pre-warmed Spare Fresh Isolate Pool (n=50)
  let spare_pool = SparePool::new(4);
  let mut warm_spare_iso = Vec::with_capacity(50);
  for i in 0..55 {
    let (val, ms) = spare_pool.wait_ready_then_run(CODE_1PLUS1);
    assert_eq!(val, 2);
    if i >= 5 {
      warm_spare_iso.push(ms);
    }
  }
  drop(spare_pool);

  // Fresh Context on pooled Isolate (n=50)
  let mut warm_pooled_ctx = Vec::with_capacity(50);
  {
    let mut iso = v8::Isolate::new(v8::CreateParams::default());
    for i in 0..55 {
      let t0 = mono_ms();
      let val = {
        v8::scope!(let hs, &mut iso);
        let ctx = v8::Context::new(hs, Default::default());
        let scope = &mut v8::ContextScope::new(hs, ctx);
        eval_i32(scope, CODE_1PLUS1)
      };
      let t1 = mono_ms();
      assert_eq!(val, 2);
      if i >= 5 {
        warm_pooled_ctx.push(t1 - t0);
      }
    }
    drop(iso);
  }

  // -------------------------------------------------------------------------
  // Item 3: Pure JS CPU Compute — Sieve up to 200,000 (verify 17984), n=20
  // -------------------------------------------------------------------------
  let mut sieve_fresh_inner = Vec::with_capacity(20);
  let mut sieve_fresh_total = Vec::with_capacity(20);
  for i in 0..23 {
    let t0 = mono_ms();
    let mut iso = v8::Isolate::new(v8::CreateParams::default());
    let (val, inner_ms) = {
      v8::scope!(let hs, &mut iso);
      let ctx = v8::Context::new(hs, Default::default());
      let scope = &mut v8::ContextScope::new(hs, ctx);
      let te0 = mono_ms();
      let v = eval_i32(scope, CODE_SIEVE);
      let te1 = mono_ms();
      (v, te1 - te0)
    };
    assert_eq!(val, 17984);
    drop(iso);
    let total_ms = mono_ms() - t0;
    if i >= 3 {
      sieve_fresh_inner.push(inner_ms);
      sieve_fresh_total.push(total_ms);
    }
  }

  let mut sieve_pooled_inner = Vec::with_capacity(20);
  let mut sieve_pooled_total = Vec::with_capacity(20);
  {
    let mut iso = v8::Isolate::new(v8::CreateParams::default());
    for i in 0..30 {
      let t0 = mono_ms();
      let (val, inner_ms) = {
        v8::scope!(let hs, &mut iso);
        let ctx = v8::Context::new(hs, Default::default());
        let scope = &mut v8::ContextScope::new(hs, ctx);
        let te0 = mono_ms();
        let v = eval_i32(scope, CODE_SIEVE);
        let te1 = mono_ms();
        (v, te1 - te0)
      };
      let total_ms = mono_ms() - t0;
      assert_eq!(val, 17984);
      if i >= 10 {
        sieve_pooled_inner.push(inner_ms);
        sieve_pooled_total.push(total_ms);
      }
    }
    drop(iso);
  }

  // -------------------------------------------------------------------------
  // Item 4: Pure JS JSON Workload (2,000 objects, verify 26), n=20
  // -------------------------------------------------------------------------
  let mut json_fresh_inner = Vec::with_capacity(20);
  let mut json_fresh_total = Vec::with_capacity(20);
  for i in 0..23 {
    let t0 = mono_ms();
    let mut iso = v8::Isolate::new(v8::CreateParams::default());
    let (val, inner_ms) = {
      v8::scope!(let hs, &mut iso);
      let ctx = v8::Context::new(hs, Default::default());
      let scope = &mut v8::ContextScope::new(hs, ctx);
      let te0 = mono_ms();
      let v = eval_i32(scope, CODE_JSON);
      let te1 = mono_ms();
      (v, te1 - te0)
    };
    assert_eq!(val, 26);
    drop(iso);
    let total_ms = mono_ms() - t0;
    if i >= 3 {
      json_fresh_inner.push(inner_ms);
      json_fresh_total.push(total_ms);
    }
  }

  let mut json_pooled_inner = Vec::with_capacity(20);
  let mut json_pooled_total = Vec::with_capacity(20);
  {
    let mut iso = v8::Isolate::new(v8::CreateParams::default());
    for i in 0..30 {
      let t0 = mono_ms();
      let (val, inner_ms) = {
        v8::scope!(let hs, &mut iso);
        let ctx = v8::Context::new(hs, Default::default());
        let scope = &mut v8::ContextScope::new(hs, ctx);
        let te0 = mono_ms();
        let v = eval_i32(scope, CODE_JSON);
        let te1 = mono_ms();
        (v, te1 - te0)
      };
      let total_ms = mono_ms() - t0;
      assert_eq!(val, 26);
      if i >= 10 {
        json_pooled_inner.push(inner_ms);
        json_pooled_total.push(total_ms);
      }
    }
    drop(iso);
  }

  // -------------------------------------------------------------------------
  // Item 6: Host <-> Guest Boundary Calls
  // -------------------------------------------------------------------------
  let mut now_10k_ms = Vec::with_capacity(10);
  let mut xfer_copy_ms = Vec::with_capacity(20);
  let mut xfer_memfd_ms = Vec::with_capacity(20);
  let mut xfer_extptr_ms = Vec::with_capacity(20);
  let mut echo_1m_ms = Vec::with_capacity(20);

  let len_1m = 1024 * 1024;
  let mut host_buf = vec![0u8; len_1m];
  for (i, b) in host_buf.iter_mut().enumerate() {
    *b = ((i.wrapping_mul(31).wrapping_add(7)) & 0xff) as u8;
  }
  let mut expected_sum: u64 = 0;
  for i in (0..len_1m).step_by(64) {
    expected_sum += host_buf[i] as u64;
  }
  let memfd_buf = SharedMemfd::create(&host_buf);
  let shared_arc_buf = Arc::new(host_buf.clone());

  {
    let mut iso = v8::Isolate::new(v8::CreateParams::default());
    {
      v8::scope!(let hs, &mut iso);
      let ctx = v8::Context::new(hs, Default::default());
      let scope = &mut v8::ContextScope::new(hs, ctx);
      install_host_callbacks(scope);

      // 6a: Scalar __now() x 10,000 (3 warmups + 10 runs)
      let s_now = v8::String::new(scope, CODE_NOW_10K).unwrap();
      let sc_now = v8::Script::compile(scope, s_now, None).unwrap();
      for i in 0..13 {
        let t0 = mono_ms();
        let v = sc_now.run(scope).unwrap().int32_value(scope).unwrap();
        let t1 = mono_ms();
        assert_eq!(v, 1);
        if i >= 3 {
          now_10k_ms.push(t1 - t0);
        }
      }

      // Define guest __sum64 helper
      let setup_s = v8::String::new(
        scope,
        "globalThis.__sum64 = (buf) => { let s = 0; for (let i = 0; i < buf.byteLength; i += 64) s += buf[i]; return s; }; 1;",
      )
      .unwrap();
      let setup_sc = v8::Script::compile(scope, setup_s, None).unwrap();
      setup_sc.run(scope).unwrap();

      let global = ctx.global(scope);
      let k_sum = v8::String::new(scope, "__sum64").unwrap();
      let fn_sum =
        v8::Local::<v8::Function>::try_from(global.get(scope, k_sum.into()).unwrap()).unwrap();
      let undef: v8::Local<v8::Value> = v8::undefined(scope).into();

      // 6b-1: Copy 1 MiB host -> guest -> sum every 64th byte (3 warmups + 20 runs)
      for i in 0..23 {
        let t0 = mono_ms();
        let ab = v8::ArrayBuffer::new(scope, len_1m);
        if let Some(ptr) = ab.data() {
          unsafe {
            std::ptr::copy_nonoverlapping(host_buf.as_ptr(), ptr.as_ptr() as *mut u8, len_1m);
          }
        }
        let u8arr = v8::Uint8Array::new(scope, ab, 0, len_1m).unwrap();
        let res = fn_sum.call(scope, undef, &[u8arr.into()]).unwrap();
        let got = res.number_value(scope).unwrap() as u64;
        let t1 = mono_ms();
        assert_eq!(got, expected_sum);
        if i >= 3 {
          xfer_copy_ms.push(t1 - t0);
        }
      }

      // 6b-2: Zero-copy memfd + MAP_PRIVATE CoW external backing store (3 warmups + 20 runs)
      for i in 0..23 {
        let t0 = mono_ms();
        let bs = memfd_buf.map_private_cow().make_shared();
        let ab = v8::ArrayBuffer::with_backing_store(scope, &bs);
        let u8arr = v8::Uint8Array::new(scope, ab, 0, len_1m).unwrap();
        let res = fn_sum.call(scope, undef, &[u8arr.into()]).unwrap();
        let got = res.number_value(scope).unwrap() as u64;
        let t1 = mono_ms();
        assert_eq!(got, expected_sum);
        if i >= 3 {
          xfer_memfd_ms.push(t1 - t0);
        }
      }

      // 6b-3: Zero-copy direct external backing store (pinned Arc<Vec<u8>>, no mmap syscall)
      unsafe extern "C" fn arc_vec_deleter(
        _data: *mut c_void,
        _len: usize,
        deleter_data: *mut c_void,
      ) {
        if !deleter_data.is_null() {
          unsafe { drop(Arc::from_raw(deleter_data as *const Vec<u8>)) };
        }
      }
      for i in 0..23 {
        let t0 = mono_ms();
        let cloned = shared_arc_buf.clone();
        let ptr = cloned.as_ptr() as *mut c_void;
        let raw = Arc::into_raw(cloned) as *mut c_void;
        let bs = unsafe {
          v8::ArrayBuffer::new_backing_store_from_ptr(ptr, len_1m, arc_vec_deleter, raw)
        }
        .make_shared();
        let ab = v8::ArrayBuffer::with_backing_store(scope, &bs);
        let u8arr = v8::Uint8Array::new(scope, ab, 0, len_1m).unwrap();
        let res = fn_sum.call(scope, undef, &[u8arr.into()]).unwrap();
        let got = res.number_value(scope).unwrap() as u64;
        let t1 = mono_ms();
        assert_eq!(got, expected_sum);
        if i >= 3 {
          xfer_extptr_ms.push(t1 - t0);
        }
      }

      // Bonus: Guest -> Host __echo(u8arr) 1 MiB x 20
      let bs = memfd_buf.map_private_cow().make_shared();
      let ab = v8::ArrayBuffer::with_backing_store(scope, &bs);
      let u8arr = v8::Uint8Array::new(scope, ab, 0, len_1m).unwrap();
      let k_buf = v8::String::new(scope, "__testBuf").unwrap();
      global.set(scope, k_buf.into(), u8arr.into());
      let s_echo = v8::String::new(scope, "__echo(__testBuf)").unwrap();
      let sc_echo = v8::Script::compile(scope, s_echo, None).unwrap();
      for i in 0..23 {
        let t0 = mono_ms();
        let got = sc_echo.run(scope).unwrap().number_value(scope).unwrap() as u64;
        let t1 = mono_ms();
        assert_eq!(got, expected_sum);
        if i >= 3 {
          echo_1m_ms.push(t1 - t0);
        }
      }
    }
    drop(iso);
  }

  // -------------------------------------------------------------------------
  // Item 8a: Infinite loop while (true) {} with timeout = 50 ms (n=5)
  // -------------------------------------------------------------------------
  let mut timeout_runs_ms = Vec::with_capacity(5);
  let mut timeout_all_clean = true;
  for _ in 0..5 {
    let t0 = mono_ms();
    let mut iso = v8::Isolate::new(v8::CreateParams::default());
    let iso_handle = iso.thread_safe_handle();
    let timed_out = Arc::new(AtomicBool::new(false));
    let done_pair = Arc::new((Mutex::new(false), Condvar::new()));

    let dp_wd = done_pair.clone();
    let to_wd = timed_out.clone();
    let wd = thread::spawn(move || {
      let (mu, cv) = &*dp_wd;
      let g = mu.lock().unwrap();
      let (g, _) = cv
        .wait_timeout_while(g, Duration::from_millis(50), |d| !*d)
        .unwrap();
      if !*g {
        to_wd.store(true, AtomicOrd::Release);
        iso_handle.terminate_execution();
      }
    });

    let returned_none = {
      v8::scope!(let hs, &mut iso);
      let ctx = v8::Context::new(hs, Default::default());
      let scope = &mut v8::ContextScope::new(hs, ctx);
      v8::tc_scope!(let tc, scope);
      let s = v8::String::new(tc, CODE_INF_LOOP).unwrap();
      let sc = v8::Script::compile(tc, s, None).unwrap();
      sc.run(tc).is_none()
    };

    {
      let (mu, cv) = &*done_pair;
      *mu.lock().unwrap() = true;
      cv.notify_one();
    }
    let _ = wd.join();
    drop(iso);
    let wall = mono_ms() - t0;
    if !(timed_out.load(AtomicOrd::Acquire) && returned_none) {
      timeout_all_clean = false;
    }
    timeout_runs_ms.push(wall);
  }

  // -------------------------------------------------------------------------
  // Item 8c: Cross-sandbox isolation (Fresh Isolates AND Fresh Contexts)
  // -------------------------------------------------------------------------
  let iso_isolation_ok = {
    let mut iso1 = v8::Isolate::new(v8::CreateParams::default());
    {
      v8::scope!(let hs, &mut iso1);
      let ctx = v8::Context::new(hs, Default::default());
      let scope = &mut v8::ContextScope::new(hs, ctx);
      assert_eq!(eval_i32(scope, CODE_LEAK_SET), 1);
    }
    drop(iso1);

    let mut iso2 = v8::Isolate::new(v8::CreateParams::default());
    let ok = {
      v8::scope!(let hs, &mut iso2);
      let ctx = v8::Context::new(hs, Default::default());
      let scope = &mut v8::ContextScope::new(hs, ctx);
      eval_i32(scope, CODE_LEAK_CHECK) == 1
    };
    drop(iso2);
    ok
  };

  let ctx_isolation_ok = {
    let mut iso = v8::Isolate::new(v8::CreateParams::default());
    let ok = {
      v8::scope!(let hs, &mut iso);
      let ctx1 = v8::Context::new(hs, Default::default());
      {
        let scope = &mut v8::ContextScope::new(hs, ctx1);
        assert_eq!(eval_i32(scope, CODE_LEAK_SET), 1);
      }
      let ctx2 = v8::Context::new(hs, Default::default());
      let scope = &mut v8::ContextScope::new(hs, ctx2);
      eval_i32(scope, CODE_LEAK_CHECK) == 1
    };
    drop(iso);
    ok
  };

  let now_stats = calc_stats(&now_10k_ms);
  let now_ns_per_call = (now_stats.med * 1e6) / 10000.0;

  let out = serde_json::json!({
    "ptrcomp": cfg!(feature = "ptrcomp"),
    "item2_warm_create_eval": {
      "fresh_isolate_total_ms": calc_stats(&warm_fresh_iso_total),
      "fresh_isolate_create_ms": calc_stats(&warm_fresh_iso_create),
      "fresh_isolate_ctx_eval_ms": calc_stats(&warm_fresh_iso_ctx_eval),
      "fresh_isolate_drop_ms": calc_stats(&warm_fresh_iso_drop),
      "spare_fresh_isolate_ms": calc_stats(&warm_spare_iso),
      "pooled_context_ms": calc_stats(&warm_pooled_ctx),
    },
    "item3_sieve_200k": {
      "fresh_isolate": {
        "inner_eval_ms": calc_stats(&sieve_fresh_inner),
        "total_call_ms": calc_stats(&sieve_fresh_total),
      },
      "pooled_context": {
        "inner_eval_ms": calc_stats(&sieve_pooled_inner),
        "total_call_ms": calc_stats(&sieve_pooled_total),
      },
    },
    "item4_json_2k": {
      "fresh_isolate": {
        "inner_eval_ms": calc_stats(&json_fresh_inner),
        "total_call_ms": calc_stats(&json_fresh_total),
      },
      "pooled_context": {
        "inner_eval_ms": calc_stats(&json_pooled_inner),
        "total_call_ms": calc_stats(&json_pooled_total),
      },
    },
    "item6_boundary": {
      "now_10k_total_ms": now_stats,
      "now_ns_per_call": now_ns_per_call,
      "xfer_1mib_copy_ms": calc_stats(&xfer_copy_ms),
      "xfer_1mib_zero_copy_memfd_ms": calc_stats(&xfer_memfd_ms),
      "xfer_1mib_zero_copy_extptr_ms": calc_stats(&xfer_extptr_ms),
      "echo_1mib_guest_to_host_ms": calc_stats(&echo_1m_ms),
      "expected_sum": expected_sum,
    },
    "item8a_timeout_50ms": {
      "clean_termination": timeout_all_clean,
      "wall_ms": calc_stats(&timeout_runs_ms),
      "raw_ms": timeout_runs_ms,
    },
    "item8c_cross_sandbox_isolation": {
      "fresh_isolate_ok": iso_isolation_ok,
      "pooled_context_ok": ctx_isolation_ok,
    }
  });

  println!("{}", serde_json::to_string_pretty(&out).unwrap());
}

fn main() {
  let _ = START_INSTANT.set(Instant::now());
  let args: Vec<String> = std::env::args().collect();
  if args.len() < 2 {
    eprintln!("Usage: purejs-v8 <cold [--hwm]|bench-core|heavy-graph|density <isolates|contexts> <n>|oom-bomb>");
    std::process::exit(2);
  }

  match args[1].as_str() {
    "cold" => cmd_cold(args.iter().any(|a| a == "--hwm")),
    "bench-core" => cmd_bench_core(),
    "heavy-graph" => cmd_heavy_graph(),
    "density" => {
      let mode = args.get(2).map(String::as_str).unwrap_or("isolates");
      let n: usize = args
        .get(3)
        .and_then(|s| s.parse().ok())
        .expect("missing count");
      cmd_density(mode, n);
    }
    "oom-bomb" => cmd_oom_bomb(),
    other => {
      eprintln!("Unknown subcommand: {other}");
      std::process::exit(2);
    }
  }
}
