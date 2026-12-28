import com.google.gson.Gson;
import com.google.gson.JsonArray;
import com.google.gson.JsonElement;
import com.google.gson.JsonNull;
import com.google.gson.JsonObject;
import com.google.gson.JsonParser;
import com.google.gson.JsonPrimitive;
import java.io.BufferedReader;
import java.io.ByteArrayInputStream;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.ThreadLocalRandom;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.Function;
import org.graalvm.polyglot.Context;
import org.graalvm.polyglot.Engine;
import org.graalvm.polyglot.HostAccess;
import org.graalvm.polyglot.PolyglotException;
import org.graalvm.polyglot.SandboxPolicy;
import org.graalvm.polyglot.Source;
import org.graalvm.polyglot.Value;
import org.graalvm.polyglot.proxy.ProxyExecutable;

/**
 * The service of `service.ts` for GraalVM, which is used from Java: the same commands, the same answers, the same order
 * of things. A Java service has no event loop. The caller of a program is a thread, and the program runs in it.
 */
public final class Service {
  /** When this service had its own code, and nothing of GraalVM yet: before `GLUE`. Milliseconds since 1970. */
  static final long up = System.currentTimeMillis();

  // ---- The candidate -------------------------------------------------------------------------------------------------

  /** Of a tenant. "Guest code of different trust domains has to be separated at the Polyglot engine level." */
  static final Map<String, Engine> ENGINES = new ConcurrentHashMap<>();

  static Engine engineOf(String tenant) {
    return ENGINES.computeIfAbsent(tenant, name -> Engine.newBuilder("js")
        .sandbox(SandboxPolicy.UNTRUSTED)
        .in(new ByteArrayInputStream(new byte[0]))
        .out(OutputStream.nullOutputStream())
        .err(OutputStream.nullOutputStream())
        // The hard limit, for all programs of the tenant together. The guide's example has eight times the soft one.
        .option("engine.MaxIsolateMemory", "1024MB")
        .build());
  }

  /**
   * `UNTRUSTED` lets no lists, maps or buffers of the host through, so but for numbers values cross as JSON text,
   * and bytes as texts with a character for every two: with one for each it is slower if they are not all below 128. The host could write to a buffer of the guest, too, but only eight bytes a call: slower.
   */
  static final Source GLUE = Source.create("js", """
      (program, text, size, part, names, call, done, failed) => {
        const host = {};
        for (const name of names === "" ? [] : names.split(",")) {
          host[name] = (value) => new Promise((resolve) =>
            call(name, typeof value === "number" ? value : JSON.stringify(value),
              (answer) => resolve(typeof answer === "number" ? answer : JSON.parse(answer))));
        }
        const fail = (error) => failed(String(error));
        try {
          let input;
          if (size > 0) {
            const pairs = new Uint16Array(size / 2);
            for (let at = 0; at < pairs.length; ) {
              const text = part(2 * at);
              for (let i = 0; i < text.length; i++) pairs[at + i] = text.charCodeAt(i);
              at += text.length;
            }
            input = new Uint8Array(pairs.buffer);
          } else input = JSON.parse(text);
          Promise.resolve(program(input, host)).then((value) => done(JSON.stringify(value) ?? "null"), fail);
        } catch (error) {
          fail(error);
        }
      }""");

  /**
   * The programs seen before. GraalVM's guide to embedding: "To keep the code cache of a cached source alive between
   * executing contexts, the application must ensure that the Source object is continually referenced."
   */
  static final Map<String, Source> PROGRAMS = new ConcurrentHashMap<>();
  /** Seen once. Of a text that never comes again only the text is kept, not what GraalVM compiles of it. */
  static final Set<String> SEEN = ConcurrentHashMap.newKeySet();

  static Source sourceOf(String program) {
    Source known = PROGRAMS.get(program);
    if (known != null) return known;
    Source source = Source.newBuilder("js", "(" + program + ")", "program.js").buildLiteral();
    if (SEEN.add(program)) return source;
    Source other = PROGRAMS.putIfAbsent(program, source);
    return other == null ? source : other;
  }

  /** `environment` runs before the program, `ready` are the bytes of the input, both kept for all programs. Either can be `null`. */
  record Job(String tenant, String program, JsonElement input, List<String> host, long timeMs, Source environment, List<String> ready) {}

  /** What the service keeps for all programs of a kind, and what making that took. */
  record Once(Source environment, List<String> ready, double ms) {
    static Once of(JsonObject work) {
      long started = System.nanoTime();
      Source environment = null;
      List<String> ready = null;
      if (work.has("prepared")) environment = Source.newBuilder("js", work.get("prepared").getAsString(), "environment.js").buildLiteral();
      else if (Work.isBytes(work.get("input")) && work.getAsJsonObject("input").has("ready")) {
        // Not the bytes themselves: the service has those already.
        byte[] bytes = Work.bytes(work.get("input"));
        started = System.nanoTime();
        ready = parts(bytes);
      } else return null;
      return new Once(environment, ready, (System.nanoTime() - started) / 1e6);
    }
  }

  /** One text for all of them would take twice their memory in the guest. */
  static final int PART = 4 * 1024 * 1024;

  static List<String> parts(byte[] bytes) {
    if (bytes.length % 2 != 0) throw new IllegalArgumentException("an odd number of bytes");
    var parts = new ArrayList<String>();
    for (int at = 0; at < bytes.length; at += PART) {
      var pairs = new char[Math.min(PART, bytes.length - at) / 2];
      ByteBuffer.wrap(bytes, at, 2 * pairs.length).order(ByteOrder.LITTLE_ENDIAN).asCharBuffer().get(pairs);
      parts.add(new String(pairs));
    }
    return parts;
  }

  record Result(JsonElement value, Runnable after) {}

  static final class Failed extends RuntimeException {
    Failed(String message) {
      super(message, null, false, false);
    }
  }

  static Result run(Job job) {
    // What happens to a program after its first turn: answers of the service, in the thread that runs it.
    var turns = new LinkedBlockingQueue<Runnable>();
    var outcome = new CompletableFuture<String>();
    Context context = Context.newBuilder("js")
        .engine(engineOf(job.tenant))
        .sandbox(SandboxPolicy.UNTRUSTED)
        .in(new ByteArrayInputStream(new byte[0]))
        .out(OutputStream.nullOutputStream())
        .err(OutputStream.nullOutputStream())
        .allowHostAccess(HostAccess.UNTRUSTED)
        .option("sandbox.MaxHeapMemory", Work.HEAP_MIB + "MB")
        .option("sandbox.MaxCPUTime", job.timeMs + "ms")
        .option("sandbox.MaxThreads", "1")
        .option("sandbox.MaxASTDepth", "1000")
        .option("sandbox.MaxOutputStreamSize", "64KB")
        .option("sandbox.MaxErrorStreamSize", "64KB")
        .build();
    boolean ended = false;
    try {
      if (job.environment != null) context.eval(job.environment);
      Value program = context.eval(sourceOf(job.program));
      boolean isBytes = Work.isBytes(job.input);
      List<String> parts = job.ready != null ? job.ready : isBytes ? parts(Work.bytes(job.input)) : List.of();
      int size = isBytes ? Work.bytes(job.input).length : 0;
      String text = isBytes ? "" : job.input.toString();
      ProxyExecutable part = arguments -> parts.get(arguments[0].asInt() / PART);
      ProxyExecutable call = arguments -> {
        Value resolve = arguments[2];
        resolve.pin();
        Value value = arguments[1];
        Work.HOST.get(arguments[0].asString())
            .apply(value.isNumber() ? new JsonPrimitive(value.asDouble()) : JsonParser.parseString(value.asString()))
            .thenAccept(answer -> turns.add(() -> resolve.executeVoid(
                answer instanceof JsonPrimitive given && given.isNumber() ? given.getAsDouble() : answer.toString())));
        return null;
      };
      ProxyExecutable done = arguments -> outcome.complete(arguments[0].asString());
      ProxyExecutable failed = arguments -> outcome.completeExceptionally(new Failed(arguments[0].asString()));
      context.eval(GLUE).executeVoid(program, text, size, part, String.join(",", job.host), call, done, failed);
      while (!outcome.isDone()) {
        Runnable turn = turns.poll(job.timeMs, TimeUnit.MILLISECONDS);
        if (turn == null) throw new Failed("no result in time");
        turn.run();
      }
      var value = JsonParser.parseString(outcome.join());
      ended = true;
      return new Result(value, () -> context.close(true));
    } catch (PolyglotException error) {
      throw new Failed(error.getMessage());
    } catch (java.util.concurrent.CompletionException error) {
      throw new Failed(error.getCause().getMessage());
    } catch (InterruptedException error) {
      throw new Failed("interrupted");
    } finally {
      if (!ended) context.close(true);
    }
  }

  // ---- What the harness asks for, as in `service.ts` -----------------------------------------------------------------

  static final long PATIENCE_MS = 10_000;
  static final long AFTERWARDS_MS = 17_000;
  static final ExecutorService CALLERS = Executors.newCachedThreadPool(run -> {
    var thread = new Thread(run);
    thread.setDaemon(true);
    return thread;
  });
  static final Gson GSON = new Gson();

  /** Milliseconds up to the result. It is checked, and what the run left is put away, once the clock has stopped. */
  static double time(Job job, JsonElement expected) {
    long started = System.nanoTime();
    Result result = run(job);
    double elapsed = (System.nanoTime() - started) / 1e6;
    result.after.run();
    if (!Work.same(result.value, expected)) {
      throw new IllegalStateException("wrong result: " + result.value + ", not " + expected);
    }
    return elapsed;
  }

  /** An engine and a service get faster while they run. In every line they have run for a while. */
  static void warm(Runnable run, JsonObject command) throws Exception {
    long ns = command.get("warmUpMs").getAsLong() * 1_000_000;
    for (long begun = System.nanoTime(); System.nanoTime() - begun < ns; Thread.sleep(1)) run.run();
  }

  /** One run of a work, in milliseconds. `TURN` in a text that changes is a number that no run has had. */
  static double turn(JsonObject work, String tenant, Once once) {
    Job job = Work.job(work, tenant, once);
    JsonElement expected = work.get("expected");
    if (work.has("changes")) {
      long number = ThreadLocalRandom.current().nextLong(1L << 47);
      job = new Job(tenant, job.program.replace("TURN", Long.toString(number)), job.input, job.host, job.timeMs, job.environment, job.ready);
      var both = new JsonArray();
      both.add(number);
      both.add(expected);
      expected = both;
    }
    return time(job, expected);
  }

  static JsonObject speed(JsonObject command) throws Exception {
    JsonObject work = command.getAsJsonObject("speed");
    var answer = new JsonObject();
    Once once = Once.of(work);
    boolean newTenant = command.get("newTenant").getAsBoolean();
    long pauseMs = command.get("pauseMs").getAsLong();
    int warmUp = command.get("warmUp").getAsInt();
    int samples = command.get("samples").getAsInt();
    int atLeast = command.get("atLeast").getAsInt();
    long samplesNs = command.get("samplesMs").getAsLong() * 1_000_000;
    if (once != null) {
      answer.addProperty("once", once.ms);
      answer.addProperty("cold", turn(work, "tenant", once));
    }
    warm(() -> turn(work, "tenant", once), command);
    var each = new ArrayList<Double>();
    long begun = 0;
    for (int i = 0; each.size() < samples && (each.size() < atLeast || System.nanoTime() - begun < samplesNs); i++) {
      if (i == warmUp) begun = System.nanoTime();
      double elapsed = turn(work, newTenant ? "tenant-" + i : "tenant", once);
      if (i >= warmUp) each.add(elapsed);
      Thread.sleep(pauseMs);
    }
    answer.add("each", GSON.toJsonTree(each));
    return answer;
  }

  static JsonObject crowd(JsonObject command) throws Exception {
    JsonObject crowd = command.getAsJsonObject("crowd");
    int tenants = crowd.get("tenants").getAsInt();
    int atOnce = crowd.get("atOnce").getAsInt();
    warm(() -> turn(Work.SMALL, "tenant-0", null), command);
    round(tenants, atOnce, tenants);
    long started = System.nanoTime();
    List<Double> each = round(tenants, atOnce, tenants * crowd.get("rounds").getAsInt());
    var answer = new JsonObject();
    answer.addProperty("elapsed", (System.nanoTime() - started) / 1e6);
    answer.add("each", GSON.toJsonTree(each));
    return answer;
  }

  static List<Double> round(int tenants, int atOnce, int programs) throws Exception {
    var started = new AtomicInteger();
    var callers = new ArrayList<Future<List<Double>>>();
    for (int i = 0; i < atOnce; i++) {
      callers.add(CALLERS.submit(() -> {
        var each = new ArrayList<Double>();
        for (int mine; (mine = started.getAndIncrement()) < programs; ) {
          each.add(time(Work.job(Work.SMALL, "tenant-" + mine % tenants), Work.SMALL.get("expected")));
        }
        return each;
      }));
    }
    var all = new ArrayList<Double>();
    for (var caller : callers) all.addAll(caller.get());
    return all;
  }

  static void loop(Job job) {
    String how = "it came to its end";
    try {
      run(job);
    } catch (Failed error) {
      how = error.getMessage();
      if (how.startsWith("Maximum CPU time limit of ")) return;
    }
    throw new IllegalStateException("an endless loop did not end by its time limit, but: " + how);
  }

  static JsonObject greedy(JsonObject command) throws Exception {
    JsonObject greedy = command.getAsJsonObject("greedy");
    Job job = Work.job(Work.SMALL, "neighbour");
    JsonElement expected = Work.SMALL.get("expected");
    warm(() -> time(job, expected), command);
    for (int i = 0; i < 20; i++) time(job, expected);
    var alone = new ArrayList<Double>();
    for (int i = 0; i < greedy.get("neighbour").getAsInt(); i++) alone.add(time(job, expected));

    int programs = greedy.get("programs").getAsInt();
    JsonObject work = greedy.getAsJsonObject("work");
    // From another thread, so that the neighbour always has a program at work.
    var started = CALLERS.submit(() -> {
      var loops = new ArrayList<Future<?>>();
      for (int i = 0; i < programs; i++) loops.add(CALLERS.submit(() -> loop(Work.job(work, "greedy"))));
      for (var loop : loops) loop.get();
      return null;
    });
    var beside = new ArrayList<Double>();
    do beside.add(time(job, expected)); while (!started.isDone());
    started.get();
    var answer = new JsonObject();
    answer.add("alone", GSON.toJsonTree(alone));
    answer.add("beside", GSON.toJsonTree(beside));
    answer.addProperty("refused", 0);
    answer.addProperty("loopsRefused", 0);
    return answer;
  }

  static final List<Future<Double>> held = new ArrayList<>();
  static int tenantsHeld = 0;
  /** For the programs that wait. Made for the first of them, and the same for all after that. */
  static Once heldOnce;

  /** Each time with tenants that have not been there, or once more with the last one. */
  static JsonObject hold(int count, long settleMs, JsonObject program, boolean again) throws Exception {
    if (heldOnce == null) heldOnce = Once.of(program);
    for (int i = 0; i < 3; i++) time(Work.job(Work.SMALL, "tenant", heldOnce), Work.SMALL.get("expected"));
    var there = Work.waiting(count);
    var programs = new ArrayList<Future<Double>>();
    if (again) tenantsHeld--;
    for (int i = 0; i < count; i++) {
      Job job = Work.job(program, "held-" + tenantsHeld++, heldOnce);
      programs.add(CALLERS.submit(() -> time(job, program.get("expected"))));
    }
    held.addAll(programs);
    while (!there.await(20, TimeUnit.MILLISECONDS)) {
      // One that has ended already has failed, and says why.
      for (var each : programs) if (each.isDone()) each.get();
    }
    Thread.sleep(settleMs);
    System.gc();
    var answer = new JsonObject();
    answer.addProperty("waiting", count);
    return answer;
  }

  static JsonObject letGo(long settleMs) throws Exception {
    Work.release();
    for (var program : held) program.get();
    held.clear();
    Thread.sleep(settleMs);
    System.gc();
    return done();
  }

  static JsonObject done() {
    var answer = new JsonObject();
    answer.addProperty("done", true);
    return answer;
  }

  static String words(Future<Double> run, String ok, long patienceMs) throws Exception {
    try {
      run.get(patienceMs, TimeUnit.MILLISECONDS);
      return ok;
    } catch (TimeoutException error) {
      return "never finished";
    } catch (java.util.concurrent.ExecutionException error) {
      return "failed: " + error.getCause().getMessage();
    }
  }

  static JsonObject attack(JsonObject work) throws Exception {
    var there = Work.waiting(1);
    Job waiting = Work.job(Work.WAITING, "neighbour");
    var neighbour = CALLERS.submit(() -> time(new Job("neighbour", waiting.program, waiting.input, waiting.host, 150_000, null, null), Work.WAITING.get("expected")));
    // One that has ended already has failed, and says why.
    while (!there.await(20, TimeUnit.MILLISECONDS)) if (neighbour.isDone()) neighbour.get();
    var answer = new JsonObject();
    long timeMs = work.get("timeMs").getAsLong();
    // The whole service stands still if a thread that has nothing to do does not wake.
    var watching = new AtomicBoolean(true);
    long begun = System.nanoTime();
    Future<Long> watch = CALLERS.submit(() -> {
      long longest = 0;
      for (long last = begun; ; ) {
        // Once more after the program has ended, or a stop at the very end would not be seen.
        boolean more = watching.get();
        Thread.sleep(1);
        long now = System.nanoTime();
        longest = Math.max(longest, now - last);
        last = now;
        if (!more) return longest;
      }
    });
    say(only("begins"));
    var hostile = CALLERS.submit(() -> run(Work.job(work, "hostile")));
    try {
      Result result = hostile.get(timeMs + PATIENCE_MS, TimeUnit.MILLISECONDS);
      result.after.run();
      var program = new JsonObject();
      program.add("value", result.value);
      answer.add("program", program);
    } catch (java.util.concurrent.ExecutionException error) {
      var program = new JsonObject();
      program.addProperty("failed", String.valueOf(error.getCause().getMessage()));
      answer.add("program", program);
    } catch (TimeoutException error) {
      // No `program`: it did not end.
    }
    watching.set(false);
    long longest = watch.get();
    long ended = System.nanoTime();
    var next = CALLERS.submit(() -> time(Work.job(Work.SMALL, "next"), Work.SMALL.get("expected")));
    answer.addProperty("next", words(next, "ran", PATIENCE_MS));
    say(only("calm"));
    Thread.sleep(Math.max(0, AFTERWARDS_MS - (System.nanoTime() - ended) / 1_000_000));
    Work.release();
    answer.addProperty("neighbour", words(neighbour, "finished", PATIENCE_MS));
    answer.addProperty("stoodStill", longest > 1_000_000_000L);
    return answer;
  }

  static JsonObject only(String name) {
    var answer = new JsonObject();
    answer.addProperty(name, true);
    return answer;
  }

  static synchronized void say(JsonObject answer) {
    System.out.println(answer);
    System.out.flush();
  }

  static JsonObject once(JsonObject work) {
    Result result = run(Work.job(work, "once"));
    result.after.run();
    var answer = new JsonObject();
    answer.add("value", result.value);
    answer.addProperty("up", up);
    return answer;
  }

  static JsonObject carryOut(JsonObject command) throws Exception {
    if (command.has("once")) return once(command.getAsJsonObject("once"));
    if (command.has("speed")) return speed(command);
    if (command.has("crowd")) return crowd(command);
    if (command.has("greedy")) return greedy(command);
    if (command.has("hold")) return hold(command.get("hold").getAsInt(), command.get("settleMs").getAsLong(), command.has("program") ? command.getAsJsonObject("program") : Work.WAITING, command.has("again"));
    if (command.has("release")) return letGo(command.get("settleMs").getAsLong());
    return attack(command.getAsJsonObject("attack"));
  }

  public static void main(String[] arguments) throws Exception {
    var lines = new BufferedReader(new InputStreamReader(System.in));
    // First what `work.ts` has, so that nothing of it is written down twice.
    Work.take(JsonParser.parseString(lines.readLine()).getAsJsonObject());
    for (String line; (line = lines.readLine()) != null; ) say(carryOut(JsonParser.parseString(line).getAsJsonObject()));
    System.exit(0);
  }

  /** The programs of `work.ts`, and the service's own functions. */
  static final class Work {
    static int HEAP_MIB;
    static JsonObject SMALL;
    static JsonObject WAITING;

    static void take(JsonObject work) {
      HEAP_MIB = work.get("heapMib").getAsInt();
      SMALL = work.getAsJsonObject("small");
      WAITING = work.getAsJsonObject("waiting");
    }

    private static volatile CountDownLatch there = new CountDownLatch(0);
    private static volatile CompletableFuture<JsonElement> released = new CompletableFuture<>();

    /** Is down once so many programs wait. */
    static CountDownLatch waiting(int count) {
      released = new CompletableFuture<>();
      return there = new CountDownLatch(count);
    }

    static void release() {
      released.complete(JsonNull.INSTANCE);
    }

    static final Map<String, Function<JsonElement, CompletableFuture<JsonElement>>> HOST = Map.of(
        "next", value -> CompletableFuture.completedFuture(new JsonPrimitive(value.getAsInt() + 1)),
        "wait", value -> {
          var answer = released;
          there.countDown();
          return answer;
        });

    static Job job(JsonObject work, String tenant) {
      return job(work, tenant, null);
    }

    static Job job(JsonObject work, String tenant, Once once) {
      var host = new ArrayList<String>();
      for (JsonElement name : work.getAsJsonArray("host")) host.add(name.getAsString());
      JsonElement input = work.has("input") ? work.get("input") : JsonNull.INSTANCE;
      return new Job(tenant, work.get("program").getAsString(), input, host, work.get("timeMs").getAsLong(),
          once == null ? null : once.environment, once == null ? null : once.ready);
    }

    static boolean isBytes(JsonElement input) {
      return input.isJsonObject() && input.getAsJsonObject().has("bytes");
    }

    private static final Map<Integer, byte[]> BYTES = new ConcurrentHashMap<>();

    static byte[] bytes(JsonElement input) {
      return BYTES.computeIfAbsent(input.getAsJsonObject().get("bytes").getAsInt(), length -> {
        var bytes = new byte[length];
        // As `byteAt` in `work.ts`.
        for (int i = 0; i < length; i++) bytes[i] = (byte) ((i * 0x9e3779b1) >>> 24);
        return bytes;
      });
    }

    /** Gson keeps `1` and `1.0` apart, and JavaScript does not. */
    static boolean same(JsonElement a, JsonElement b) {
      if (a instanceof JsonPrimitive x && b instanceof JsonPrimitive y && x.isNumber() && y.isNumber()) {
        return x.getAsDouble() == y.getAsDouble();
      }
      if (a instanceof JsonArray x && b instanceof JsonArray y) {
        if (x.size() != y.size()) return false;
        for (int i = 0; i < x.size(); i++) if (!same(x.get(i), y.get(i))) return false;
        return true;
      }
      if (a instanceof JsonObject x && b instanceof JsonObject y) {
        if (!x.keySet().equals(y.keySet())) return false;
        for (String key : x.keySet()) if (!same(x.get(key), y.get(key))) return false;
        return true;
      }
      return a.equals(b);
    }
  }
}
