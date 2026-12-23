#!/usr/bin/env python3
"""
Standardized Pure-JS Benchmark Orchestrator for GraalVM / GraalJS (JVM + Native Image).
Runs every item of the 9-item Pure-JS Benchmark Contract cleanly and writes results.json.
"""

import json
import math
import os
import subprocess
import sys
import time
from pathlib import Path

GRAAL_HOME = Path.home() / "graal-bench/opt/graalvm-community-25.6.5.1+2.1"
GRAALJS_HOME = Path.home() / "graal-bench/opt/graaljs-community-25.6.5.1-linux-amd64"
HARNESS_DIR = Path.home() / "graal-bench/harness"
JAVA_BIN = str(GRAAL_HOME / "bin/java")
NATIVE_IMAGE_BIN = str(GRAAL_HOME / "bin/native-image")
GRAALJS_BIN = str(GRAALJS_HOME / "bin/js")
NATIVE_BENCH_BIN = str(HARNESS_DIR / "target/graal-bench-native")
CLASSPATH = f"{HARNESS_DIR}/target/classes:{HARNESS_DIR}/target/lib/*"


def percentile(vals, p):
    if not vals:
        return None
    s = sorted(vals)
    if len(s) == 1:
        return round(s[0], 4)
    idx = p * (len(s) - 1)
    lo = int(math.floor(idx))
    hi = int(math.ceil(idx))
    frac = idx - lo
    return round(s[lo] * (1.0 - frac) + s[hi] * frac, 4)


def summarize(vals):
    if not vals:
        return None
    return {
        "n": len(vals),
        "min": round(min(vals), 4),
        "med": percentile(vals, 0.50),
        "p95": percentile(vals, 0.95),
        "max": round(max(vals), 4),
        "samples": [round(v, 4) for v in vals],
    }


def run_capture(cmd):
    p = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    return p.stdout.strip()


def spawn_measured(cmd, timeout=120):
    """Spawn a subprocess and measure exact wall_ms + child ru_maxrss via os.wait4."""
    t0 = time.perf_counter()
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    stdout_chunks = []
    stderr_chunks = []
    # Read pipes cleanly using wait4 after draining? For small outputs (<64KB) communicate is fine,
    # Wait: Popen.communicate calls wait(), which consumes the child before we can call wait4!
    # Instead, read stdout/stderr to EOF, then call os.wait4(proc.pid, 0) while proc is zombie!
    out_bytes = proc.stdout.read()
    err_bytes = proc.stderr.read()
    proc.stdout.close()
    proc.stderr.close()
    _, status, rusage = os.wait4(proc.pid, 0)
    t1 = time.perf_counter()
    proc.returncode = os.waitstatus_to_exitcode(status)
    return {
        "returncode": proc.returncode,
        "wall_ms": (t1 - t0) * 1000.0,
        "ru_maxrss_kib": rusage.ru_maxrss,
        "ru_maxrss_mib": round(rusage.ru_maxrss / 1024.0, 3),
        "stdout": out_bytes.decode("utf-8", errors="replace").strip(),
        "stderr": err_bytes.decode("utf-8", errors="replace").strip(),
    }


def parse_last_json_line(stdout):
    for line in reversed(stdout.splitlines()):
        line = line.strip()
        if line.startswith("{") and line.endswith("}"):
            return json.loads(line)
    raise RuntimeError(f"No JSON line in stdout:\n{stdout}")


def jvm_cmd(subargs, extra_jvm_flags=None):
    flags = extra_jvm_flags or []
    return [JAVA_BIN, "--enable-native-access=ALL-UNNAMED", *flags, "-cp", CLASSPATH, "bench.GraalBench", *subargs]


def native_cmd(subargs, extra_flags=None):
    flags = extra_flags or []
    return [NATIVE_BENCH_BIN, *flags, *subargs]


def collect_system_info():
    has_native = Path(NATIVE_BENCH_BIN).exists()
    info = {
        "timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "lscpu": run_capture(["lscpu"]),
        "free_h": run_capture(["free", "-h"]),
        "uname": run_capture(["uname", "-a"]),
        "uptime_before": run_capture(["uptime"]),
        "java_version": run_capture([JAVA_BIN, "-version"]),
        "native_image_version": run_capture([NATIVE_IMAGE_BIN, "--version"]),
        "graaljs_standalone_version": run_capture([GRAALJS_BIN, "--version"]),
        "native_bench_exists": has_native,
        "native_bench_size_bytes": Path(NATIVE_BENCH_BIN).stat().st_size if has_native else None,
        "graaljs_bin_size_bytes": Path(GRAALJS_BIN).stat().st_size,
        "graaljs_libjsvm_size_bytes": (GRAALJS_HOME / "lib/libjsvm.so").stat().st_size,
    }
    jvm_info = spawn_measured(jvm_cmd(["info"]))
    info["jvm_engine_info"] = parse_last_json_line(jvm_info["stdout"])
    if has_native:
        nat_info = spawn_measured(native_cmd(["info"]))
        info["native_engine_info"] = parse_last_json_line(nat_info["stdout"])
    return info


def bench_cold_start(has_native):
    print("[1/8] Cold process start (1 + 1)...", flush=True)
    res = {}

    # /bin/true baseline (warmup 5, n=30)
    for _ in range(5):
        spawn_measured(["/bin/true"])
    walls, rsses = [], []
    for _ in range(30):
        r = spawn_measured(["/bin/true"])
        assert r["returncode"] == 0
        walls.append(r["wall_ms"])
        rsses.append(r["ru_maxrss_mib"])
    res["bin_true"] = {
        "wall_ms": summarize(walls),
        "ru_maxrss_mib": summarize(rsses),
    }

    # GraalVM JVM cold-run (warmup 3, n=15)
    for _ in range(3):
        r = spawn_measured(jvm_cmd(["cold-run"]))
        assert r["returncode"] == 0, r
    walls, inners, hwms, rsses = [], [], [], []
    for _ in range(15):
        r = spawn_measured(jvm_cmd(["cold-run"]))
        assert r["returncode"] == 0, r
        d = parse_last_json_line(r["stdout"])
        assert d["result"] == 2
        walls.append(r["wall_ms"])
        inners.append(d["inner_ms"])
        hwms.append(d["vm_hwm_kib"] / 1024.0)
        rsses.append(r["ru_maxrss_mib"])
    res["graal_jvm"] = {
        "wall_ms": summarize(walls),
        "inner_ms": summarize(inners),
        "vm_hwm_mib": summarize(hwms),
        "ru_maxrss_mib": summarize(rsses),
    }

    # GraalJS Native Image (our compiled GraalBench) cold-run (warmup 3, n=15)
    if has_native:
        for _ in range(3):
            r = spawn_measured(native_cmd(["cold-run"]))
            assert r["returncode"] == 0, r
        walls, inners, hwms, rsses = [], [], [], []
        for _ in range(15):
            r = spawn_measured(native_cmd(["cold-run"]))
            assert r["returncode"] == 0, r
            d = parse_last_json_line(r["stdout"])
            assert d["result"] == 2
            walls.append(r["wall_ms"])
            inners.append(d["inner_ms"])
            hwms.append(d["vm_hwm_kib"] / 1024.0)
            rsses.append(r["ru_maxrss_mib"])
        res["graal_native_bench"] = {
            "wall_ms": summarize(walls),
            "inner_ms": summarize(inners),
            "vm_hwm_mib": summarize(hwms),
            "ru_maxrss_mib": summarize(rsses),
        }

    # Official graaljs-community standalone native binary (warmup 3, n=15)
    js_expr = "if (1 + 1 !== 2) throw new Error('bad');"
    for _ in range(3):
        r = spawn_measured([GRAALJS_BIN, "-e", js_expr])
        assert r["returncode"] == 0, r
    walls, rsses = [], []
    for _ in range(15):
        r = spawn_measured([GRAALJS_BIN, "-e", js_expr])
        assert r["returncode"] == 0, r
        walls.append(r["wall_ms"])
        rsses.append(r["ru_maxrss_mib"])
    res["graaljs_standalone_native"] = {
        "wall_ms": summarize(walls),
        "ru_maxrss_mib": summarize(rsses),
    }
    return res


def run_mode_suite(mode_name, cmd_fn):
    print(f"=== Running suite for mode: {mode_name} ===", flush=True)
    out = {}

    print(f"  [2/8] {mode_name}: warm-create...", flush=True)
    r = spawn_measured(cmd_fn(["warm-create"]))
    assert r["returncode"] == 0, r
    out["warm_create"] = parse_last_json_line(r["stdout"])

    print(f"  [3/8] {mode_name}: sieve (200k)...", flush=True)
    r = spawn_measured(cmd_fn(["sieve"]))
    assert r["returncode"] == 0, r
    out["sieve_200k"] = parse_last_json_line(r["stdout"])

    print(f"  [4/8] {mode_name}: json (2000 objs)...", flush=True)
    r = spawn_measured(cmd_fn(["json"]))
    assert r["returncode"] == 0, r
    out["json_2000"] = parse_last_json_line(r["stdout"])

    print(f"  [5/8] {mode_name}: heavy-graph (200k linked objs, 5 fresh processes)...", flush=True)
    hg_runs = []
    for _ in range(5):
        r = spawn_measured(cmd_fn(["heavy-graph"]))
        assert r["returncode"] == 0, r
        d = parse_last_json_line(r["stdout"])
        d["proc_wall_ms"] = round(r["wall_ms"], 4)
        d["ru_maxrss_mib"] = r["ru_maxrss_mib"]
        d["vm_hwm_mib"] = round(d["vm_hwm_kib"] / 1024.0, 3)
        hg_runs.append(d)
    out["heavy_graph_200k"] = {
        "proc_wall_ms": summarize([x["proc_wall_ms"] for x in hg_runs]),
        "eval_ms": summarize([x["eval_ms"] for x in hg_runs]),
        "total_in_proc_ms": summarize([x["total_in_proc_ms"] for x in hg_runs]),
        "vm_hwm_mib": summarize([x["vm_hwm_mib"] for x in hg_runs]),
        "ru_maxrss_mib": summarize([x["ru_maxrss_mib"] for x in hg_runs]),
        "runs": hg_runs,
    }

    print(f"  [6/8] {mode_name}: boundary (__now x10k + 1 MiB buffer)...", flush=True)
    r = spawn_measured(cmd_fn(["boundary"]))
    assert r["returncode"] == 0, r
    out["boundary"] = parse_last_json_line(r["stdout"])

    print(f"  [7/8] {mode_name}: concurrency & memory density...", flush=True)
    density = {"shared_engine": {}, "separate_engine": {}}
    for n in [0, 1, 4, 8, 16]:
        r = spawn_measured(cmd_fn(["density", "shared-engine", str(n)]))
        assert r["returncode"] == 0, r
        d = parse_last_json_line(r["stdout"])
        d["vm_hwm_mib"] = round(d["vm_hwm_kib"] / 1024.0, 3)
        d["vm_rss_pre_gc_mib"] = round(d["vm_rss_pre_gc_kib"] / 1024.0, 3)
        d["vm_rss_post_gc_mib"] = round(d["vm_rss_post_gc_kib"] / 1024.0, 3)
        d["ru_maxrss_mib"] = r["ru_maxrss_mib"]
        density["shared_engine"][str(n)] = d
    base_hwm = density["shared_engine"]["0"]["vm_hwm_mib"]
    base_rss_pre = density["shared_engine"]["0"]["vm_rss_pre_gc_mib"]
    base_rss_post = density["shared_engine"]["0"]["vm_rss_post_gc_mib"]
    density["shared_engine_marginal_mib_per_ctx_at_16"] = {
        "by_vm_hwm": round((density["shared_engine"]["16"]["vm_hwm_mib"] - base_hwm) / 16.0, 3),
        "by_vm_rss_pre_gc": round((density["shared_engine"]["16"]["vm_rss_pre_gc_mib"] - base_rss_pre) / 16.0, 3),
        "by_vm_rss_post_gc": round((density["shared_engine"]["16"]["vm_rss_post_gc_mib"] - base_rss_post) / 16.0, 3),
    }

    for n in [1, 4, 8, 16]:
        r = spawn_measured(cmd_fn(["density", "separate-engine", str(n)]))
        if r["returncode"] != 0:
            density["separate_engine"][str(n)] = {
                "error": True,
                "returncode": r["returncode"],
                "stderr": r["stderr"][-500:],
                "ru_maxrss_mib": r["ru_maxrss_mib"],
            }
            break
        d = parse_last_json_line(r["stdout"])
        d["vm_hwm_mib"] = round(d["vm_hwm_kib"] / 1024.0, 3)
        d["vm_rss_pre_gc_mib"] = round(d["vm_rss_pre_gc_kib"] / 1024.0, 3)
        d["vm_rss_post_gc_mib"] = round(d["vm_rss_post_gc_kib"] / 1024.0, 3)
        d["ru_maxrss_mib"] = r["ru_maxrss_mib"]
        density["separate_engine"][str(n)] = d
    if "16" in density["separate_engine"] and not density["separate_engine"]["16"].get("error"):
        density["separate_engine_marginal_mib_per_engine_at_16"] = {
            "by_vm_hwm": round((density["separate_engine"]["16"]["vm_hwm_mib"] - base_hwm) / 16.0, 3),
            "by_vm_rss_pre_gc": round((density["separate_engine"]["16"]["vm_rss_pre_gc_mib"] - base_rss_pre) / 16.0, 3),
            "by_vm_rss_post_gc": round((density["separate_engine"]["16"]["vm_rss_post_gc_mib"] - base_rss_post) / 16.0, 3),
        }
    out["density"] = density

    print(f"  [8/8] {mode_name}: hostile guest isolation & limits...", flush=True)
    r_to = spawn_measured(cmd_fn(["hostile-timeout"]))
    assert r_to["returncode"] == 0, r_to
    hostile = {"timeout_8a": parse_last_json_line(r_to["stdout"])}

    r_mem_sb = spawn_measured(cmd_fn(["hostile-mem", "sandbox-64m"]))
    mem_sb = parse_last_json_line(r_mem_sb["stdout"]) if r_mem_sb["returncode"] == 0 else {
        "returncode": r_mem_sb["returncode"], "stderr": r_mem_sb["stderr"][-500:]
    }
    if "vm_hwm_kib" in mem_sb:
        mem_sb["vm_hwm_mib"] = round(mem_sb["vm_hwm_kib"] / 1024.0, 3)
    mem_sb["ru_maxrss_mib"] = r_mem_sb["ru_maxrss_mib"]

    r_mem_xmx = spawn_measured(cmd_fn(["hostile-mem", "xmx-64m"], extra_flags=["-Xmx64m"]))
    if r_mem_xmx["returncode"] == 0 and "{" in r_mem_xmx["stdout"]:
        mem_xmx = parse_last_json_line(r_mem_xmx["stdout"])
        mem_xmx["vm_hwm_mib"] = round(mem_xmx["vm_hwm_kib"] / 1024.0, 3)
    else:
        mem_xmx = {
            "returncode": r_mem_xmx["returncode"],
            "wall_ms": round(r_mem_xmx["wall_ms"], 4),
            "stdout": r_mem_xmx["stdout"][-500:],
            "stderr": r_mem_xmx["stderr"][-500:],
        }
    mem_xmx["ru_maxrss_mib"] = r_mem_xmx["ru_maxrss_mib"]

    r_iso = spawn_measured(cmd_fn(["hostile-isolation"]))
    assert r_iso["returncode"] == 0, r_iso

    hostile["memory_bomb_8b"] = {
        "per_context_sandbox_max_heap_64m": mem_sb,
        "process_xmx_64m": mem_xmx,
    }
    hostile["cross_sandbox_isolation_8c"] = parse_last_json_line(r_iso["stdout"])
    out["hostile"] = hostile
    return out


def main():
    sys_info = collect_system_info()
    has_native = sys_info["native_bench_exists"]
    results = {
        "system": sys_info,
        "cold_start": bench_cold_start(has_native),
        "graal_jvm": run_mode_suite("graal_jvm", lambda sub, extra_flags=None: jvm_cmd(sub, extra_flags)),
    }
    if has_native:
        results["graal_native_image"] = run_mode_suite("graal_native_image", lambda sub, extra_flags=None: native_cmd(sub, extra_flags))
    results["system"]["uptime_after"] = run_capture(["uptime"])

    out_path = HARNESS_DIR / "results.json"
    out_path.write_text(json.dumps(results, indent=2))
    print(f"DONE! Wrote {out_path} ({out_path.stat().st_size} bytes)", flush=True)


if __name__ == "__main__":
    main()
