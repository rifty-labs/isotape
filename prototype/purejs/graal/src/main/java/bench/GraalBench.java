package bench;

import org.graalvm.polyglot.*;
import org.graalvm.polyglot.proxy.ProxyExecutable;

import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Locale;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;

public class GraalBench {

    static final String JS_ONE_PLUS_ONE = "1 + 1";

    static final String JS_SIEVE =
        "(() => {\n" +
        "  const n = 200000;\n" +
        "  const s = new Uint8Array(n + 1);\n" +
        "  let count = 0;\n" +
        "  for (let i = 2; i <= n; i++) {\n" +
        "    if (!s[i]) {\n" +
        "      count++;\n" +
        "      for (let j = i * i; j <= n; j += i) s[j] = 1;\n" +
        "    }\n" +
        "  }\n" +
        "  return count;\n" +
        "})()";

    static final String JS_JSON =
        "(() => {\n" +
        "  const arr = [];\n" +
        "  for (let i = 0; i < 2000; i++) {\n" +
        "    arr.push({ id: i, name: 'item_' + i, tags: ['a', 'b', 'c'], active: (i & 1) === 0, score: i * 1.25 });\n" +
        "  }\n" +
        "  const text = JSON.stringify(arr);\n" +
        "  const parsed = JSON.parse(text);\n" +
        "  let sum = 0;\n" +
        "  for (let i = 0; i < parsed.length; i++) {\n" +
        "    if (parsed[i].active) sum += parsed[i].score;\n" +
        "  }\n" +
        "  return JSON.stringify({ len: parsed.length, sum }).length;\n" +
        "})()";

    static final String JS_HEAVY_GRAPH =
        "(() => {\n" +
        "  const nodes = [];\n" +
        "  for (let i = 0; i < 200000; i++) {\n" +
        "    const o = { id: i, left: i > 0 ? nodes[i - 1] : null, meta: { a: i, b: i + 1 } };\n" +
        "    nodes.push(o);\n" +
        "  }\n" +
        "  return nodes.length;\n" +
        "})()";

    static final String JS_DENSITY_ALLOC =
        "const a = new Array(10000);\n" +
        "for (let i = 0; i < 10000; i++) a[i] = { i, s: 'v' + i };\n" +
        "a.length;";

    static final String JS_INF_LOOP = "while (true) {}";
    static final String JS_MEM_BOMB = "const a = []; while (true) a.push('x'.repeat(1024));";

    static final HostAccess SAFE_HOST_ACCESS = HostAccess.newBuilder(HostAccess.EXPLICIT)
        .allowBufferAccess(true)
        .allowArrayAccess(true)
        .build();

    static Context newContext(Engine engine) {
        return Context.newBuilder("js")
            .engine(engine)
            .allowHostAccess(SAFE_HOST_ACCESS)
            .build();
    }

    static void bindHostFns(Context ctx) {
        Value b = ctx.getBindings("js");
        b.putMember("__now", (ProxyExecutable) args -> System.nanoTime() / 1_000_000.0);
        b.putMember("__echo", (ProxyExecutable) args -> {
            if (args.length == 0 || args[0] == null) return 0L;
            Value v = args[0];
            if (v.hasBufferElements()) return v.getBufferSize();
            if (v.hasArrayElements()) return v.getArraySize();
            return 0L;
        });
    }

    static long[] readProcMemKib() {
        long hwm = -1;
        long rss = -1;
        try {
            for (String line : Files.readAllLines(Path.of("/proc/self/status"))) {
                if (line.startsWith("VmHWM:")) {
                    hwm = parseKib(line);
                } else if (line.startsWith("VmRSS:")) {
                    rss = parseKib(line);
                }
            }
        } catch (IOException ignored) {
        }
        return new long[]{hwm, rss};
    }

    static long parseKib(String line) {
        String[] parts = line.trim().split("\\s+");
        if (parts.length >= 2) {
            return Long.parseLong(parts[1]);
        }
        return -1;
    }

    static String fmt(double v) {
        return String.format(Locale.US, "%.4f", v);
    }

    static String jsonArr(double[] arr) {
        StringBuilder sb = new StringBuilder("[");
        for (int i = 0; i < arr.length; i++) {
            if (i > 0) sb.append(",");
            sb.append(fmt(arr[i]));
        }
        sb.append("]");
        return sb.toString();
    }

    static String esc(String s) {
        if (s == null) return "null";
        return "\"" + s.replace("\\", "\\\\").replace("\"", "\\\"").replace("\n", "\\n").replace("\r", "\\r") + "\"";
    }

    static double percentile(double[] samples, double p) {
        double[] copy = Arrays.copyOf(samples, samples.length);
        Arrays.sort(copy);
        if (copy.length == 0) return 0.0;
        if (copy.length == 1) return copy[0];
        double idx = p * (copy.length - 1);
        int lo = (int) Math.floor(idx);
        int hi = (int) Math.ceil(idx);
        double frac = idx - lo;
        return copy[lo] * (1.0 - frac) + copy[hi] * frac;
    }

    static double minVal(double[] samples) {
        double m = Double.POSITIVE_INFINITY;
        for (double v : samples) if (v < m) m = v;
        return m;
    }

    static double maxVal(double[] samples) {
        double m = Double.NEGATIVE_INFINITY;
        for (double v : samples) if (v > m) m = v;
        return m;
    }

    static String statsJson(double[] samples) {
        return String.format(Locale.US,
            "{\"n\":%d,\"min_ms\":%s,\"med_ms\":%s,\"p95_ms\":%s,\"max_ms\":%s,\"samples_ms\":%s}",
            samples.length,
            fmt(minVal(samples)),
            fmt(percentile(samples, 0.50)),
            fmt(percentile(samples, 0.95)),
            fmt(maxVal(samples)),
            jsonArr(samples)
        );
    }

    static void cmdInfo() {
        try (Engine e = Engine.create("js")) {
            long[] mem = readProcMemKib();
            System.out.println("{"
                + "\"vm_name\":" + esc(System.getProperty("java.vm.name")) + ","
                + "\"java_version\":" + esc(System.getProperty("java.version")) + ","
                + "\"org_graalvm_nativeimage_imagecode\":" + esc(System.getProperty("org.graalvm.nativeimage.imagecode", "jvm")) + ","
                + "\"engine_impl\":" + esc(e.getImplementationName()) + ","
                + "\"engine_version\":" + esc(e.getVersion()) + ","
                + "\"vm_hwm_kib\":" + mem[0] + ","
                + "\"vm_rss_kib\":" + mem[1]
                + "}");
        }
    }

    static void cmdColdRun() {
        long t0 = System.nanoTime();
        int res;
        try (Engine e = Engine.create("js");
             Context c = newContext(e)) {
            bindHostFns(c);
            res = c.eval("js", JS_ONE_PLUS_ONE).asInt();
        }
        double innerMs = (System.nanoTime() - t0) / 1e6;
        if (res != 2) throw new AssertionError("Expected 2, got " + res);
        long[] mem = readProcMemKib();
        System.out.println("{"
            + "\"result\":" + res + ","
            + "\"inner_ms\":" + fmt(innerMs) + ","
            + "\"vm_hwm_kib\":" + mem[0] + ","
            + "\"vm_rss_kib\":" + mem[1]
            + "}");
    }

    static void cmdWarmCreate() {
        int n = 50;
        // 2a. Fresh Context on shared Engine
        double[] sharedTotal = new double[n];
        double[] sharedCreate = new double[n];
        double[] sharedEval = new double[n];
        try (Engine engine = Engine.create("js")) {
            Source src = Source.newBuilder("js", JS_ONE_PLUS_ONE, "one_plus_one.js").cached(true).buildLiteral();
            for (int i = 0; i < 20; i++) {
                try (Context c = newContext(engine)) {
                    bindHostFns(c);
                    if (c.eval(src).asInt() != 2) throw new AssertionError();
                }
            }
            for (int i = 0; i < n; i++) {
                long t0 = System.nanoTime();
                long t1;
                long t2;
                try (Context c = newContext(engine)) {
                    bindHostFns(c);
                    t1 = System.nanoTime();
                    int v = c.eval(src).asInt();
                    t2 = System.nanoTime();
                    if (v != 2) throw new AssertionError("Expected 2, got " + v);
                }
                long t3 = System.nanoTime();
                sharedCreate[i] = (t1 - t0) / 1e6;
                sharedEval[i] = (t2 - t1) / 1e6;
                sharedTotal[i] = (t3 - t0) / 1e6;
            }
        }

        // 2b. Fresh Engine + Context
        double[] freshTotal = new double[n];
        double[] freshCreate = new double[n];
        double[] freshEval = new double[n];
        for (int i = 0; i < 5; i++) {
            try (Engine e = Engine.create("js"); Context c = newContext(e)) {
                bindHostFns(c);
                if (c.eval("js", JS_ONE_PLUS_ONE).asInt() != 2) throw new AssertionError();
            }
        }
        for (int i = 0; i < n; i++) {
            long t0 = System.nanoTime();
            long t1;
            long t2;
            try (Engine e = Engine.create("js"); Context c = newContext(e)) {
                bindHostFns(c);
                t1 = System.nanoTime();
                int v = c.eval("js", JS_ONE_PLUS_ONE).asInt();
                t2 = System.nanoTime();
                if (v != 2) throw new AssertionError("Expected 2, got " + v);
            }
            long t3 = System.nanoTime();
            freshCreate[i] = (t1 - t0) / 1e6;
            freshEval[i] = (t2 - t1) / 1e6;
            freshTotal[i] = (t3 - t0) / 1e6;
        }

        long[] mem = readProcMemKib();
        System.out.println("{"
            + "\"shared_engine_fresh_context\":{"
            + "\"total\":" + statsJson(sharedTotal) + ","
            + "\"create\":" + statsJson(sharedCreate) + ","
            + "\"eval\":" + statsJson(sharedEval)
            + "},"
            + "\"fresh_engine_and_context\":{"
            + "\"total\":" + statsJson(freshTotal) + ","
            + "\"create\":" + statsJson(freshCreate) + ","
            + "\"eval\":" + statsJson(freshEval)
            + "},"
            + "\"vm_hwm_kib\":" + mem[0] + ","
            + "\"vm_rss_kib\":" + mem[1]
            + "}");
    }

    static void runComputeBench(String name, String jsCode, int expected) {
        int n = 20;
        int warmup = 15;

        // Cold-per-call: Fresh Engine + Context
        double[] coldInner = new double[n];
        double[] coldTotal = new double[n];
        for (int i = 0; i < n; i++) {
            long t0 = System.nanoTime();
            long t1;
            long t2;
            try (Engine e = Engine.create("js"); Context c = newContext(e)) {
                bindHostFns(c);
                t1 = System.nanoTime();
                int res = c.eval("js", jsCode).asInt();
                t2 = System.nanoTime();
                if (res != expected) throw new AssertionError(name + " expected " + expected + ", got " + res);
            }
            long t3 = System.nanoTime();
            coldInner[i] = (t2 - t1) / 1e6;
            coldTotal[i] = (t3 - t0) / 1e6;
        }

        // Warm-engine: Fresh Context on shared Engine (after 15 warmup calls)
        double[] warmInner = new double[n];
        double[] warmTotal = new double[n];
        try (Engine engine = Engine.create("js")) {
            Source src = Source.newBuilder("js", jsCode, name + ".js").cached(true).buildLiteral();
            for (int i = 0; i < warmup; i++) {
                try (Context c = newContext(engine)) {
                    bindHostFns(c);
                    int res = c.eval(src).asInt();
                    if (res != expected) throw new AssertionError(name + " warmup expected " + expected + ", got " + res);
                }
            }
            for (int i = 0; i < n; i++) {
                long t0 = System.nanoTime();
                long t1;
                long t2;
                try (Context c = newContext(engine)) {
                    bindHostFns(c);
                    t1 = System.nanoTime();
                    int res = c.eval(src).asInt();
                    t2 = System.nanoTime();
                    if (res != expected) throw new AssertionError(name + " warm expected " + expected + ", got " + res);
                }
                long t3 = System.nanoTime();
                warmInner[i] = (t2 - t1) / 1e6;
                warmTotal[i] = (t3 - t0) / 1e6;
            }
        }

        long[] mem = readProcMemKib();
        System.out.println("{"
            + "\"workload\":" + esc(name) + ","
            + "\"expected\":" + expected + ","
            + "\"warmup_calls\":" + warmup + ","
            + "\"cold_fresh_engine_context\":{"
            + "\"inner_eval\":" + statsJson(coldInner) + ","
            + "\"total_call\":" + statsJson(coldTotal)
            + "},"
            + "\"warm_shared_engine_fresh_context\":{"
            + "\"inner_eval\":" + statsJson(warmInner) + ","
            + "\"total_call\":" + statsJson(warmTotal)
            + "},"
            + "\"vm_hwm_kib\":" + mem[0] + ","
            + "\"vm_rss_kib\":" + mem[1]
            + "}");
    }

    static void cmdHeavyGraph() {
        long t0 = System.nanoTime();
        long t1;
        long t2;
        int res;
        long[] memDuring;
        try (Engine e = Engine.create("js"); Context c = newContext(e)) {
            bindHostFns(c);
            t1 = System.nanoTime();
            res = c.eval("js", JS_HEAVY_GRAPH).asInt();
            t2 = System.nanoTime();
            if (res != 200000) throw new AssertionError("Expected 200000, got " + res);
            memDuring = readProcMemKib();
        }
        long t3 = System.nanoTime();
        long[] memAfter = readProcMemKib();
        System.out.println("{"
            + "\"result\":" + res + ","
            + "\"eval_ms\":" + fmt((t2 - t1) / 1e6) + ","
            + "\"total_in_proc_ms\":" + fmt((t3 - t0) / 1e6) + ","
            + "\"vm_hwm_kib\":" + Math.max(memDuring[0], memAfter[0]) + ","
            + "\"vm_rss_before_close_kib\":" + memDuring[1] + ","
            + "\"vm_rss_after_close_kib\":" + memAfter[1]
            + "}");
    }

    static void cmdBoundary() {
        final int BUF_SIZE = 1024 * 1024; // 1 MiB
        final int EXPECTED_SUM = 1572864; // sum of (i & 0xFF) for i=0..1048575 step 64

        try (Engine engine = Engine.create("js"); Context ctx = newContext(engine)) {
            bindHostFns(ctx);

            // 6a. Scalar __now() x 10,000
            Value fnNow = ctx.eval("js",
                "(function() {\n" +
                "  let sum = 0;\n" +
                "  for (let i = 0; i < 10000; i++) sum += __now();\n" +
                "  return sum;\n" +
                "})");
            for (int i = 0; i < 10; i++) {
                double s = fnNow.execute().asDouble();
                if (!(s > 0.0)) throw new AssertionError("Unexpected __now sum: " + s);
            }
            double[] scalarMs = new double[10];
            double[] scalarNsPerCall = new double[10];
            for (int i = 0; i < 10; i++) {
                long t0 = System.nanoTime();
                double s = fnNow.execute().asDouble();
                long t1 = System.nanoTime();
                if (!(s > 0.0)) throw new AssertionError();
                scalarMs[i] = (t1 - t0) / 1e6;
                scalarNsPerCall[i] = (t1 - t0) / 10000.0;
            }

            // 6b. 1 MiB byte buffer transfer host -> guest -> sum every 64th byte x 20
            ByteBuffer directBuf = ByteBuffer.allocateDirect(BUF_SIZE);
            byte[] heapBytes = new byte[BUF_SIZE];
            for (int i = 0; i < BUF_SIZE; i++) {
                byte b = (byte) (i & 0xFF);
                directBuf.put(i, b);
                heapBytes[i] = b;
            }
            ByteBuffer heapBuf = ByteBuffer.wrap(heapBytes);

            Value fnSumZeroCopy = ctx.eval("js",
                "(function(buf) {\n" +
                "  const u = new Uint8Array(buf);\n" +
                "  let sum = 0;\n" +
                "  for (let i = 0; i < u.length; i += 64) sum += u[i];\n" +
                "  return sum;\n" +
                "})");

            Value fnSumCopy = ctx.eval("js",
                "(function(buf) {\n" +
                "  const u = new Uint8Array(buf).slice();\n" +
                "  let sum = 0;\n" +
                "  for (let i = 0; i < u.length; i += 64) sum += u[i];\n" +
                "  return sum;\n" +
                "})");

            // Runtime zero-copy verification via mutation test
            Value fnMakeView = ctx.eval("js", "(function(b) { return new Uint8Array(b); })");
            Value fnMakeCopy = ctx.eval("js", "(function(b) { return new Uint8Array(b).slice(); })");

            Value vDirect = fnMakeView.execute(directBuf);
            directBuf.put(0, (byte) 123);
            boolean directZeroCopy = (vDirect.getArrayElement(0).asInt() == 123);
            directBuf.put(0, (byte) 0);

            Value vHeap = fnMakeView.execute(heapBuf);
            heapBytes[0] = (byte) 123;
            boolean heapZeroCopy = (vHeap.getArrayElement(0).asInt() == 123);
            heapBytes[0] = (byte) 0;

            Value vDirectCopy = fnMakeCopy.execute(directBuf);
            directBuf.put(0, (byte) 123);
            boolean directSliceZeroCopy = (vDirectCopy.getArrayElement(0).asInt() == 123);
            directBuf.put(0, (byte) 0);

            Value vRawArr = fnMakeView.execute((Object) heapBytes);
            heapBytes[0] = (byte) 123;
            boolean rawArrZeroCopy = (vRawArr.getArrayElement(0).asInt() == 123);
            heapBytes[0] = (byte) 0;

            // Measure directBuf zero-copy (5 warmup, 20 measured)
            double[] directZcMs = new double[20];
            for (int i = 0; i < 5; i++) {
                if (fnSumZeroCopy.execute(directBuf).asInt() != EXPECTED_SUM) throw new AssertionError();
            }
            for (int i = 0; i < 20; i++) {
                long t0 = System.nanoTime();
                int sum = fnSumZeroCopy.execute(directBuf).asInt();
                long t1 = System.nanoTime();
                if (sum != EXPECTED_SUM) throw new AssertionError("directZc sum=" + sum);
                directZcMs[i] = (t1 - t0) / 1e6;
            }

            // Measure heapBuf zero-copy (5 warmup, 20 measured)
            double[] heapZcMs = new double[20];
            for (int i = 0; i < 5; i++) {
                if (fnSumZeroCopy.execute(heapBuf).asInt() != EXPECTED_SUM) throw new AssertionError();
            }
            for (int i = 0; i < 20; i++) {
                long t0 = System.nanoTime();
                int sum = fnSumZeroCopy.execute(heapBuf).asInt();
                long t1 = System.nanoTime();
                if (sum != EXPECTED_SUM) throw new AssertionError("heapZc sum=" + sum);
                heapZcMs[i] = (t1 - t0) / 1e6;
            }

            // Measure explicit 1 MiB copy (new Uint8Array(directBuf).slice())
            double[] explicitCopyMs = new double[20];
            for (int i = 0; i < 5; i++) {
                if (fnSumCopy.execute(directBuf).asInt() != EXPECTED_SUM) throw new AssertionError();
            }
            for (int i = 0; i < 20; i++) {
                long t0 = System.nanoTime();
                int sum = fnSumCopy.execute(directBuf).asInt();
                long t1 = System.nanoTime();
                if (sum != EXPECTED_SUM) throw new AssertionError("explicitCopy sum=" + sum);
                explicitCopyMs[i] = (t1 - t0) / 1e6;
            }

            // Measure raw byte[] -> new Uint8Array(byte[]) (copy semantics via foreign array)
            double[] rawArrMs = new double[20];
            for (int i = 0; i < 5; i++) {
                if (fnSumZeroCopy.execute((Object) heapBytes).asInt() != EXPECTED_SUM) throw new AssertionError();
            }
            for (int i = 0; i < 20; i++) {
                long t0 = System.nanoTime();
                int sum = fnSumZeroCopy.execute((Object) heapBytes).asInt();
                long t1 = System.nanoTime();
                if (sum != EXPECTED_SUM) throw new AssertionError("rawArr sum=" + sum);
                rawArrMs[i] = (t1 - t0) / 1e6;
            }

            // Guest -> Host __echo(1MiB Uint8Array)
            Value fnEcho = ctx.eval("js",
                "(() => {\n" +
                "  const u = new Uint8Array(1048576);\n" +
                "  return function() { return __echo(u); };\n" +
                "})()");
            double[] echoMs = new double[20];
            for (int i = 0; i < 5; i++) {
                if (fnEcho.execute().asLong() != BUF_SIZE) throw new AssertionError();
            }
            for (int i = 0; i < 20; i++) {
                long t0 = System.nanoTime();
                long len = fnEcho.execute().asLong();
                long t1 = System.nanoTime();
                if (len != BUF_SIZE) throw new AssertionError("echo len=" + len);
                echoMs[i] = (t1 - t0) / 1e6;
            }

            long[] mem = readProcMemKib();
            System.out.println("{"
                + "\"scalar_now_10k\":{"
                + "\"total_ms\":" + statsJson(scalarMs) + ","
                + "\"ns_per_call_med\":" + fmt(percentile(scalarNsPerCall, 0.50)) + ","
                + "\"ns_per_call_p95\":" + fmt(percentile(scalarNsPerCall, 0.95))
                + "},"
                + "\"buffer_1mib_host_to_guest\":{"
                + "\"expected_sum\":" + EXPECTED_SUM + ","
                + "\"direct_bytebuffer_zerocopy\":{\"zero_copy_verified\":" + directZeroCopy + ",\"stats\":" + statsJson(directZcMs) + "},"
                + "\"heap_bytebuffer_zerocopy\":{\"zero_copy_verified\":" + heapZeroCopy + ",\"stats\":" + statsJson(heapZcMs) + "},"
                + "\"direct_bytebuffer_explicit_copy\":{\"zero_copy_verified\":" + directSliceZeroCopy + ",\"stats\":" + statsJson(explicitCopyMs) + "},"
                + "\"raw_byte_array\":{\"zero_copy_verified\":" + rawArrZeroCopy + ",\"stats\":" + statsJson(rawArrMs) + "}"
                + "},"
                + "\"guest_to_host_echo_1mib\":" + statsJson(echoMs) + ","
                + "\"vm_hwm_kib\":" + mem[0] + ","
                + "\"vm_rss_kib\":" + mem[1]
                + "}");
        }
    }

    static void cmdDensity(String mode, int count) {
        long t0 = System.nanoTime();
        List<Engine> engines = new ArrayList<>();
        List<Context> contexts = new ArrayList<>();
        try {
            if ("shared-engine".equals(mode)) {
                Engine shared = Engine.create("js");
                engines.add(shared);
                Source src = Source.newBuilder("js", JS_DENSITY_ALLOC, "density.js").cached(true).buildLiteral();
                for (int i = 0; i < count; i++) {
                    Context c = newContext(shared);
                    bindHostFns(c);
                    int len = c.eval(src).asInt();
                    if (len != 10000) throw new AssertionError("Expected 10000, got " + len);
                    contexts.add(c);
                }
            } else if ("separate-engine".equals(mode)) {
                for (int i = 0; i < count; i++) {
                    Engine e = Engine.create("js");
                    Context c = newContext(e);
                    bindHostFns(c);
                    int len = c.eval("js", JS_DENSITY_ALLOC).asInt();
                    if (len != 10000) throw new AssertionError("Expected 10000, got " + len);
                    engines.add(e);
                    contexts.add(c);
                }
            } else {
                throw new IllegalArgumentException("Unknown mode: " + mode);
            }

            // Verify all contexts are still live and hold their 10,000-element arrays
            for (Context c : contexts) {
                int len = c.eval("js", "a.length").asInt();
                if (len != 10000) throw new AssertionError("Context lost state: " + len);
            }

            double createMs = (System.nanoTime() - t0) / 1e6;
            long[] memPreGc = readProcMemKib();
            System.gc();
            try { Thread.sleep(50); } catch (InterruptedException ignored) {}
            // Touch all contexts again post-GC to prove liveness
            for (Context c : contexts) {
                int len = c.eval("js", "a[9999].i").asInt();
                if (len != 9999) throw new AssertionError("Post-GC verify failed: " + len);
            }
            long[] memPostGc = readProcMemKib();

            System.out.println("{"
                + "\"mode\":" + esc(mode) + ","
                + "\"count\":" + count + ","
                + "\"create_and_alloc_ms\":" + fmt(createMs) + ","
                + "\"vm_hwm_kib\":" + Math.max(memPreGc[0], memPostGc[0]) + ","
                + "\"vm_rss_pre_gc_kib\":" + memPreGc[1] + ","
                + "\"vm_rss_post_gc_kib\":" + memPostGc[1]
                + "}");
        } finally {
            for (Context c : contexts) {
                try { c.close(); } catch (Throwable ignored) {}
            }
            for (Engine e : engines) {
                try { e.close(); } catch (Throwable ignored) {}
            }
        }
    }

    static void cmdHostileTimeout() {
        ScheduledExecutorService sched = Executors.newSingleThreadScheduledExecutor(r -> {
            Thread t = new Thread(r, "cancel-timer");
            t.setDaemon(true);
            return t;
        });
        try (Engine engine = Engine.create("js")) {
            // 8a-1: Background thread calling context.close(true) at 50ms (n=10)
            int n = 10;
            double[] closeTrueMs = new double[n];
            int closeTrueCancelledCount = 0;
            int closeTrueHostHealthyCount = 0;

            for (int i = 0; i < n; i++) {
                Context victim = newContext(engine);
                ScheduledFuture<?> f = sched.schedule(() -> {
                    try { victim.close(true); } catch (Throwable ignored) {}
                }, 50, TimeUnit.MILLISECONDS);
                long t0 = System.nanoTime();
                try {
                    victim.eval("js", JS_INF_LOOP);
                    throw new AssertionError("Infinite loop did not cancel!");
                } catch (PolyglotException e) {
                    long t1 = System.nanoTime();
                    closeTrueMs[i] = (t1 - t0) / 1e6;
                    if (e.isCancelled()) closeTrueCancelledCount++;
                } finally {
                    f.cancel(false);
                    try { victim.close(); } catch (Throwable ignored) {}
                }
                try (Context ok = newContext(engine)) {
                    if (ok.eval("js", "1 + 1").asInt() == 2) closeTrueHostHealthyCount++;
                }
            }

            // 8a-2: Built-in sandbox.MaxCPUTime = 50ms (n=10)
            boolean maxCpuSupported = true;
            String maxCpuError = null;
            double[] maxCpuMs = new double[n];
            int maxCpuExhaustedCount = 0;
            int maxCpuHostHealthyCount = 0;
            for (int i = 0; i < n; i++) {
                try {
                    Context victim = Context.newBuilder("js")
                        .engine(engine)
                        .allowHostAccess(SAFE_HOST_ACCESS)
                        .option("sandbox.MaxCPUTime", "50ms")
                        .build();
                    long t0 = System.nanoTime();
                    try {
                        victim.eval("js", JS_INF_LOOP);
                        throw new AssertionError("MaxCPUTime did not trigger!");
                    } catch (PolyglotException e) {
                        long t1 = System.nanoTime();
                        maxCpuMs[i] = (t1 - t0) / 1e6;
                        if (e.isResourceExhausted() && e.isCancelled()) maxCpuExhaustedCount++;
                    } finally {
                        try { victim.close(); } catch (Throwable ignored) {}
                    }
                    try (Context ok = newContext(engine)) {
                        if (ok.eval("js", "1 + 1").asInt() == 2) maxCpuHostHealthyCount++;
                    }
                } catch (Throwable e) {
                    maxCpuSupported = false;
                    maxCpuError = e.getClass().getSimpleName() + ": " + e.getMessage();
                    break;
                }
            }

            // 8a-3: Deterministic ResourceLimits.statementLimit(1_000_000) (n=5)
            double[] stmtMs = new double[5];
            int stmtExhaustedCount = 0;
            for (int i = 0; i < 5; i++) {
                ResourceLimits limits = ResourceLimits.newBuilder()
                    .statementLimit(1_000_000L, null)
                    .build();
                try (Context victim = Context.newBuilder("js")
                        .engine(engine)
                        .allowHostAccess(SAFE_HOST_ACCESS)
                        .resourceLimits(limits)
                        .build()) {
                    long t0 = System.nanoTime();
                    try {
                        victim.eval("js", JS_INF_LOOP);
                        throw new AssertionError("statementLimit did not trigger!");
                    } catch (PolyglotException e) {
                        long t1 = System.nanoTime();
                        stmtMs[i] = (t1 - t0) / 1e6;
                        if (e.isResourceExhausted() && e.isCancelled()) stmtExhaustedCount++;
                    }
                } catch (PolyglotException ignored) {}
            }

            long[] mem = readProcMemKib();
            System.out.println("{"
                + "\"close_true_50ms\":{"
                + "\"cancelled_count\":" + closeTrueCancelledCount + ","
                + "\"host_healthy_count\":" + closeTrueHostHealthyCount + ","
                + "\"stats\":" + statsJson(closeTrueMs)
                + "},"
                + "\"sandbox_max_cpu_time_50ms\":{"
                + "\"supported\":" + maxCpuSupported + ","
                + "\"error\":" + esc(maxCpuError) + ","
                + "\"exhausted_and_cancelled_count\":" + maxCpuExhaustedCount + ","
                + "\"host_healthy_count\":" + maxCpuHostHealthyCount + ","
                + "\"stats\":" + (maxCpuSupported ? statsJson(maxCpuMs) : "null")
                + "},"
                + "\"resource_limits_1m_statements\":{"
                + "\"exhausted_and_cancelled_count\":" + stmtExhaustedCount + ","
                + "\"stats\":" + statsJson(stmtMs)
                + "},"
                + "\"vm_hwm_kib\":" + mem[0] + ","
                + "\"vm_rss_kib\":" + mem[1]
                + "}");
        } finally {
            sched.shutdownNow();
        }
    }

    static void cmdHostileMem(String mode) {
        if ("sandbox-64m".equals(mode)) {
            boolean supported = true;
            boolean caught = false;
            boolean isResourceExhausted = false;
            boolean isCancelled = false;
            boolean siblingAlive = false;
            boolean freshCtxOk = false;
            double wallMs = -1;
            String errClass = null;
            String errMsg = null;

            try (Engine engine = Engine.create("js")) {
                Context sibling = null;
                Context bomb = null;
                try {
                    sibling = Context.newBuilder("js")
                        .engine(engine)
                        .allowHostAccess(SAFE_HOST_ACCESS)
                        .option("sandbox.MaxHeapMemory", "64MB")
                        .build();
                    sibling.eval("js", "globalThis.alive = 42;");

                    bomb = Context.newBuilder("js")
                        .engine(engine)
                        .allowHostAccess(SAFE_HOST_ACCESS)
                        .option("sandbox.MaxHeapMemory", "64MB")
                        .build();
                } catch (Throwable e) {
                    supported = false;
                    errClass = e.getClass().getName();
                    errMsg = e.getMessage();
                }

                if (supported && bomb != null) {
                    long t0 = System.nanoTime();
                    try {
                        bomb.eval("js", JS_MEM_BOMB);
                    } catch (PolyglotException e) {
                        wallMs = (System.nanoTime() - t0) / 1e6;
                        caught = true;
                        isResourceExhausted = e.isResourceExhausted();
                        isCancelled = e.isCancelled();
                        errClass = e.getClass().getName();
                        errMsg = e.getMessage();
                    } catch (Throwable e) {
                        wallMs = (System.nanoTime() - t0) / 1e6;
                        caught = true;
                        errClass = e.getClass().getName();
                        errMsg = e.getMessage();
                    } finally {
                        try { bomb.close(); } catch (Throwable ignored) {}
                    }

                    if (sibling != null) {
                        try {
                            siblingAlive = (sibling.eval("js", "globalThis.alive + 1").asInt() == 43);
                        } catch (Throwable ignored) {}
                        try { sibling.close(); } catch (Throwable ignored) {}
                    }

                    try (Context ok = newContext(engine)) {
                        freshCtxOk = (ok.eval("js", "1 + 1").asInt() == 2);
                    } catch (Throwable ignored) {}
                } else if (sibling != null) {
                    try { sibling.close(); } catch (Throwable ignored) {}
                }
            }

            long[] mem = readProcMemKib();
            System.out.println("{"
                + "\"mode\":\"sandbox-64m\","
                + "\"supported\":" + supported + ","
                + "\"caught\":" + caught + ","
                + "\"is_resource_exhausted\":" + isResourceExhausted + ","
                + "\"is_cancelled\":" + isCancelled + ","
                + "\"wall_ms\":" + fmt(wallMs) + ","
                + "\"sibling_alive\":" + siblingAlive + ","
                + "\"fresh_ctx_ok\":" + freshCtxOk + ","
                + "\"error_class\":" + esc(errClass) + ","
                + "\"error_msg\":" + esc(errMsg) + ","
                + "\"vm_hwm_kib\":" + mem[0] + ","
                + "\"vm_rss_kib\":" + mem[1]
                + "}");
        } else if ("xmx-64m".equals(mode)) {
            boolean caught = false;
            boolean freshCtxOk = false;
            double wallMs = -1;
            String errClass = null;
            String errMsg = null;

            try (Engine engine = Engine.create("js")) {
                Context bomb = newContext(engine);
                long t0 = System.nanoTime();
                try {
                    bomb.eval("js", JS_MEM_BOMB);
                } catch (Throwable e) {
                    wallMs = (System.nanoTime() - t0) / 1e6;
                    caught = true;
                    errClass = e.getClass().getName();
                    errMsg = e.getMessage();
                } finally {
                    try { bomb.close(true); } catch (Throwable ignored) {}
                    bomb = null;
                }
                System.gc();
                try (Context ok = newContext(engine)) {
                    freshCtxOk = (ok.eval("js", "1 + 1").asInt() == 2);
                } catch (Throwable ignored) {}
            }

            long[] mem = readProcMemKib();
            System.out.println("{"
                + "\"mode\":\"xmx-64m\","
                + "\"caught\":" + caught + ","
                + "\"wall_ms\":" + fmt(wallMs) + ","
                + "\"fresh_ctx_ok\":" + freshCtxOk + ","
                + "\"error_class\":" + esc(errClass) + ","
                + "\"error_msg\":" + esc(errMsg) + ","
                + "\"vm_hwm_kib\":" + mem[0] + ","
                + "\"vm_rss_kib\":" + mem[1]
                + "}");
        } else {
            throw new IllegalArgumentException("Unknown hostile-mem mode: " + mode);
        }
    }

    static void cmdHostileIsolation() {
        try (Engine engine = Engine.create("js")) {
            // Concurrent contexts: ctx2 created BEFORE ctx1 pollutes
            boolean isolatedConcurrent;
            try (Context ctx1 = newContext(engine);
                 Context ctx2 = newContext(engine)) {
                ctx1.eval("js", "globalThis.__leak = 123; Object.prototype.evil = 456; Array.prototype.evilArr = 789;");
                boolean c1Polluted = ctx1.eval("js", "globalThis.__leak === 123 && ({}).evil === 456 && ([]).evilArr === 789").asBoolean();
                boolean c2Clean = ctx2.eval("js", "typeof globalThis.__leak === 'undefined' && ({}).evil === undefined && ([]).evilArr === undefined").asBoolean();
                isolatedConcurrent = c1Polluted && c2Clean;
            }

            // Sequential context: ctx3 created AFTER ctx1 polluted on same shared Engine
            boolean isolatedSequential;
            try (Context ctx3 = newContext(engine)) {
                isolatedSequential = ctx3.eval("js", "typeof globalThis.__leak === 'undefined' && ({}).evil === undefined && ([]).evilArr === undefined").asBoolean();
            }

            System.out.println("{"
                + "\"isolated_concurrent_on_shared_engine\":" + isolatedConcurrent + ","
                + "\"isolated_sequential_on_shared_engine\":" + isolatedSequential + ","
                + "\"all_passed\":" + (isolatedConcurrent && isolatedSequential)
                + "}");
        }
    }

    public static void main(String[] args) {
        if (args.length == 0) {
            System.err.println("Usage: GraalBench <info|cold-run|warm-create|sieve|json|heavy-graph|boundary|density|hostile-timeout|hostile-mem|hostile-isolation>");
            System.exit(2);
        }
        switch (args[0]) {
            case "info" -> cmdInfo();
            case "cold-run" -> cmdColdRun();
            case "warm-create" -> cmdWarmCreate();
            case "sieve" -> runComputeBench("sieve_200k", JS_SIEVE, 17984);
            case "json" -> runComputeBench("json_2000", JS_JSON, 26);
            case "heavy-graph" -> cmdHeavyGraph();
            case "boundary" -> cmdBoundary();
            case "density" -> {
                if (args.length < 3) {
                    System.err.println("Usage: GraalBench density <shared-engine|separate-engine> <count>");
                    System.exit(2);
                }
                cmdDensity(args[1], Integer.parseInt(args[2]));
            }
            case "hostile-timeout" -> cmdHostileTimeout();
            case "hostile-mem" -> {
                if (args.length < 2) {
                    System.err.println("Usage: GraalBench hostile-mem <sandbox-64m|xmx-64m>");
                    System.exit(2);
                }
                cmdHostileMem(args[1]);
            }
            case "hostile-isolation" -> cmdHostileIsolation();
            default -> {
                System.err.println("Unknown command: " + args[0]);
                System.exit(2);
            }
        }
    }
}
