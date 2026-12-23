#!/usr/bin/env python3
"""
Clean, zero-noise Pure-JS benchmark orchestrator for:
  - isolated-vm@7.0.2 (Node 24)
  - Rust Direct-V8 (v8 158.1.0, ptrcomp=ON)
  - Rust Direct-V8 (v8 158.1.0, ptrcomp=OFF)

Measures all 9 items of the Standardized Pure-JS Benchmark Contract and saves raw JSON.
"""

import json
import math
import os
import platform
import subprocess
import sys
import time
from pathlib import Path

BASE = Path(__file__).resolve().parent
BIN_PTR = str(BASE / "bin" / "purejs-v8-ptrcomp")
BIN_NOPTR = str(BASE / "bin" / "purejs-v8-noptr")
IVM_COLD = str(BASE / "ivm_cold.cjs")
IVM_BENCH = str(BASE / "ivm_bench.cjs")
NODE_BIN = os.environ.get("NODE_BIN", "node")


def run_cmd(cmd, cwd=None, check=True):
    p = subprocess.run(cmd, cwd=cwd or str(BASE), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if check and p.returncode != 0:
        raise RuntimeError(f"Command failed ({p.returncode}): {cmd}\nSTDOUT:\n{p.stdout}\nSTDERR:\n{p.stderr}")
    return p


def calc_stats(xs):
    s = sorted(xs)
    n = len(s)
    if n == 0:
        return {"n": 0, "med": 0.0, "p95": 0.0, "min": 0.0, "max": 0.0, "mean": 0.0}
    med = s[n // 2] if n % 2 == 1 else 0.5 * (s[n // 2 - 1] + s[n // 2])
    p95_idx = min(max(0, math.ceil(0.95 * n) - 1), n - 1)
    return {
        "n": n,
        "med": round(med, 4),
        "p95": round(s[p95_idx], 4),
        "min": round(s[0], 4),
        "max": round(s[-1], 4),
        "mean": round(sum(s) / n, 4),
    }


def bench_cold_process(cmd, n=15, warmup=3, hwm_cmd=None):
    for _ in range(warmup):
        run_cmd(cmd)
    times = []
    for _ in range(n):
        t0 = time.perf_counter_ns()
        run_cmd(cmd)
        t1 = time.perf_counter_ns()
        times.append((t1 - t0) / 1e6)
    res = {"wall_ms": calc_stats(times), "raw_ms": [round(t, 4) for t in times]}
    if hwm_cmd is not None:
        hwms = []
        for _ in range(5):
            out = json.loads(run_cmd(hwm_cmd).stdout.strip())
            assert out.get("val") == 2, f"bad cold val: {out}"
            hwms.append(float(out["hwm_mib"]))
        res["hwm_mib"] = calc_stats(hwms)
    return res


def gather_env_info():
    lscpu_out = run_cmd(["lscpu"], check=False).stdout
    cpu_model = ""
    cpu_cores = os.cpu_count()
    for line in lscpu_out.splitlines():
        if line.startswith("Model name:"):
            cpu_model = line.split(":", 1)[1].strip()
            break
    mem_total_mib = 0.0
    try:
        with open("/proc/meminfo") as f:
            for line in f:
                if line.startswith("MemTotal:"):
                    mem_total_mib = round(int(line.split()[1]) / 1024.0, 1)
                    break
    except OSError:
        pass
    uptime_str = run_cmd(["uptime"], check=False).stdout.strip()
    node_v = run_cmd([NODE_BIN, "-v"]).stdout.strip()
    ivm_pkg = run_cmd(
        [NODE_BIN, "-e", "console.log(require('isolated-vm/package.json').version)"],
        cwd=str(BASE),
    ).stdout.strip()
    return {
        "hostname": platform.node(),
        "kernel": platform.release(),
        "arch": platform.machine(),
        "cpu_model": cpu_model,
        "cpu_cores": cpu_cores,
        "ram_total_mib": mem_total_mib,
        "uptime": uptime_str,
        "node_version": node_v,
        "isolated_vm_version": ivm_pkg,
        "rust_v8_crate": "158.1.0",
        "bin_ptrcomp_bytes": os.path.getsize(BIN_PTR),
        "bin_noptr_bytes": os.path.getsize(BIN_NOPTR),
        "lscpu": lscpu_out.strip(),
    }


def bench_heavy_graph(cmd, runs=5):
    evals, totals, live_rss, hwms = [], [], [], []
    raw = []
    for _ in range(runs):
        out = json.loads(run_cmd(cmd).stdout.strip())
        assert out["val"] == 200000
        evals.append(out["eval_ms"])
        totals.append(out["total_ms"])
        live_rss.append(out["rss_live_mib"])
        hwms.append(out["hwm_mib"])
        raw.append(out)
    return {
        "eval_ms": calc_stats(evals),
        "total_ms": calc_stats(totals),
        "rss_live_mib": calc_stats(live_rss),
        "peak_hwm_mib": calc_stats(hwms),
        "raw": raw,
    }


def bench_density(cmd_prefix, mode, counts=(0, 1, 4, 8, 16)):
    rows = {}
    for n in counts:
        out = json.loads(run_cmd(cmd_prefix + ["density", mode, str(n)]).stdout.strip())
        rows[str(n)] = out
    idle_rss = rows["0"]["rss_mib"]
    idle_hwm = rows["0"]["hwm_mib"]
    for n in counts:
        if n > 0:
            rows[str(n)]["marginal_rss_per_sandbox_mib"] = round((rows[str(n)]["rss_mib"] - idle_rss) / n, 3)
            rows[str(n)]["marginal_hwm_per_sandbox_mib"] = round((rows[str(n)]["hwm_mib"] - idle_hwm) / n, 3)
    if "1" in rows and "16" in rows:
        rows["slope_1_to_16_rss_mib"] = round((rows["16"]["rss_mib"] - rows["1"]["rss_mib"]) / 15.0, 3)
        rows["slope_1_to_16_hwm_mib"] = round((rows["16"]["hwm_mib"] - rows["1"]["hwm_mib"]) / 15.0, 3)
    return rows


def bench_oom_bomb(cmd, runs=3):
    raw = []
    walls, hwms = [], []
    all_oom = True
    all_recovery = True
    for _ in range(runs):
        out = json.loads(run_cmd(cmd).stdout.strip())
        raw.append(out)
        walls.append(out["wall_ms"])
        hwms.append(out["hwm_mib"])
        if not out.get("terminated_by_oom"):
            all_oom = False
        if not out.get("recovery_ok"):
            all_recovery = False
    return {
        "terminated_by_oom": all_oom,
        "recovery_ok": all_recovery,
        "wall_ms": calc_stats(walls),
        "peak_hwm_mib": calc_stats(hwms),
        "raw": raw,
    }


def main():
    out_path = Path(sys.argv[1]) if len(sys.argv) > 1 else (BASE / "results.json")
    print("[1/6] Gathering environment info...", flush=True)
    env_info = gather_env_info()
    print(f"  CPU: {env_info['cpu_model']} ({env_info['cpu_cores']} cores), RAM: {env_info['ram_total_mib']} MiB, Node: {env_info['node_version']}, ivm: {env_info['isolated_vm_version']}", flush=True)

    print("[2/6] Item 1: Cold Process Start (1 + 1)...", flush=True)
    item1 = {
        "bin_true": bench_cold_process(["/bin/true"], n=30, warmup=5),
        "isolated_vm": bench_cold_process(
            [NODE_BIN, "--no-node-snapshot", IVM_COLD],
            n=15,
            warmup=3,
            hwm_cmd=[NODE_BIN, "--no-node-snapshot", IVM_COLD, "--hwm"],
        ),
        "rust_v8_ptrcomp": bench_cold_process(
            [BIN_PTR, "cold"],
            n=15,
            warmup=3,
            hwm_cmd=[BIN_PTR, "cold", "--hwm"],
        ),
        "rust_v8_noptr": bench_cold_process(
            [BIN_NOPTR, "cold"],
            n=15,
            warmup=3,
            hwm_cmd=[BIN_NOPTR, "cold", "--hwm"],
        ),
    }

    print("[3/6] Items 2, 3, 4, 6, 8a, 8c (core suites)...", flush=True)
    core_ivm = json.loads(run_cmd([NODE_BIN, "--no-node-snapshot", IVM_BENCH, "bench-core"], cwd=str(BASE)).stdout)
    core_ptr = json.loads(run_cmd([BIN_PTR, "bench-core"]).stdout)
    core_noptr = json.loads(run_cmd([BIN_NOPTR, "bench-core"]).stdout)

    print("[4/6] Item 5: Heavy JS Object Graph (200,000 linked objects, fresh processes)...", flush=True)
    item5 = {
        "isolated_vm": bench_heavy_graph([NODE_BIN, "--no-node-snapshot", IVM_BENCH, "heavy-graph"], runs=5),
        "rust_v8_ptrcomp": bench_heavy_graph([BIN_PTR, "heavy-graph"], runs=5),
        "rust_v8_noptr": bench_heavy_graph([BIN_NOPTR, "heavy-graph"], runs=5),
    }

    print("[5/6] Item 7: Concurrency & Memory Density (0, 1, 4, 8, 16 live sandboxes)...", flush=True)
    item7 = {
        "isolated_vm_fresh_isolates": bench_density([NODE_BIN, "--no-node-snapshot", IVM_BENCH], "isolates"),
        "isolated_vm_pooled_contexts": bench_density([NODE_BIN, "--no-node-snapshot", IVM_BENCH], "contexts"),
        "rust_v8_ptrcomp_fresh_isolates": bench_density([BIN_PTR], "isolates"),
        "rust_v8_ptrcomp_pooled_contexts": bench_density([BIN_PTR], "contexts"),
        "rust_v8_noptr_fresh_isolates": bench_density([BIN_NOPTR], "isolates"),
    }

    print("[6/6] Item 8b: Memory Bomb (64 MiB limit + recovery, fresh processes)...", flush=True)
    item8b = {
        "isolated_vm": bench_oom_bomb([NODE_BIN, "--no-node-snapshot", IVM_BENCH, "oom-bomb"], runs=3),
        "rust_v8_ptrcomp": bench_oom_bomb([BIN_PTR, "oom-bomb"], runs=3),
        "rust_v8_noptr": bench_oom_bomb([BIN_NOPTR, "oom-bomb"], runs=3),
    }

    results = {
        "timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "environment": env_info,
        "item1_cold_process_start": item1,
        "core": {
            "isolated_vm": core_ivm,
            "rust_v8_ptrcomp": core_ptr,
            "rust_v8_noptr": core_noptr,
        },
        "item5_heavy_object_graph": item5,
        "item7_concurrency_density": item7,
        "item8b_memory_bomb_64mib": item8b,
        "uptime_after": run_cmd(["uptime"], check=False).stdout.strip(),
    }

    out_path.write_text(json.dumps(results, indent=2) + "\n")
    print(f"Saved results to {out_path}", flush=True)


if __name__ == "__main__":
    main()
