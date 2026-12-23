/**
 * Prototype 1: Direct V8 C++ Native Addon for Node.js (v8_direct.node)
 *
 * Directly drives V8 13.6 (Node 24's own V8 symbols) without isolated-vm:
 *  1. V8 Startup Snapshot (v8::SnapshotCreator) with C++ external_references
 *     for the entire 8.41 MB rifty guest.js bundle (plus Context Snapshot mode).
 *  2. Native in-thread C++ host bridge (write, now, random, timerStart,
 *     timerClear, exhausted, call) — zero ThreePhaseTask, zero cross-isolate
 *     JS hops, zero ExternalCopy overhead.
 *  3. Native C++ min-heap event loop + condition_variable per isolate thread.
 *  4. Strict bounded ArrayBuffer::Allocator + immediate NearHeapLimitCallback
 *     termination (no +1 GB overshoot like isolated-vm).
 *  5. Direct synchronous SetPromiseRejectCallback delivering the EXACT original
 *     JS reason object (strong Global<Promise> -> zero GC loss, keeps .code &
 *     [cause], zero Proxy-trap execution in C++, no NATURAL_EXIT poll loop).
 *  6. Zero-copy Copy-on-Write (memfd + MAP_PRIVATE) template buffer sharing.
 *  7. Clean synchronous teardown on the isolate's own thread (TaskQueue atomic
 *     close -> no Wasm Code GC deadlock, no 100ms RELEASE_WAIT_MS, optional
 *     malloc_trim(0)).
 */

#include <node.h>
#include <v8.h>
#include <v8-snapshot.h>
#include <uv.h>

#include <atomic>
#include <chrono>
#include <cmath>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <functional>
#include <malloc.h>
#include <memory>
#include <mutex>
#include <queue>
#include <string>
#include <sys/mman.h>
#include <sys/random.h>
#include <thread>
#include <time.h>
#include <unistd.h>
#include <unordered_map>
#include <vector>

namespace v8direct {

using namespace v8;

static node::MultiIsolatePlatform* g_platform = nullptr;

// ---------------------------------------------------------------------------
// Monotonic & wall clock helpers
// ---------------------------------------------------------------------------
static inline double MonoMs() {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return static_cast<double>(ts.tv_sec) * 1000.0 + static_cast<double>(ts.tv_nsec) / 1e6;
}

static inline double EpochMs() {
  struct timespec ts;
  clock_gettime(CLOCK_REALTIME, &ts);
  return static_cast<double>(ts.tv_sec) * 1000.0 + static_cast<double>(ts.tv_nsec) / 1e6;
}

// ---------------------------------------------------------------------------
// Safe TaskRunner / IsolatePlatformDelegate (immune to Wasm Code GC deadlock)
//
// Unlike isolated-vm's IsolateTaskRunner (which locks a weak_ptr<IsolateEnvironment>
// and can run ~IsolateEnvironment -> isolate->Dispose() on a V8Worker background
// thread while WasmEngine holds its mutex), this runner NEVER owns the Isolate.
// On teardown, Close() marks closed_=true under mutex and drains/drops pending
// tasks BEFORE isolate->Dispose() runs synchronously on the isolate's own thread.
// ---------------------------------------------------------------------------
class DirectTaskRunner : public v8::TaskRunner {
 public:
  struct DelayedItem {
    double due_ms;
    uint64_t seq;
    std::unique_ptr<v8::Task> task;
    bool operator>(const DelayedItem& o) const {
      return due_ms > o.due_ms || (due_ms == o.due_ms && seq > o.seq);
    }
  };

  void SetWakeup(std::function<void()> wake) {
    std::lock_guard<std::mutex> lk(mu_);
    wake_ = std::move(wake);
  }

  void Close() {
    std::deque<std::unique_ptr<v8::Task>> dead_imm;
    std::priority_queue<DelayedItem, std::vector<DelayedItem>, std::greater<DelayedItem>> dead_del;
    {
      std::lock_guard<std::mutex> lk(mu_);
      closed_ = true;
      wake_ = nullptr;
      dead_imm.swap(immediate_);
      dead_del.swap(delayed_);
    }
    // Destroy dropped tasks outside lock
  }

  bool HasPending() {
    std::lock_guard<std::mutex> lk(mu_);
    return !immediate_.empty() || !delayed_.empty();
  }

  double NextDelayedMs() {
    std::lock_guard<std::mutex> lk(mu_);
    if (delayed_.empty()) return -1.0;
    return delayed_.top().due_ms;
  }

  bool DrainReady(double now_ms) {
    std::vector<std::unique_ptr<v8::Task>> ready;
    {
      std::lock_guard<std::mutex> lk(mu_);
      if (closed_) return false;
      while (!immediate_.empty()) {
        ready.push_back(std::move(immediate_.front()));
        immediate_.pop_front();
      }
      while (!delayed_.empty() && delayed_.top().due_ms <= now_ms) {
        ready.push_back(std::move(const_cast<DelayedItem&>(delayed_.top()).task));
        delayed_.pop();
      }
    }
    bool ran = !ready.empty();
    for (auto& t : ready) {
      if (t) t->Run();
    }
    return ran;
  }

  bool IdleTasksEnabled() override { return false; }
  bool NonNestableTasksEnabled() const override { return true; }
  bool NonNestableDelayedTasksEnabled() const override { return true; }

 private:
  void PostTaskImpl(std::unique_ptr<v8::Task> task, const v8::SourceLocation&) override {
    std::function<void()> wake;
    {
      std::lock_guard<std::mutex> lk(mu_);
      if (closed_) return;
      immediate_.push_back(std::move(task));
      wake = wake_;
    }
    if (wake) wake();
  }

  void PostNonNestableTaskImpl(std::unique_ptr<v8::Task> task, const v8::SourceLocation& loc) override {
    PostTaskImpl(std::move(task), loc);
  }

  void PostDelayedTaskImpl(std::unique_ptr<v8::Task> task, double delay_in_seconds, const v8::SourceLocation&) override {
    std::function<void()> wake;
    {
      std::lock_guard<std::mutex> lk(mu_);
      if (closed_) return;
      double due = MonoMs() + std::max(0.0, delay_in_seconds) * 1000.0;
      delayed_.push(DelayedItem{due, ++seq_, std::move(task)});
      wake = wake_;
    }
    if (wake) wake();
  }

  void PostNonNestableDelayedTaskImpl(std::unique_ptr<v8::Task> task, double delay_in_seconds, const v8::SourceLocation& loc) override {
    PostDelayedTaskImpl(std::move(task), delay_in_seconds, loc);
  }

  void PostIdleTaskImpl(std::unique_ptr<v8::IdleTask>, const v8::SourceLocation&) override {}

  std::mutex mu_;
  bool closed_ = false;
  uint64_t seq_ = 0;
  std::function<void()> wake_;
  std::deque<std::unique_ptr<v8::Task>> immediate_;
  std::priority_queue<DelayedItem, std::vector<DelayedItem>, std::greater<DelayedItem>> delayed_;
};

class DirectPlatformDelegate : public node::IsolatePlatformDelegate {
 public:
  DirectPlatformDelegate() : runner_(std::make_shared<DirectTaskRunner>()) {}
  std::shared_ptr<v8::TaskRunner> GetForegroundTaskRunner() override { return runner_; }
  bool IdleTasksEnabled() override { return false; }
  std::shared_ptr<DirectTaskRunner> runner() const { return runner_; }

 private:
  std::shared_ptr<DirectTaskRunner> runner_;
};

// ---------------------------------------------------------------------------
// Strict Bounded ArrayBuffer::Allocator (zero overshoot!)
// ---------------------------------------------------------------------------
class BoundedAllocator : public v8::ArrayBuffer::Allocator {
 public:
  explicit BoundedAllocator(size_t limit_bytes) : limit_(limit_bytes) {}

  void SetIsolate(v8::Isolate* iso, std::atomic<bool>* oom_flag) {
    isolate_ = iso;
    oom_flag_ = oom_flag;
  }

  void ResetUsage() {
    used_.store(0, std::memory_order_relaxed);
  }

  size_t used() const { return used_.load(std::memory_order_relaxed); }

  void* Allocate(size_t length) override {
    if (!TryReserve(length)) return nullptr;
    void* p = std::calloc(length ? length : 1, 1);
    if (!p) used_.fetch_sub(length, std::memory_order_relaxed);
    return p;
  }

  void* AllocateUninitialized(size_t length) override {
    if (!TryReserve(length)) return nullptr;
    void* p = std::malloc(length ? length : 1);
    if (!p) used_.fetch_sub(length, std::memory_order_relaxed);
    return p;
  }

  void Free(void* data, size_t length) override {
    std::free(data);
    used_.fetch_sub(length, std::memory_order_relaxed);
  }

 private:
  bool TryReserve(size_t length) {
    if (length == 0) return true;
    size_t cur = used_.load(std::memory_order_relaxed);
    while (true) {
      if (cur + length > limit_) {
        if (length <= 64 && isolate_ && oom_flag_) {
          // Tiny materialized TypedArray: allow + immediately terminate cleanly
          oom_flag_->store(true, std::memory_order_release);
          isolate_->TerminateExecution();
          used_.fetch_add(length, std::memory_order_relaxed);
          return true;
        }
        return false;
      }
      if (used_.compare_exchange_weak(cur, cur + length, std::memory_order_relaxed)) {
        return true;
      }
    }
  }

  size_t limit_;
  std::atomic<size_t> used_{0};
  v8::Isolate* isolate_ = nullptr;
  std::atomic<bool>* oom_flag_ = nullptr;
};

// ---------------------------------------------------------------------------
// Zero-Copy Copy-on-Write Template Store (memfd + MAP_PRIVATE)
// ---------------------------------------------------------------------------
struct SharedTemplate {
  int fd = -1;
  size_t size = 0;

  ~SharedTemplate() {
    if (fd >= 0) close(fd);
  }

  static std::shared_ptr<SharedTemplate> Create(const uint8_t* data, size_t len) {
    int fd = memfd_create("rifty-tpl", MFD_CLOEXEC);
    if (fd < 0) return nullptr;
    if (ftruncate(fd, static_cast<off_t>(len)) != 0) {
      close(fd);
      return nullptr;
    }
    size_t written = 0;
    while (written < len) {
      ssize_t n = pwrite(fd, data + written, len - written, static_cast<off_t>(written));
      if (n <= 0) {
        close(fd);
        return nullptr;
      }
      written += static_cast<size_t>(n);
    }
    auto tpl = std::make_shared<SharedTemplate>();
    tpl->fd = fd;
    tpl->size = len;
    return tpl;
  }

  // Maps a fresh private Copy-on-Write view for one isolate: 0 memcpy, 0 physical RAM until written!
  std::unique_ptr<v8::BackingStore> MapPrivateCoW() const {
    if (size == 0) {
      return v8::ArrayBuffer::NewBackingStore(nullptr, 0, [](void*, size_t, void*) {}, nullptr);
    }
    void* ptr = mmap(nullptr, size, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    if (ptr == MAP_FAILED) return nullptr;
    return v8::ArrayBuffer::NewBackingStore(
        ptr, size,
        [](void* p, size_t len, void*) {
          if (p && len > 0) munmap(p, len);
        },
        nullptr);
  }
};

// ---------------------------------------------------------------------------
// Per-run Native Guest State (stored at isolate->SetData(0, state))
// ---------------------------------------------------------------------------
struct TimerEntry {
  int32_t id;
  double due_ms;
  double interval_ms;
  bool repeat;
  uint64_t gen;
  bool operator>(const TimerEntry& o) const {
    return due_ms > o.due_ms || (due_ms == o.due_ms && gen > o.gen);
  }
};

struct OutputBuffer {
  size_t cap;
  size_t kept = 0;
  bool truncated = false;
  std::string out;
  std::string err;

  explicit OutputBuffer(size_t max_bytes) : cap(max_bytes) {}

  void Write(int fd, const uint8_t* data, size_t len) {
    size_t room = (kept < cap) ? (cap - kept) : 0;
    if (len > room) truncated = true;
    size_t take = std::min(room, len);
    if (take == 0) return;
    if (fd == 1) out.append(reinterpret_cast<const char*>(data), take);
    else err.append(reinterpret_cast<const char*>(data), take);
    kept += take;
  }
};

struct RunState {
  v8::Isolate* isolate = nullptr;
  double origin_mono_ms = 0.0;
  double time_origin_epoch_ms = 0.0;
  bool allow_sab = true;
  std::vector<std::string> host_functions;
  OutputBuffer output;

  // Native timer table (single-threaded on isolate thread)
  uint64_t timer_gen = 0;
  std::unordered_map<int32_t, uint64_t> active_timers;
  std::priority_queue<TimerEntry, std::vector<TimerEntry>, std::greater<TimerEntry>> timer_heap;

  // Strong unhandled rejections queue (never lost to GC!)
  struct PendingRejection {
    v8::Global<v8::Promise> promise;
    v8::Global<v8::Value> reason;
  };
  std::vector<PendingRejection> pending_rejections;

  // Termination flags
  std::atomic<bool> oom{false};
  std::atomic<bool> timed_out{false};
  bool import_gap_hit = false;

  // Event loop wakeup for background V8 tasks / timeout
  std::mutex loop_mu;
  std::condition_variable loop_cv;
  bool wakeup_flag = false;

  explicit RunState(size_t max_output_bytes) : output(max_output_bytes) {
    origin_mono_ms = MonoMs();
    time_origin_epoch_ms = EpochMs();
  }

  void Wake() {
    {
      std::lock_guard<std::mutex> lk(loop_mu);
      wakeup_flag = true;
    }
    loop_cv.notify_one();
  }

  void ClearRejections() {
    pending_rejections.clear();
  }
};

static inline RunState* GetRunState(v8::Isolate* iso) {
  return static_cast<RunState*>(iso->GetData(0));
}

// ---------------------------------------------------------------------------
// Native C++ Host Bridge Callbacks (registered in V8 Snapshot external_references!)
// ---------------------------------------------------------------------------
static void RefuseGuest(v8::Isolate* iso, const char* msg) {
  std::string full = std::string("isolate-host bridge: ") + msg;
  auto err = v8::Exception::TypeError(
      v8::String::NewFromUtf8(iso, full.c_str(), v8::NewStringType::kNormal).ToLocalChecked());
  iso->ThrowException(err);
}

static void BridgeWrite(const v8::FunctionCallbackInfo<v8::Value>& info) {
  auto* iso = info.GetIsolate();
  auto* st = GetRunState(iso);
  if (!st) return;
  if (info.Length() < 2 || !info[0]->IsInt32()) {
    RefuseGuest(iso, "write: fd must be 1 or 2");
    return;
  }
  int fd = info[0].As<v8::Int32>()->Value();
  if (fd != 1 && fd != 2) {
    RefuseGuest(iso, "write: fd must be 1 or 2");
    return;
  }
  if (!info[1]->IsUint8Array()) {
    RefuseGuest(iso, "write: bytes must be a Uint8Array");
    return;
  }
  auto view = info[1].As<v8::Uint8Array>();
  size_t len = view->ByteLength();
  if (len == 0) return;
  // Direct zero-copy read from guest ArrayBuffer backing store!
  if (view->HasBuffer()) {
    auto buf = view->Buffer();
    const uint8_t* base = static_cast<const uint8_t*>(buf->Data());
    st->output.Write(fd, base + view->ByteOffset(), len);
  } else {
    // Small on-heap TypedArray (<= 64 bytes) — copy to stack buffer
    uint8_t stack_buf[128];
    if (len <= sizeof(stack_buf)) {
      view->CopyContents(stack_buf, len);
      st->output.Write(fd, stack_buf, len);
    } else {
      std::vector<uint8_t> tmp(len);
      view->CopyContents(tmp.data(), len);
      st->output.Write(fd, tmp.data(), len);
    }
  }
}

static void BridgeNow(const v8::FunctionCallbackInfo<v8::Value>& info) {
  auto* iso = info.GetIsolate();
  auto* st = GetRunState(iso);
  double val = st ? (MonoMs() - st->origin_mono_ms) : 0.0;
  info.GetReturnValue().Set(val);
}

static void BridgeRandom(const v8::FunctionCallbackInfo<v8::Value>& info) {
  auto* iso = info.GetIsolate();
  if (info.Length() < 1 || !info[0]->IsNumber()) {
    RefuseGuest(iso, "random: length must be an integer in 0..65536");
    return;
  }
  double dn = info[0].As<v8::Number>()->Value();
  int32_t n = static_cast<int32_t>(dn);
  if (dn != static_cast<double>(n) || n < 0 || n > 65536) {
    RefuseGuest(iso, "random: length must be an integer in 0..65536");
    return;
  }
  auto ab = v8::ArrayBuffer::New(iso, static_cast<size_t>(n));
  if (n > 0) {
    uint8_t* ptr = static_cast<uint8_t*>(ab->Data());
    size_t got = 0;
    while (got < static_cast<size_t>(n)) {
      ssize_t r = getrandom(ptr + got, static_cast<size_t>(n) - got, 0);
      if (r < 0) {
        if (errno == EINTR) continue;
        RefuseGuest(iso, "random failed");
        return;
      }
      got += static_cast<size_t>(r);
    }
  }
  info.GetReturnValue().Set(v8::Uint8Array::New(ab, 0, static_cast<size_t>(n)));
}

static void BridgeTimerStart(const v8::FunctionCallbackInfo<v8::Value>& info) {
  auto* iso = info.GetIsolate();
  auto* st = GetRunState(iso);
  if (!st) return;
  if (info.Length() < 3 || !info[0]->IsInt32() || !info[1]->IsNumber() || !info[2]->IsBoolean()) {
    RefuseGuest(iso, "timerStart: invalid arguments");
    return;
  }
  int32_t id = info[0].As<v8::Int32>()->Value();
  double ms = info[1].As<v8::Number>()->Value();
  bool repeat = info[2].As<v8::Boolean>()->Value();
  if (id < 1 || !(ms >= 0.0 && ms <= 2147483647.0)) {
    RefuseGuest(iso, "timerStart: range error");
    return;
  }
  uint64_t gen = ++st->timer_gen;
  st->active_timers[id] = gen;
  double due = (ms == 0.0) ? MonoMs() : (MonoMs() + ms);
  st->timer_heap.push(TimerEntry{id, due, ms, repeat, gen});
}

static void BridgeTimerClear(const v8::FunctionCallbackInfo<v8::Value>& info) {
  auto* iso = info.GetIsolate();
  auto* st = GetRunState(iso);
  if (!st) return;
  if (info.Length() < 1 || !info[0]->IsInt32()) {
    RefuseGuest(iso, "timerClear: id must be an integer");
    return;
  }
  int32_t id = info[0].As<v8::Int32>()->Value();
  st->active_timers.erase(id);
}

static void BridgeExhausted(const v8::FunctionCallbackInfo<v8::Value>& info) {
  auto* iso = info.GetIsolate();
  auto* st = GetRunState(iso);
  if (st) {
    st->oom.store(true, std::memory_order_release);
    iso->TerminateExecution();
  }
}

static void BridgeCall(const v8::FunctionCallbackInfo<v8::Value>& info) {
  auto* iso = info.GetIsolate();
  RefuseGuest(iso, "call: no host functions");
}

static void BridgeGetTimeOrigin(v8::Local<v8::Name>, const v8::PropertyCallbackInfo<v8::Value>& info) {
  auto* st = GetRunState(info.GetIsolate());
  info.GetReturnValue().Set(st ? st->time_origin_epoch_ms : 0.0);
}

static void BridgeGetAllowSab(v8::Local<v8::Name>, const v8::PropertyCallbackInfo<v8::Value>& info) {
  auto* st = GetRunState(info.GetIsolate());
  info.GetReturnValue().Set(st ? st->allow_sab : true);
}

static void BridgeGetFunctions(v8::Local<v8::Name>, const v8::PropertyCallbackInfo<v8::Value>& info) {
  auto* iso = info.GetIsolate();
  auto* st = GetRunState(iso);
  auto ctx = iso->GetCurrentContext();
  size_t n = st ? st->host_functions.size() : 0;
  auto arr = v8::Array::New(iso, static_cast<int>(n));
  if (st) {
    for (size_t i = 0; i < n; ++i) {
      arr->Set(ctx, static_cast<uint32_t>(i),
               v8::String::NewFromUtf8(iso, st->host_functions[i].c_str()).ToLocalChecked())
          .Check();
    }
  }
  info.GetReturnValue().Set(arr);
}

// Null-terminated external_references table for V8 SnapshotCreator & Isolate::CreateParams
static const intptr_t kExternalReferences[] = {
    reinterpret_cast<intptr_t>(&BridgeWrite),
    reinterpret_cast<intptr_t>(&BridgeNow),
    reinterpret_cast<intptr_t>(&BridgeRandom),
    reinterpret_cast<intptr_t>(&BridgeTimerStart),
    reinterpret_cast<intptr_t>(&BridgeTimerClear),
    reinterpret_cast<intptr_t>(&BridgeExhausted),
    reinterpret_cast<intptr_t>(&BridgeCall),
    reinterpret_cast<intptr_t>(&BridgeGetTimeOrigin),
    reinterpret_cast<intptr_t>(&BridgeGetAllowSab),
    reinterpret_cast<intptr_t>(&BridgeGetFunctions),
    0,
};

static void InstallNativeBridge(v8::Isolate* iso, v8::Local<v8::Context> ctx, bool allow_sab) {
  auto tmpl = v8::ObjectTemplate::New(iso);
  auto set_fn = [&](const char* name, v8::FunctionCallback cb) {
    tmpl->Set(v8::String::NewFromUtf8(iso, name).ToLocalChecked(),
              v8::FunctionTemplate::New(iso, cb));
  };
  set_fn("write", BridgeWrite);
  set_fn("now", BridgeNow);
  set_fn("random", BridgeRandom);
  set_fn("timerStart", BridgeTimerStart);
  set_fn("timerClear", BridgeTimerClear);
  set_fn("exhausted", BridgeExhausted);
  set_fn("call", BridgeCall);
  tmpl->SetNativeDataProperty(v8::String::NewFromUtf8(iso, "timeOrigin").ToLocalChecked(),
                              BridgeGetTimeOrigin);
  tmpl->SetNativeDataProperty(v8::String::NewFromUtf8(iso, "allowSharedArrayBuffer").ToLocalChecked(),
                              BridgeGetAllowSab);
  tmpl->SetNativeDataProperty(v8::String::NewFromUtf8(iso, "functions").ToLocalChecked(),
                              BridgeGetFunctions);

  auto bridge_obj = tmpl->NewInstance(ctx).ToLocalChecked();
  bridge_obj->SetIntegrityLevel(ctx, v8::IntegrityLevel::kFrozen).Check();
  ctx->Global()
      ->DefineOwnProperty(ctx, v8::String::NewFromUtf8(iso, "__riftyIsolateHost").ToLocalChecked(),
                          bridge_obj, v8::PropertyAttribute::None)
      .Check();
  (void)allow_sab;
}

// ---------------------------------------------------------------------------
// Direct V8 Callbacks: NearHeapLimit, PromiseReject, DynamicImport
// ---------------------------------------------------------------------------
static void OOMErrorCb(const char* location, const v8::OOMDetails& details) {
  fprintf(stderr, "[v8-direct] OOMErrorHandler (%s, heap=%d)\n",
          location ? location : "?", details.is_heap_oom ? 1 : 0);
  // Read VmHWM immediately before fast _exit so worker dies cleanly at ~limit+cushion (never +1 GB!)
  if (FILE* f = fopen("/proc/self/status", "r")) {
    char line[256];
    while (fgets(line, sizeof(line), f)) {
      if (strncmp(line, "VmHWM:", 6) == 0) {
        fprintf(stderr, "[v8-direct] %s", line);
        break;
      }
    }
    fclose(f);
  }
  _exit(137);
}

static size_t NearHeapLimitCb(void* data, size_t current_heap_limit, size_t) {
  auto* st = static_cast<RunState*>(data);
  if (st && st->isolate) {
    st->oom.store(true, std::memory_order_release);
    st->isolate->TerminateExecution();
  }
  // Tiny 8 MiB cushion ONLY so V8 can unwind TerminateExecution without fatal abort!
  // Compare with isolated-vm's +1024 MiB (+1 GB) cushion!
  return current_heap_limit + 8 * 1024 * 1024;
}

static void PromiseRejectCb(v8::PromiseRejectMessage msg) {
  auto* iso = v8::Isolate::GetCurrent();
  auto* st = GetRunState(iso);
  if (!st) return;
  auto event = msg.GetEvent();
  auto promise = msg.GetPromise();
  if (event == v8::kPromiseRejectWithNoHandler) {
    v8::Global<v8::Promise> gp(iso, promise);
    v8::Global<v8::Value> gr(iso, msg.GetValue());
    st->pending_rejections.push_back({std::move(gp), std::move(gr)});
  } else if (event == v8::kPromiseHandlerAddedAfterReject) {
    for (auto it = st->pending_rejections.begin(); it != st->pending_rejections.end(); ++it) {
      if (it->promise.Get(iso) == promise) {
        st->pending_rejections.erase(it);
        break;
      }
    }
  }
}

static v8::MaybeLocal<v8::Promise> DynamicImportCb(
    v8::Local<v8::Context> context,
    v8::Local<v8::Data>,
    v8::Local<v8::Value>,
    v8::Local<v8::String>,
    v8::Local<v8::FixedArray>) {
  auto* iso = context->GetIsolate();
  auto* st = GetRunState(iso);
  const char* msg = "Not implemented: isolate-host.dynamic-import";
  if (st) {
    std::string line = std::string("Error: ") + msg + "\n";
    st->output.Write(2, reinterpret_cast<const uint8_t*>(line.data()), line.size());
    st->import_gap_hit = true;
    iso->TerminateExecution();
  }
  auto resolver = v8::Promise::Resolver::New(context).ToLocalChecked();
  resolver
      ->Reject(context, v8::Exception::Error(v8::String::NewFromUtf8(iso, msg).ToLocalChecked()))
      .Check();
  return resolver->GetPromise();
}

// ---------------------------------------------------------------------------
// Snapshot Blob Holder
// ---------------------------------------------------------------------------
struct SnapshotBlob {
  v8::StartupData blob{nullptr, 0};
  bool has_context_snapshot = false;
  double build_ms = 0.0;

  ~SnapshotBlob() {
    delete[] blob.data;
  }
};

static std::shared_ptr<SnapshotBlob> BuildGuestSnapshot(const std::string& guest_source, bool allow_sab, bool keep_code) {
  double t0 = MonoMs();
  auto* iso = v8::Isolate::Allocate();
  auto delegate = std::make_unique<DirectPlatformDelegate>();
  g_platform->RegisterIsolate(iso, delegate.get());

  auto allocator = std::make_shared<BoundedAllocator>(512ULL * 1024 * 1024);
  v8::Isolate::CreateParams params;
  params.array_buffer_allocator_shared = allocator;
  params.external_references = kExternalReferences;

  auto snap = std::make_shared<SnapshotBlob>();
  RunState boot_state(1024 * 1024);
  boot_state.isolate = iso;
  boot_state.allow_sab = allow_sab;

  bool ok = true;
  {
    v8::SnapshotCreator creator(iso, params);
    iso->SetData(0, &boot_state);
    {
      v8::HandleScope hs(iso);
      // 1. Minimal default context (tiny)
      auto default_ctx = v8::Context::New(iso);
      creator.SetDefaultContext(default_ctx);

      // 2. Booted guest context (index 0 in Context::FromSnapshot)
      auto guest_ctx = v8::Context::New(iso);
      {
        v8::Context::Scope cs(guest_ctx);
        InstallNativeBridge(iso, guest_ctx, allow_sab);

        v8::TryCatch tc(iso);
        auto src = v8::String::NewFromUtf8(iso, guest_source.data(), v8::NewStringType::kNormal,
                                           static_cast<int>(guest_source.size()))
                       .ToLocalChecked();
        v8::ScriptOrigin origin(v8::String::NewFromUtf8Literal(iso, "rifty-isolate-guest.js"));
        v8::Local<v8::Script> script;
        if (!v8::Script::Compile(guest_ctx, src, &origin).ToLocal(&script) ||
            script->Run(guest_ctx).IsEmpty()) {
          v8::String::Utf8Value err(iso, tc.Exception());
          int line = -1;
          if (!tc.Message().IsEmpty()) {
            line = tc.Message()->GetLineNumber(guest_ctx).FromMaybe(-1);
          }
          fprintf(stderr, "[v8-direct] snapshot boot failed at line %d: %s\n", line, *err ? *err : "(unknown)");
          ok = false;
        } else {
          iso->PerformMicrotaskCheckpoint();
        }
      }
      if (ok) {
        creator.AddContext(guest_ctx);
        snap->has_context_snapshot = true;
      }
    }

    if (ok) {
      snap->blob = creator.CreateBlob(keep_code ? v8::SnapshotCreator::FunctionCodeHandling::kKeep
                                                : v8::SnapshotCreator::FunctionCodeHandling::kClear);
    }
    iso->SetData(0, nullptr);
    delegate->runner()->Close();
  }
  // SnapshotCreator destructor disposed the isolate; unregister from platform now.
  g_platform->UnregisterIsolate(iso);
  if (!ok) return nullptr;

  snap->build_ms = MonoMs() - t0;
  return snap;
}

// ---------------------------------------------------------------------------
// Core Execution Engine: runs a guest script inside an existing Context
// ---------------------------------------------------------------------------
struct RunOptions {
  std::string code;
  uint32_t memory_limit_mb = 256;
  uint32_t timeout_ms = 30000;
  uint32_t max_output_bytes = 1024 * 1024;
  bool allow_sab = true;
  bool trim_malloc = false;
  std::shared_ptr<SharedTemplate> tpl;
};

struct RunTimings {
  double isolate_ms = 0;
  double context_ms = 0;
  double compile_ms = 0;
  double boot_ms = 0;
  double tpl_map_ms = 0;
  double run_ms = 0;
  double dispose_ms = 0;
  double total_ms = 0;
};

struct RunResult {
  std::string stdout_str;
  std::string stderr_str;
  int exit_code = 0;
  bool has_exit_code = true;
  std::string termination;  // "", "timeout", "memory"
  bool truncated = false;
  RunTimings timings;
};

// Deliver all strong pending unhandled rejections directly into guest __riftyGuest.rejection(reason)
static void DeliverRejections(v8::Isolate* iso, v8::Local<v8::Context> ctx,
                              v8::Local<v8::Function> rej_fn, RunState* st) {
  while (!st->pending_rejections.empty()) {
    auto batch = std::move(st->pending_rejections);
    st->pending_rejections.clear();
    for (auto& item : batch) {
      if (st->oom.load(std::memory_order_acquire) || st->timed_out.load(std::memory_order_acquire))
        return;
      auto reason = item.reason.Get(iso);
      v8::Local<v8::Value> argv[1] = {reason};
      v8::TryCatch tc(iso);
      (void)rej_fn->Call(ctx, v8::Undefined(iso), 1, argv).IsEmpty();
      iso->PerformMicrotaskCheckpoint();
    }
  }
}

static void RunInContext(v8::Isolate* iso, v8::Local<v8::Context> ctx,
                         DirectTaskRunner* task_runner, RunState* st,
                         const RunOptions& opts, RunResult& res,
                         bool update_time_origin) {
  v8::Context::Scope cs(ctx);
  auto global = ctx->Global();

  // If restored from snapshot, update performance.timeOrigin to THIS call's exact epoch!
  if (update_time_origin) {
    v8::Local<v8::Value> perf_val;
    if (global->Get(ctx, v8::String::NewFromUtf8Literal(iso, "performance")).ToLocal(&perf_val) &&
        perf_val->IsObject()) {
      auto perf = perf_val.As<v8::Object>();
      (void)perf->DefineOwnProperty(
          ctx, v8::String::NewFromUtf8Literal(iso, "timeOrigin"),
          v8::Number::New(iso, st->time_origin_epoch_ms),
          static_cast<v8::PropertyAttribute>(v8::ReadOnly | v8::DontDelete)).FromMaybe(false);
    }
  }

  // Optional zero-copy CoW template injection
  if (opts.tpl) {
    double tt0 = MonoMs();
    auto bs = opts.tpl->MapPrivateCoW();
    if (bs) {
      auto ab = v8::ArrayBuffer::New(iso, std::move(bs));
      auto u8 = v8::Uint8Array::New(ab, 0, opts.tpl->size);
      global->Set(ctx, v8::String::NewFromUtf8Literal(iso, "__tpl"), u8).Check();
    }
    res.timings.tpl_map_ms = MonoMs() - tt0;
  }

  // Extract __riftyGuest methods directly (C++ locals, zero cross-isolate references!)
  auto guest_key = v8::String::NewFromUtf8Literal(iso, "__riftyGuest");
  auto guest_val = global->Get(ctx, guest_key).ToLocalChecked();
  auto guest = guest_val.As<v8::Object>();
  auto fn_run = guest->Get(ctx, v8::String::NewFromUtf8Literal(iso, "run")).ToLocalChecked().As<v8::Function>();
  auto fn_fire = guest->Get(ctx, v8::String::NewFromUtf8Literal(iso, "fire")).ToLocalChecked().As<v8::Function>();
  auto fn_rej = guest->Get(ctx, v8::String::NewFromUtf8Literal(iso, "rejection")).ToLocalChecked().As<v8::Function>();
  auto fn_status = guest->Get(ctx, v8::String::NewFromUtf8Literal(iso, "status")).ToLocalChecked().As<v8::Function>();
  global->Delete(ctx, guest_key).Check();

  // Start watchdog thread only if timeout_ms < 1e9 (actually lightweight check in wait loop + external watchdog for tight loops)
  double deadline_ms = MonoMs() + static_cast<double>(opts.timeout_ms);
  std::atomic<bool> done{false};
  std::mutex wd_mu;
  std::condition_variable wd_cv;
  std::thread watchdog([&]() {
    std::unique_lock<std::mutex> lk(wd_mu);
    auto dur = std::chrono::milliseconds(opts.timeout_ms);
    if (!wd_cv.wait_for(lk, dur, [&]() { return done.load(std::memory_order_acquire); })) {
      st->timed_out.store(true, std::memory_order_release);
      iso->TerminateExecution();
      st->Wake();
    }
  });

  double tr0 = MonoMs();
  {
    v8::TryCatch tc(iso);
    v8::Local<v8::Value> arg =
        v8::String::NewFromUtf8(iso, opts.code.data(), v8::NewStringType::kNormal,
                                static_cast<int>(opts.code.size()))
            .ToLocalChecked();
    v8::Local<v8::Value> call_res;
    v8::Local<v8::Promise> run_promise;
    if (fn_run->Call(ctx, v8::Undefined(iso), 1, &arg).ToLocal(&call_res) && call_res->IsPromise()) {
      run_promise = call_res.As<v8::Promise>();
    }
    iso->PerformMicrotaskCheckpoint();
    DeliverRejections(iso, ctx, fn_rej, st);

    // Native event loop: run until run_promise settles (or termination)
    while (!st->oom.load(std::memory_order_acquire) &&
           !st->timed_out.load(std::memory_order_acquire) &&
           !st->import_gap_hit &&
           !run_promise.IsEmpty() &&
           run_promise->State() == v8::Promise::kPending) {
      double now_ms = MonoMs();
      bool did_work = false;

      // 1. Drain ready V8 platform foreground tasks (e.g., async Wasm)
      if (task_runner && task_runner->DrainReady(now_ms)) {
        iso->PerformMicrotaskCheckpoint();
        DeliverRejections(iso, ctx, fn_rej, st);
        did_work = true;
      }

      // 2. Fire due native timers
      while (!st->timer_heap.empty() && st->timer_heap.top().due_ms <= now_ms) {
        auto item = st->timer_heap.top();
        st->timer_heap.pop();
        auto it = st->active_timers.find(item.id);
        if (it == st->active_timers.end() || it->second != item.gen) continue;
        if (!item.repeat) st->active_timers.erase(it);
        double tick_start = MonoMs();
        v8::Local<v8::Value> tid = v8::Int32::New(iso, item.id);
        v8::TryCatch ttc(iso);
        (void)fn_fire->Call(ctx, v8::Undefined(iso), 1, &tid).IsEmpty();
        iso->PerformMicrotaskCheckpoint();
        DeliverRejections(iso, ctx, fn_rej, st);
        if (item.repeat) {
          auto it2 = st->active_timers.find(item.id);
          if (it2 != st->active_timers.end() && it2->second == item.gen) {
            double next_delay = std::max(1.0, std::ceil(tick_start + item.interval_ms - MonoMs()));
            st->timer_heap.push(TimerEntry{item.id, MonoMs() + next_delay, item.interval_ms, true, item.gen});
          }
        }
        did_work = true;
        if (st->oom.load(std::memory_order_acquire) ||
            st->timed_out.load(std::memory_order_acquire) ||
            run_promise->State() != v8::Promise::kPending) {
          break;
        }
      }

      if (did_work) continue;
      if (run_promise->State() != v8::Promise::kPending) break;

      // Clean expired/cancelled entries from top of timer heap
      while (!st->timer_heap.empty()) {
        auto& top = st->timer_heap.top();
        auto it = st->active_timers.find(top.id);
        if (it != st->active_timers.end() && it->second == top.gen) break;
        st->timer_heap.pop();
      }

      // Compute next wakeup deadline
      double next_ms = deadline_ms;
      if (!st->timer_heap.empty()) next_ms = std::min(next_ms, st->timer_heap.top().due_ms);
      if (task_runner) {
        double d = task_runner->NextDelayedMs();
        if (d >= 0.0) next_ms = std::min(next_ms, d);
      }
      double wait_ms = next_ms - MonoMs();
      if (wait_ms <= 0.0) {
        if (MonoMs() >= deadline_ms) {
          st->timed_out.store(true, std::memory_order_release);
          break;
        }
        continue;
      }

      std::unique_lock<std::mutex> lk(st->loop_mu);
      if (!st->wakeup_flag && !(task_runner && task_runner->HasPending())) {
        st->loop_cv.wait_for(lk, std::chrono::microseconds(static_cast<int64_t>(wait_ms * 1000.0)));
      }
      st->wakeup_flag = false;
    }

    // Handle NATURAL_EXIT synchronously!
    if (!st->oom.load(std::memory_order_acquire) &&
        !st->timed_out.load(std::memory_order_acquire) &&
        !st->import_gap_hit &&
        !run_promise.IsEmpty() &&
        run_promise->State() == v8::Promise::kFulfilled) {
      v8::Local<v8::Value> val = run_promise->Result();
      // Deliver any rejections from 'exit' listeners before calling status()
      DeliverRejections(iso, ctx, fn_rej, st);
      auto nat_str = v8::String::NewFromUtf8Literal(iso, "isolate-host:natural-exit");
      while (val->IsString() && val->StrictEquals(nat_str)) {
        v8::TryCatch stc(iso);
        if (!fn_status->Call(ctx, v8::Undefined(iso), 0, nullptr).ToLocal(&val)) {
          val = v8::Int32::New(iso, 1);
          break;
        }
        iso->PerformMicrotaskCheckpoint();
        DeliverRejections(iso, ctx, fn_rej, st);
      }
      if (val->IsInt32()) {
        int32_t c = val.As<v8::Int32>()->Value();
        res.exit_code = (c >= 0 && c <= 255) ? c : 1;
      } else {
        res.exit_code = 1;
      }
      res.has_exit_code = true;
    } else if (st->import_gap_hit) {
      res.exit_code = 1;
      res.has_exit_code = true;
    } else if (st->oom.load(std::memory_order_acquire)) {
      res.has_exit_code = false;
      res.termination = "memory";
    } else if (st->timed_out.load(std::memory_order_acquire)) {
      res.has_exit_code = false;
      res.termination = "timeout";
    } else {
      res.exit_code = 1;
      res.has_exit_code = true;
    }
  }
  res.timings.run_ms = MonoMs() - tr0;

  done.store(true, std::memory_order_release);
  wd_cv.notify_one();
  watchdog.join();

  st->ClearRejections();
  res.stdout_str = std::move(st->output.out);
  res.stderr_str = std::move(st->output.err);
  res.truncated = st->output.truncated;
}

// ---------------------------------------------------------------------------
// Execution Mode A (code-cache) & Mode B (snapshot-isolate): Fresh Isolate per call
// ---------------------------------------------------------------------------
static std::mutex g_cache_mu;
static std::vector<uint8_t> g_code_cache;

static RunResult RunFreshIsolate(const RunOptions& opts,
                                 const std::string* guest_source,
                                 const std::shared_ptr<SnapshotBlob>& snap) {
  RunResult res;
  double t_total0 = MonoMs();

  double t0 = MonoMs();
  auto* iso = v8::Isolate::Allocate();
  auto delegate = std::make_unique<DirectPlatformDelegate>();
  g_platform->RegisterIsolate(iso, delegate.get());

  size_t limit_bytes = static_cast<size_t>(opts.memory_limit_mb) * 1024ULL * 1024ULL;
  auto allocator = std::make_shared<BoundedAllocator>(limit_bytes);

  v8::Isolate::CreateParams params;
  params.array_buffer_allocator_shared = allocator;
  params.constraints.set_max_old_generation_size_in_bytes(limit_bytes);
  // Keep young space proportional (4–16 MiB)
  size_t young_mb = std::max<size_t>(2, std::min<size_t>(16, opts.memory_limit_mb / 8));
  params.constraints.set_max_young_generation_size_in_bytes(young_mb * 1024ULL * 1024ULL);
  params.external_references = kExternalReferences;
  if (snap) {
    params.snapshot_blob = &snap->blob;
  }

  v8::Isolate::Initialize(iso, params);

  RunState st(opts.max_output_bytes);
  st.isolate = iso;
  st.allow_sab = opts.allow_sab;
  allocator->SetIsolate(iso, &st.oom);
  delegate->runner()->SetWakeup([&st]() { st.Wake(); });

  iso->SetData(0, &st);
  iso->SetOOMErrorHandler(OOMErrorCb);
  iso->AddNearHeapLimitCallback(NearHeapLimitCb, &st);
  iso->SetPromiseRejectCallback(PromiseRejectCb);
  iso->SetHostImportModuleDynamicallyCallback(DynamicImportCb);
  res.timings.isolate_ms = MonoMs() - t0;

  {
    v8::Isolate::Scope iso_scope(iso);
    v8::HandleScope hs(iso);

    double tc0 = MonoMs();
    v8::Local<v8::Context> ctx;
    if (snap) {
      ctx = v8::Context::FromSnapshot(iso, 0).ToLocalChecked();
      res.timings.context_ms = MonoMs() - tc0;
    } else {
      ctx = v8::Context::New(iso);
      {
        v8::Context::Scope cs(ctx);
        InstallNativeBridge(iso, ctx, opts.allow_sab);
      }
      res.timings.context_ms = MonoMs() - tc0;

      // Compile with V8 code cache + run guest.js
      v8::Context::Scope cs(ctx);
      double tcomp0 = MonoMs();
      v8::ScriptOrigin origin(v8::String::NewFromUtf8Literal(iso, "rifty-isolate-guest.js"));
      auto src = v8::String::NewFromUtf8(iso, guest_source->data(), v8::NewStringType::kNormal,
                                         static_cast<int>(guest_source->size()))
                     .ToLocalChecked();
      std::vector<uint8_t> local_cache;
      {
        std::lock_guard<std::mutex> lk(g_cache_mu);
        local_cache = g_code_cache;
      }
      v8::Local<v8::Script> script;
      if (!local_cache.empty()) {
        auto* cd = new v8::ScriptCompiler::CachedData(local_cache.data(),
                                                      static_cast<int>(local_cache.size()),
                                                      v8::ScriptCompiler::CachedData::BufferNotOwned);
        v8::ScriptCompiler::Source source(src, origin, cd);
        script = v8::ScriptCompiler::Compile(ctx, &source, v8::ScriptCompiler::kConsumeCodeCache)
                     .ToLocalChecked();
      } else {
        v8::ScriptCompiler::Source source(src, origin);
        auto unbound = v8::ScriptCompiler::CompileUnboundScript(iso, &source).ToLocalChecked();
        std::unique_ptr<v8::ScriptCompiler::CachedData> produced(
            v8::ScriptCompiler::CreateCodeCache(unbound));
        if (produced) {
          std::lock_guard<std::mutex> lk(g_cache_mu);
          if (g_code_cache.empty()) {
            g_code_cache.assign(produced->data, produced->data + produced->length);
          }
        }
        script = unbound->BindToCurrentContext();
      }
      res.timings.compile_ms = MonoMs() - tcomp0;

      double tboot0 = MonoMs();
      v8::TryCatch tc(iso);
      (void)script->Run(ctx).IsEmpty();
      iso->PerformMicrotaskCheckpoint();
      res.timings.boot_ms = MonoMs() - tboot0;
    }

    RunInContext(iso, ctx, delegate->runner().get(), &st, opts, res, /*update_time_origin=*/snap != nullptr);
  }

  // Clean synchronous teardown on THIS exact thread!
  double td0 = MonoMs();
  delegate->runner()->Close();
  iso->SetData(0, nullptr);
  iso->Dispose();
  g_platform->UnregisterIsolate(iso);
  if (opts.trim_malloc) malloc_trim(0);
  res.timings.dispose_ms = MonoMs() - td0;
  res.timings.total_ms = MonoMs() - t_total0;
  return res;
}

// ---------------------------------------------------------------------------
// Mode C (snapshot-context): Pooled Isolate creating a fresh Context per call
// from V8 Context Snapshot! (Ultra-fast & ultra-low memory; shared isolate heap)
// ---------------------------------------------------------------------------
class ContextPoolIsolate {
 public:
  ContextPoolIsolate(std::shared_ptr<SnapshotBlob> snap, uint32_t memory_limit_mb)
      : snap_(std::move(snap)) {
    iso_ = v8::Isolate::Allocate();
    delegate_ = std::make_unique<DirectPlatformDelegate>();
    g_platform->RegisterIsolate(iso_, delegate_.get());

    size_t limit_bytes = static_cast<size_t>(memory_limit_mb) * 1024ULL * 1024ULL;
    allocator_ = std::make_shared<BoundedAllocator>(limit_bytes);

    v8::Isolate::CreateParams params;
    params.array_buffer_allocator_shared = allocator_;
    params.constraints.set_max_old_generation_size_in_bytes(limit_bytes);
    params.external_references = kExternalReferences;
    params.snapshot_blob = &snap_->blob;
    v8::Isolate::Initialize(iso_, params);
    iso_->SetPromiseRejectCallback(PromiseRejectCb);
    iso_->SetHostImportModuleDynamicallyCallback(DynamicImportCb);
  }

  ~ContextPoolIsolate() {
    std::lock_guard<std::mutex> lk(mu_);
    delegate_->runner()->Close();
    iso_->SetData(0, nullptr);
    iso_->Dispose();
    g_platform->UnregisterIsolate(iso_);
  }

  RunResult Run(const RunOptions& opts) {
    std::lock_guard<std::mutex> lk(mu_);
    RunResult res;
    double t_total0 = MonoMs();

    RunState st(opts.max_output_bytes);
    st.isolate = iso_;
    st.allow_sab = opts.allow_sab;
    allocator_->SetIsolate(iso_, &st.oom);
    delegate_->runner()->SetWakeup([&st]() { st.Wake(); });
    iso_->SetData(0, &st);

    {
      v8::Locker locker(iso_);
      v8::Isolate::Scope iso_scope(iso_);
      v8::HandleScope hs(iso_);

      double tc0 = MonoMs();
      auto ctx = v8::Context::FromSnapshot(iso_, 0).ToLocalChecked();
      res.timings.context_ms = MonoMs() - tc0;

      RunInContext(iso_, ctx, delegate_->runner().get(), &st, opts, res, true);
    }

    double td0 = MonoMs();
    iso_->SetData(0, nullptr);
    delegate_->runner()->SetWakeup(nullptr);
    iso_->CancelTerminateExecution();
    res.timings.dispose_ms = MonoMs() - td0;
    res.timings.total_ms = MonoMs() - t_total0;
    return res;
  }

 private:
  std::mutex mu_;
  std::shared_ptr<SnapshotBlob> snap_;
  std::unique_ptr<DirectPlatformDelegate> delegate_;
  std::shared_ptr<BoundedAllocator> allocator_;
  v8::Isolate* iso_ = nullptr;
};

// ---------------------------------------------------------------------------
// Global registries for JS bindings
// ---------------------------------------------------------------------------
static std::mutex g_reg_mu;
static std::unordered_map<uint64_t, std::shared_ptr<SnapshotBlob>> g_snapshots;
static std::unordered_map<uint64_t, std::shared_ptr<SharedTemplate>> g_templates;
static std::unordered_map<uint64_t, std::shared_ptr<ContextPoolIsolate>> g_pools;
static std::string g_guest_source;
static uint64_t g_next_id = 1;

static v8::Local<v8::Object> ResultToJs(v8::Isolate* iso, v8::Local<v8::Context> ctx, const RunResult& r) {
  auto obj = v8::Object::New(iso);
  auto set = [&](const char* k, v8::Local<v8::Value> v) {
    obj->Set(ctx, v8::String::NewFromUtf8(iso, k).ToLocalChecked(), v).Check();
  };
  set("stdout", v8::String::NewFromUtf8(iso, r.stdout_str.data(), v8::NewStringType::kNormal,
                                        static_cast<int>(r.stdout_str.size()))
                    .ToLocalChecked());
  set("stderr", v8::String::NewFromUtf8(iso, r.stderr_str.data(), v8::NewStringType::kNormal,
                                        static_cast<int>(r.stderr_str.size()))
                    .ToLocalChecked());
  if (r.has_exit_code) set("exitCode", v8::Int32::New(iso, r.exit_code));
  else set("exitCode", v8::Null(iso));
  if (!r.termination.empty())
    set("termination", v8::String::NewFromUtf8(iso, r.termination.c_str()).ToLocalChecked());
  if (r.truncated) set("truncated", v8::Boolean::New(iso, true));

  auto timings = v8::Object::New(iso);
  auto tset = [&](const char* k, double v) {
    timings->Set(ctx, v8::String::NewFromUtf8(iso, k).ToLocalChecked(), v8::Number::New(iso, v)).Check();
  };
  tset("isolate", r.timings.isolate_ms);
  tset("context", r.timings.context_ms);
  tset("compile", r.timings.compile_ms);
  tset("boot", r.timings.boot_ms);
  tset("templateMap", r.timings.tpl_map_ms);
  tset("run", r.timings.run_ms);
  tset("dispose", r.timings.dispose_ms);
  tset("total", r.timings.total_ms);
  set("timings", timings);
  return obj;
}

static RunOptions ParseRunOptions(v8::Isolate* iso, v8::Local<v8::Context> ctx,
                                  const v8::FunctionCallbackInfo<v8::Value>& info) {
  RunOptions opts;
  v8::String::Utf8Value code_utf8(iso, info[0]);
  opts.code.assign(*code_utf8, code_utf8.length());

  if (info.Length() >= 2 && info[1]->IsObject()) {
    auto o = info[1].As<v8::Object>();
    auto get = [&](const char* k) -> v8::Local<v8::Value> {
      v8::Local<v8::Value> v;
      if (o->Get(ctx, v8::String::NewFromUtf8(iso, k).ToLocalChecked()).ToLocal(&v)) return v;
      return v8::Undefined(iso);
    };
    if (auto v = get("memoryLimitMb"); v->IsUint32()) opts.memory_limit_mb = v.As<v8::Uint32>()->Value();
    if (auto v = get("timeoutMs"); v->IsUint32()) opts.timeout_ms = v.As<v8::Uint32>()->Value();
    if (auto v = get("maxOutputBytes"); v->IsUint32()) opts.max_output_bytes = v.As<v8::Uint32>()->Value();
    if (auto v = get("allowSharedArrayBuffer"); v->IsBoolean()) opts.allow_sab = v.As<v8::Boolean>()->Value();
    if (auto v = get("trimMalloc"); v->IsBoolean()) opts.trim_malloc = v.As<v8::Boolean>()->Value();
    if (auto v = get("templateId"); v->IsNumber()) {
      uint64_t tid = static_cast<uint64_t>(v.As<v8::Number>()->Value());
      std::lock_guard<std::mutex> lk(g_reg_mu);
      auto it = g_templates.find(tid);
      if (it != g_templates.end()) opts.tpl = it->second;
    }
  }
  return opts;
}

// Async work runner on libuv worker thread pool -> never blocks Node's main thread!
struct AsyncRunWork {
  uv_work_t req;
  v8::Isolate* host_iso;
  v8::Global<v8::Context> host_ctx;
  v8::Global<v8::Promise::Resolver> resolver;
  RunOptions opts;
  std::shared_ptr<SnapshotBlob> snap;
  std::shared_ptr<ContextPoolIsolate> pool;
  RunResult result;
};

static void AsyncRunExecute(uv_work_t* req) {
  auto* w = static_cast<AsyncRunWork*>(req->data);
  if (w->pool) {
    w->result = w->pool->Run(w->opts);
  } else {
    w->result = RunFreshIsolate(w->opts, &g_guest_source, w->snap);
  }
}

static void AsyncRunComplete(uv_work_t* req, int) {
  std::unique_ptr<AsyncRunWork> w(static_cast<AsyncRunWork*>(req->data));
  auto* iso = w->host_iso;
  v8::HandleScope hs(iso);
  auto ctx = w->host_ctx.Get(iso);
  v8::Context::Scope cs(ctx);
  auto resolver = w->resolver.Get(iso);
  resolver->Resolve(ctx, ResultToJs(iso, ctx, w->result)).Check();
  iso->PerformMicrotaskCheckpoint();
}

static void JsSetGuestSource(const v8::FunctionCallbackInfo<v8::Value>& info) {
  auto* iso = info.GetIsolate();
  v8::String::Utf8Value s(iso, info[0]);
  g_guest_source.assign(*s, s.length());
  std::lock_guard<std::mutex> lk(g_cache_mu);
  g_code_cache.clear();
}

static void JsCreateSnapshot(const v8::FunctionCallbackInfo<v8::Value>& info) {
  auto* iso = info.GetIsolate();
  auto ctx = iso->GetCurrentContext();
  v8::String::Utf8Value s(iso, info[0]);
  std::string src(*s, s.length());
  bool allow_sab = info.Length() >= 2 && info[1]->IsBoolean() ? info[1].As<v8::Boolean>()->Value() : true;
  bool keep_code = info.Length() >= 3 && info[2]->IsBoolean() ? info[2].As<v8::Boolean>()->Value() : true;

  auto snap = BuildGuestSnapshot(src, allow_sab, keep_code);
  if (!snap || !snap->blob.data) {
    iso->ThrowException(v8::Exception::Error(v8::String::NewFromUtf8Literal(iso, "createSnapshot failed")));
    return;
  }
  uint64_t id;
  {
    std::lock_guard<std::mutex> lk(g_reg_mu);
    id = g_next_id++;
    g_snapshots[id] = snap;
  }
  auto ret = v8::Object::New(iso);
  ret->Set(ctx, v8::String::NewFromUtf8Literal(iso, "id"), v8::Number::New(iso, static_cast<double>(id))).Check();
  ret->Set(ctx, v8::String::NewFromUtf8Literal(iso, "bytes"), v8::Number::New(iso, snap->blob.raw_size)).Check();
  ret->Set(ctx, v8::String::NewFromUtf8Literal(iso, "buildMs"), v8::Number::New(iso, snap->build_ms)).Check();
  info.GetReturnValue().Set(ret);
}

static void JsCreateTemplate(const v8::FunctionCallbackInfo<v8::Value>& info) {
  auto* iso = info.GetIsolate();
  if (info.Length() < 1 || !info[0]->IsUint8Array()) {
    iso->ThrowException(v8::Exception::TypeError(v8::String::NewFromUtf8Literal(iso, "expected Uint8Array")));
    return;
  }
  auto view = info[0].As<v8::Uint8Array>();
  auto buf = view->Buffer();
  const uint8_t* ptr = static_cast<const uint8_t*>(buf->Data()) + view->ByteOffset();
  auto tpl = SharedTemplate::Create(ptr, view->ByteLength());
  if (!tpl) {
    iso->ThrowException(v8::Exception::Error(v8::String::NewFromUtf8Literal(iso, "memfd_create failed")));
    return;
  }
  uint64_t id;
  {
    std::lock_guard<std::mutex> lk(g_reg_mu);
    id = g_next_id++;
    g_templates[id] = tpl;
  }
  info.GetReturnValue().Set(v8::Number::New(iso, static_cast<double>(id)));
}

static void JsCreateContextPool(const v8::FunctionCallbackInfo<v8::Value>& info) {
  auto* iso = info.GetIsolate();
  uint64_t snap_id = static_cast<uint64_t>(info[0].As<v8::Number>()->Value());
  uint32_t mem_mb = info.Length() >= 2 && info[1]->IsUint32() ? info[1].As<v8::Uint32>()->Value() : 256;
  std::shared_ptr<SnapshotBlob> snap;
  {
    std::lock_guard<std::mutex> lk(g_reg_mu);
    auto it = g_snapshots.find(snap_id);
    if (it != g_snapshots.end()) snap = it->second;
  }
  if (!snap) {
    iso->ThrowException(v8::Exception::Error(v8::String::NewFromUtf8Literal(iso, "invalid snapshot id")));
    return;
  }
  std::shared_ptr<ContextPoolIsolate> pool;
  std::thread([&]() { pool = std::make_shared<ContextPoolIsolate>(snap, mem_mb); }).join();
  uint64_t id;
  {
    std::lock_guard<std::mutex> lk(g_reg_mu);
    id = g_next_id++;
    g_pools[id] = pool;
  }
  info.GetReturnValue().Set(v8::Number::New(iso, static_cast<double>(id)));
}

static void JsRun(const v8::FunctionCallbackInfo<v8::Value>& info) {
  auto* iso = info.GetIsolate();
  auto ctx = iso->GetCurrentContext();
  RunOptions opts = ParseRunOptions(iso, ctx, info);

  std::shared_ptr<SnapshotBlob> snap;
  std::shared_ptr<ContextPoolIsolate> pool;
  if (info.Length() >= 2 && info[1]->IsObject()) {
    auto o = info[1].As<v8::Object>();
    v8::Local<v8::Value> v;
    if (o->Get(ctx, v8::String::NewFromUtf8Literal(iso, "snapshotId")).ToLocal(&v) && v->IsNumber()) {
      uint64_t sid = static_cast<uint64_t>(v.As<v8::Number>()->Value());
      std::lock_guard<std::mutex> lk(g_reg_mu);
      auto it = g_snapshots.find(sid);
      if (it != g_snapshots.end()) snap = it->second;
    }
    if (o->Get(ctx, v8::String::NewFromUtf8Literal(iso, "poolId")).ToLocal(&v) && v->IsNumber()) {
      uint64_t pid = static_cast<uint64_t>(v.As<v8::Number>()->Value());
      std::lock_guard<std::mutex> lk(g_reg_mu);
      auto it = g_pools.find(pid);
      if (it != g_pools.end()) pool = it->second;
    }
  }

  auto resolver = v8::Promise::Resolver::New(ctx).ToLocalChecked();
  auto* w = new AsyncRunWork();
  w->host_iso = iso;
  w->host_ctx.Reset(iso, ctx);
  w->resolver.Reset(iso, resolver);
  w->opts = std::move(opts);
  w->snap = std::move(snap);
  w->pool = std::move(pool);
  w->req.data = w;

  uv_loop_t* loop = node::GetCurrentEventLoop(iso);
  uv_queue_work(loop, &w->req, AsyncRunExecute, AsyncRunComplete);
  info.GetReturnValue().Set(resolver->GetPromise());
}

static void JsMallocTrim(const v8::FunctionCallbackInfo<v8::Value>& info) {
  int r = malloc_trim(0);
  info.GetReturnValue().Set(v8::Boolean::New(info.GetIsolate(), r != 0));
}

static void JsExportSnapshot(const v8::FunctionCallbackInfo<v8::Value>& info) {
  auto* iso = info.GetIsolate();
  uint64_t sid = static_cast<uint64_t>(info[0].As<v8::Number>()->Value());
  std::shared_ptr<SnapshotBlob> snap;
  {
    std::lock_guard<std::mutex> lk(g_reg_mu);
    auto it = g_snapshots.find(sid);
    if (it != g_snapshots.end()) snap = it->second;
  }
  if (!snap || !snap->blob.data) {
    iso->ThrowException(v8::Exception::Error(v8::String::NewFromUtf8Literal(iso, "invalid snapshot")));
    return;
  }
  size_t len = static_cast<size_t>(snap->blob.raw_size);
  auto ab = v8::ArrayBuffer::New(iso, len);
  std::memcpy(ab->Data(), snap->blob.data, len);
  info.GetReturnValue().Set(v8::Uint8Array::New(ab, 0, len));
}

static void JsImportSnapshot(const v8::FunctionCallbackInfo<v8::Value>& info) {
  auto* iso = info.GetIsolate();
  auto view = info[0].As<v8::Uint8Array>();
  size_t len = view->ByteLength();
  auto snap = std::make_shared<SnapshotBlob>();
  char* copy = new char[len];
  view->CopyContents(copy, len);
  snap->blob.data = copy;
  snap->blob.raw_size = static_cast<int>(len);
  snap->has_context_snapshot = true;
  uint64_t id;
  {
    std::lock_guard<std::mutex> lk(g_reg_mu);
    id = g_next_id++;
    g_snapshots[id] = snap;
  }
  info.GetReturnValue().Set(v8::Number::New(iso, static_cast<double>(id)));
}

static void CleanupHook(void*) {
  std::unordered_map<uint64_t, std::shared_ptr<ContextPoolIsolate>> pools;
  {
    std::lock_guard<std::mutex> lk(g_reg_mu);
    pools.swap(g_pools);
    g_templates.clear();
    g_snapshots.clear();
  }
  if (!pools.empty()) {
    // Dispose foreign isolates on a clean thread where Node's main isolate is not entered.
    std::thread([p = std::move(pools)]() mutable { p.clear(); }).join();
  }
}

static void Init(v8::Local<v8::Object> exports, v8::Local<v8::Value>, v8::Local<v8::Context> ctx, void*) {
  auto* iso = ctx->GetIsolate();
  auto* env = node::GetCurrentEnvironment(ctx);
  g_platform = node::GetMultiIsolatePlatform(env);
  node::AddEnvironmentCleanupHook(iso, CleanupHook, nullptr);
  auto set_fn = [&](const char* name, v8::FunctionCallback cb) {
    exports
        ->Set(ctx, v8::String::NewFromUtf8(iso, name).ToLocalChecked(),
              v8::FunctionTemplate::New(iso, cb)->GetFunction(ctx).ToLocalChecked())
        .Check();
  };
  set_fn("setGuestSource", JsSetGuestSource);
  set_fn("createSnapshot", JsCreateSnapshot);
  set_fn("exportSnapshot", JsExportSnapshot);
  set_fn("importSnapshot", JsImportSnapshot);
  set_fn("createTemplate", JsCreateTemplate);
  set_fn("createContextPool", JsCreateContextPool);
  set_fn("run", JsRun);
  set_fn("mallocTrim", JsMallocTrim);
}

}  // namespace v8direct

NODE_MODULE_INIT(/* exports, module, context */) {
  v8direct::Init(exports, module, context, nullptr);
}
